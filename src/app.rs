//! 应用状态与节拍线程：采集 → 状态机 → 落盘。
//!
//! HTTP 请求只读 `inner` 快照（微秒级），永远不碰 HID；
//! 设备句柄被单独的锁保护，只有节拍线程持有。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration as CDur, Local};
use serde_json::{json, Value};

use crate::atk;
use crate::config::{Config, WIRED_PID};
use crate::cycle::CycleStore;
use crate::hid;
use crate::protocol::Protocol;
use crate::history::{History, Point};
use crate::session::{business_bounds, business_today, SessionStore};
use crate::util;

#[derive(Clone)]
pub struct Snapshot {
    pub level: Option<u8>,
    pub wired: bool,
    pub pid: u16,
    pub product: String,
    pub raw: Option<Vec<u8>>,
    pub read_ms: u64,
    pub updated_at: Option<DateTime<Local>>,
    pub error: Option<String>,
    pub present: bool,
    diagnosis: Option<Diagnosis>,
}

#[derive(Clone)]
pub struct Link {
    pub online: bool,
    pub fails: u32,
    pub last_seen: Option<DateTime<Local>>,
    pub offline_since: Option<DateTime<Local>>,
}

#[derive(Clone)]
struct Inner {
    snapshot: Snapshot,
    link: Link,
    sessions: SessionStore,
    cycles: CycleStore,
    history: History,
    last_tick: Option<DateTime<Local>>,
}

struct Opened {
    iface: hid::HidIface,
    dev: hid::Device,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Diagnosis {
    NoMatch,
    EnumerationFailed,
    OpenFailed,
    NoValidReply,
    ReadFailed,
}

enum TickResult {
    /// 有回复（校验是否通过由当前协议再判）。
    Reply {
        iface: hid::HidIface,
        raw: Vec<u8>,
        ms: u64,
    },
    /// 设备在，但没回复（多半在休眠）。句柄仍然可用，不要丢。
    NoReply,
    /// I/O 失败：句柄可能已失效（拔线/换模式），下次重新枚举。
    ReadError(String),
    Unavailable(Diagnosis, String),
}


/// 采样间隔的相位抖动：±10%。
///
/// 如果节拍与休眠档位成整数比（如都是 60s），采样点会和休眠周期锁死在同一相位，
/// 误差永远偏向一侧、无法均摊；抖动让相位缓慢漂移，长期期望回到中点。
static TICK_SEQ: AtomicU64 = AtomicU64::new(0);

fn jitter(base: u64) -> u64 {
    let span = (base / 10).max(1);
    let seq = TICK_SEQ.fetch_add(1, Ordering::Relaxed);
    let nano = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let rnd = (seq ^ nano).wrapping_mul(6364136223846793005) >> 33;
    let low = base.saturating_sub(span).max(5);
    let high = (base + span).max(low);
    low + rnd % (high - low + 1)
}

pub type Trial = (Protocol, mpsc::Sender<Value>);

pub struct App {
    pub cfg: Config,
    /// 配置文件里的值（不含 CLI/环境变量覆盖），设置页读写这一份
    pub settings: Config,
    pub started: DateTime<Local>,
    inner: Mutex<Inner>,
    backup_status: Mutex<String>,
    device: Mutex<Option<Opened>>,
    trials: OnceLock<mpsc::SyncSender<Trial>>,
    trial_busy: Mutex<()>,
    tested_protocol: Mutex<Option<Value>>,
    /// 上一次实际等待的秒数（含抖动），用于盲区补偿的"半拍"
    last_gap_s: AtomicU64,
    /// 首次失败时那个间隔的长度（末次成功 → 首次失败）。
    ///
    /// 判离线前会切到快探节拍，`last_gap_s` 已经不代表真实的边界间隔；
    /// 补偿半拍必须用首败那一刻记下的值（审查 P2-14）。
    fail_gap_s: AtomicU64,
}

impl App {
    pub fn new(cfg: Config) -> Result<Self> {
        Self::build(cfg, false)
    }

    /// 只读构造：CLI 的 `sessions` / `cycles` / `daily` 用。
    ///
    /// 这些命令没有单实例锁，所以**不能**执行启动修复（归档过期会话、删快照），
    /// 否则一次查询就会改动服务正在用的账本（审查 P1-01）。
    pub fn new_readonly(cfg: Config) -> Result<Self> {
        Self::build(cfg, true)
    }

    fn build(cfg: Config, readonly: bool) -> Result<Self> {
        let started = Local::now();
        let settings = Config::load_file_only()?;
        // 先读周期账本，两个账本都可读后才允许修复会话。
        let cycles = CycleStore::try_load(&cfg)?;
        let sessions = if readonly {
            SessionStore::load_readonly(&cfg)?
        } else {
            SessionStore::try_load(&cfg)?
        };
        // 重启后第一拍之前，用状态文件里的最后观测初始化链路：否则失败分支的
        // silent 永远从 0 起算，旧会话会被一直当成在线（审查 P2-06）
        let last_seen = sessions.resume_last_seen();
        let mut inner = Inner {
            snapshot: Snapshot {
                level: None,
                wired: false,
                pid: 0,
                product: String::new(),
                raw: None,
                read_ms: 0,
                updated_at: None,
                error: None,
                present: false,
                diagnosis: None,
            },
            link: Link {
                online: false,
                fails: 0,
                last_seen,
                offline_since: None,
            },
            sessions,
            cycles,
            history: History::new(),
            last_tick: None,
        };

        // 重启后立刻能画出 24h 曲线，不用等重新攒点
        let _ = inner.history.preload(&cfg);

        Ok(Self {
            cfg,
            settings,
            started,
            inner: Mutex::new(inner),
            backup_status: Mutex::new("正在检查备份…".into()),
            device: Mutex::new(None),
            trials: OnceLock::new(),
            trial_busy: Mutex::new(()),
            tested_protocol: Mutex::new(None),
            last_gap_s: AtomicU64::new(0),
            fail_gap_s: AtomicU64::new(0),
        })
    }

    /// 冷启动预热：在开始监听之前跑一次，保证首个请求就有值。
    pub fn warmup(&self) {
        self.tick();
    }

    /// 一个节拍：读设备 → 更新状态 → 按需落盘。
    pub fn tick(&self) {
        // 预热结束后只有节拍线程写状态。磁盘和 HID 操作期间，HTTP 仍可读上一拍。
        let mut next = self.inner.lock().unwrap().clone();
        self.update(&mut next);
        *self.inner.lock().unwrap() = next;
    }

    fn update(&self, g: &mut Inner) {
        let now = Local::now();

        // 1. 系统挂起检测：PC 睡过一觉，不能用这段空档判定鼠标离线
        let resume_gap = {
            // 每拍都补写积压的会话行：设备离线、会话早已收尾时也要补，
            // 否则一次写盘失败会让那一段永远躺在内存里，直到进程退出才彻底消失
            if let Err(e) = g.sessions.flush(&self.cfg) {
                eprintln!("会话补写失败（队列 {} 条）：{e:#}", g.sessions.pending_len());
            }
            let mut gap_out = None;
            if let Some(prev) = g.last_tick {
                let gap = (now - prev).num_seconds();
                if gap > 3 * self.cfg.tick_s as i64 {
                    if g.link.online {
                        // 用最后一次成功应答收尾，而不是上一次节拍起点：
                        // 睡前鼠标可能已经先休眠，那几拍不该算在线
                        let end = g.link.last_seen.unwrap_or(prev).min(now);
                        let _ = g.sessions.close(&self.cfg, end, "host_suspend");
                    }
                    g.link.online = false;
                    g.link.fails = 0;
                    g.link.offline_since = None;
                    gap_out = Some(gap);
                }
            }
            g.last_tick = Some(now);
            gap_out
        };
        if let Some(gap) = resume_gap {
            *self.inner.lock().unwrap() = g.clone();
            self.event("host_resume", &format!("gap_s={gap}"));
        }

        // 2. 读设备（不持 inner 锁，最长约 2.4s）
        let result = Self::read_once(&self.cfg, &mut self.device.lock().unwrap());

        self.apply_result(g, now, result);
    }

    fn apply_result(&self, g: &mut Inner, now: DateTime<Local>, result: TickResult) {
        let was_online = g.link.online;

        match result {
            TickResult::Reply { iface, raw, ms } => {
                let info = match self.cfg.protocol.parse(&raw) {
                    Ok(v) => v,
                    Err(e) => {
                        g.snapshot.present = true;
                        g.snapshot.diagnosis = Some(Diagnosis::NoValidReply);
                        let msg = format!("无效电量帧（{e}）：{}", atk::hex(&raw));
                        if g.snapshot.error.as_ref() != Some(&msg) {
                            eprintln!("{msg}");
                        }
                        g.snapshot.error = Some(msg);
                        self.mark_failure(g, now);
                        return;
                    }
                };

                g.snapshot.diagnosis = None;
                g.snapshot.level = Some(info.level);
                g.snapshot.wired = info.wired;
                g.snapshot.pid = iface.pid;
                g.snapshot.product = iface.product.clone();
                g.snapshot.raw = Some(raw);
                g.snapshot.read_ms = ms;
                g.snapshot.updated_at = Some(now);
                g.snapshot.error = None;
                g.snapshot.present = true;

                // 开始时间同样有盲区：离线状态下节拍是 tick_s，真实上线可能发生在
                // 上一次采样之后、本次采样之前。从离线恢复时把开始时间前移半拍，
                // 但不能早于上次判定离线的时刻，否则会话会重叠。
                let half = self.half_gap();
                let start_at = match (was_online, g.link.offline_since) {
                    (false, Some(t)) => (now - half).max(t),
                    _ => now, // 首次启动没有"上一次采样"可参考，不凭空补
                };

                g.link.online = true;
                g.link.fails = 0;
                g.link.last_seen = Some(now);
                g.link.offline_since = None;
                // 恢复应答后重置"首败间隔"，下一轮离线重新记
                self.fail_gap_s.store(0, Ordering::Relaxed);

                // 事件只在"真的开了新会话"时记：进程重启会恢复未结束的会话，
                // 那不算一次 online 跳变（否则每重启一次事件流就多一条假 online）
                let new_session = !g.sessions.tracking();
                if !was_online && new_session {
                    self.event("online", &format!("{:04X}:{:04X}", iface.vid, iface.pid));
                }

                if let Err(e) = g.sessions.ensure_open(&self.cfg, start_at) {
                    eprintln!("会话写入失败：{e:#}");
                }
                if let Err(e) = g.cycles.on_sample(&self.cfg, now, info.level, info.wired) {
                    eprintln!("周期写入失败：{e:#}");
                }

                let point = Point {
                    at: now,
                    level: Some(info.level),
                    wired: info.wired,
                    online: true,
                    read_ms: ms as u32,
                };
                if let Err(e) = g.history.record(&self.cfg, point, !was_online) {
                    eprintln!("历史写入失败：{e:#}");
                }
            }
            TickResult::NoReply => {
                g.snapshot.diagnosis = Some(Diagnosis::NoValidReply);
                // 设备还在，只是没应答：保留句柄，避免每个休眠节拍都重新枚举 HID 接口
                g.snapshot.present = true;
                g.snapshot.error = Some(
                    "设备没有给出有效回复（鼠标可能已休眠，动一下鼠标再试）".to_string(),
                );
                self.mark_failure(g, now);
            }
            TickResult::Unavailable(reason, msg) => {
                g.snapshot.diagnosis = Some(reason);
                g.snapshot.present = reason == Diagnosis::OpenFailed;
                g.snapshot.error = Some(msg.clone());
                self.mark_failure(g, now);
            }
            TickResult::ReadError(msg) => {
                g.snapshot.diagnosis = Some(Diagnosis::ReadFailed);
                g.snapshot.present = true;
                g.snapshot.error = Some(msg.clone());
                self.mark_failure(g, now);
            }
        }
    }

    /// 快速探测节拍：休眠档位的 1/3，夹在 10 秒与常规节拍之间。
    ///
    /// 平时按 `tick_s` 慢采（省电、够用），一旦读不到数据就提速确认，
    /// 这样"判定延迟"不会因为节拍大而虚长。
    pub fn probe_s(&self) -> u64 {
        // 注意 clamp 的上下界必须合法：tick 很小时 10 秒下限会大于上限而 panic
        let cap = self.cfg.tick_s.max(5);
        (self.cfg.sleep_s / 3).clamp(10.min(cap), cap)
    }

    /// 下一次采样前要等多久。
    pub fn next_interval_s(&self) -> u64 {
        let base = {
            let g = self.inner.lock().unwrap();
            if g.link.online && g.link.fails > 0 {
                self.probe_s()
            } else {
                self.cfg.tick_s.max(5)
            }
        };
        let v = jitter(base);
        self.last_gap_s.store(v, Ordering::Relaxed);
        v
    }

    /// 盲区补偿的半拍：用"上一次实际等待时长"的一半，而不是配置里的标称节拍。
    /// 抖动是对称的，所以期望仍是半个节拍，但用真实值可以把方差也收掉。
    fn half_gap(&self) -> chrono::Duration {
        let gap = self.last_gap_s.load(Ordering::Relaxed);
        let gap = if gap == 0 { self.cfg.tick_s.max(5) } else { gap };
        chrono::Duration::milliseconds((gap as i64) * 500)
    }

    /// 判离线时用的半拍：优先取"末次成功 → 首次失败"的真实间隔。
    ///
    /// 确认离线往往要等 2 次以上失败，此时节拍已切成快探，
    /// 用 `half_gap()` 会把边界拉向失败一侧、系统性少记在线（审查 P2-14）。
    fn close_half(&self) -> chrono::Duration {
        let first = self.fail_gap_s.load(Ordering::Relaxed);
        let gap = if first > 0 {
            first
        } else {
            self.last_gap_s.load(Ordering::Relaxed)
        };
        let gap = if gap == 0 { self.cfg.tick_s.max(5) } else { gap };
        chrono::Duration::milliseconds((gap as i64) * 500)
    }

    fn mark_failure(&self, g: &mut Inner, now: DateTime<Local>) {
        if g.link.fails == 0 {
            // 第一次失败：把刚刚等过去的那段时间记下来，它才是真实的边界间隔
            self.fail_gap_s
                .store(self.last_gap_s.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        g.link.fails += 1;
        // 静默从"最后一次成功读取"起算——那时鼠标已经休眠（休眠期间一直在上报），
        // 所以休眠档位已经隐含在 last_seen 里，这里只需追加确认时间，
        // 再叠加 sleep_s 就等于把休眠算了两遍。
        let probe = self.probe_s();
        let limit = (probe * 2).max(30) as i64;
        let silent = g
            .link
            .last_seen
            .map(|t| (now - t).num_seconds())
            .unwrap_or(0);
        // 配置允许 1（首次失败且静默够久就判离线），不要再静默抬到 2
        let threshold = self.cfg.offline_after_fails.max(1);

        if silent >= limit && g.link.fails >= threshold {
            if g.link.online {
                g.link.online = false;
                g.link.offline_since = Some(now);
                // 盲区补偿：两次采样之间发生了什么无法知道，取半拍作为期望中点——
                // 有时多记半拍、有时少记半拍，期望误差为零，而不是固定少记半拍
                let half = self.close_half();
                let end = g
                    .link
                    .last_seen
                    .map(|t| (t + half).min(now))
                    .unwrap_or(now);
                self.event("offline", &format!("fails={} silent={}s", g.link.fails, silent));
                if let Err(e) = g.sessions.close(&self.cfg, end, "no_reply") {
                    eprintln!("会话收尾失败：{e:#}");
                }
                let point = Point {
                    at: now,
                    level: None,
                    wired: g.snapshot.wired,
                    online: false,
                    read_ms: 0,
                };
                if let Err(e) = g.history.record(&self.cfg, point, true) {
                    eprintln!("历史写入失败：{e:#}");
                }
            } else if g.sessions.resume_last_seen().is_some() {
                // 重启后恢复的会话一直没应答：按最后观测收尾。
                // 不收尾的话 `/daily`、`/week` 会把它一路算到当前时刻（审查 P2-06）
                self.event(
                    "offline",
                    &format!("resume_no_reply fails={} silent={}s", g.link.fails, silent),
                );
                if let Err(e) = g.sessions.close_resume(&self.cfg, "no_reply") {
                    eprintln!("待确认会话收尾失败：{e:#}");
                }
            }
        }

        if let Err(e) = g.cycles.on_offline(&self.cfg, now) {
            eprintln!("周期收尾失败：{e:#}");
        }
    }

    pub fn trial_queue(&self) -> mpsc::Receiver<Trial> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.trials.set(tx).expect("试读队列只能初始化一次");
        rx
    }

    pub fn trial(&self, protocol: Protocol) -> Value {
        let Ok(_guard) = self.trial_busy.try_lock() else {
            return json!({"ok":false, "error":"已有试读进行中，请稍后重试"});
        };
        let (tx, rx) = mpsc::channel();
        if let Some(queue) = self.trials.get() {
            if queue.try_send((protocol, tx)).is_ok() {
                if let Ok(value) = rx.recv() {
                    return value;
                }
            }
        }
        json!({"ok":false, "error":"采样线程不可用"})
    }

    pub fn run_trial(&self, (protocol, reply): Trial) {
        // 与采样互斥。关闭旧句柄并丢弃试读句柄，避免两条输入队列缓存对方的回复。
        let mut slot = self.device.lock().unwrap();
        *slot = None;
        let mut cfg = self.cfg.clone();
        cfg.protocol = protocol;
        let result = Self::read_once(&cfg, &mut None);
        let _ = reply.send(self.trial_result(&cfg, result));
    }

    fn trial_result(&self, cfg: &Config, result: TickResult) -> Value {
        let mut tested = self.tested_protocol.lock().unwrap();
        *tested = None;
        let (reason, error) = match result {
            TickResult::Reply { raw, .. } => match cfg.protocol.parse(&raw) {
                Ok(b) => {
                    *tested = Some(cfg.protocol.json());
                    return json!({"ok":true, "level":b.level, "wired":b.wired});
                }
                Err(e) => ("invalid_reply", format!("应答校验失败：{e}")),
            },
            TickResult::NoReply => ("no_reply", "没有收到应答，请移动鼠标唤醒后重试".into()),
            TickResult::Unavailable(Diagnosis::NoMatch, _) =>
                ("no_match", "未找到匹配的 HID 接口，请核对设备参数和报告长度".into()),
            TickResult::Unavailable(Diagnosis::OpenFailed, e) =>
                ("open_failed", format!("接口打开失败：{e}")),
            TickResult::Unavailable(_, e) => ("enumeration_failed", format!("枚举失败：{e}")),
            TickResult::ReadError(e) => ("read_failed", format!("读写失败：{e}")),
        };
        json!({"ok":false, "reason":reason, "error":error})
    }

    pub fn tested(&self, protocol: &Value) -> bool {
        self.tested_protocol.lock().unwrap().as_ref() == Some(protocol)
    }

    fn read_once(cfg: &Config, slot: &mut Option<Opened>) -> TickResult {
        if slot.is_none() {
            match open_target(cfg) {
                Ok(opened) => *slot = Some(opened),
                Err((reason, e)) => return TickResult::Unavailable(reason, format!("{e:#}")),
            }
        }

        let opened = slot.as_mut().unwrap();
        let start = Instant::now();
        let res = opened.dev.exchange(cfg);
        let ms = start.elapsed().as_millis() as u64;

        match res {
            Ok(hid::Exchange::Valid(raw)) | Ok(hid::Exchange::Invalid(raw)) => TickResult::Reply {
                iface: opened.iface.clone(),
                raw,
                ms,
            },
            // 只是没回复：鼠标休眠是常态，句柄留着，别每个节拍都重新枚举
            Ok(hid::Exchange::NoReply) => TickResult::NoReply,
            Err(e) => {
                // 句柄可能已失效（拔线/换模式），下次重新枚举
                *slot = None;
                TickResult::ReadError(format!("{e:#}"))
            }
        }
    }

    fn event(&self, kind: &str, detail: &str) {
        let now = Local::now();
        let line = format!(
            "{},{},{},{}",
            util::rfc3339(now),
            util::unix(now),
            kind,
            detail
        );
        let path = self.cfg.events_path(now.date_naive());
        if let Err(e) = util::append_line(&path, &line) {
            eprintln!("事件写入失败：{e:#}");
        }
    }

    pub fn tray_battery(&self) -> Option<(u8, bool)> {
        let g = self.inner.lock().unwrap();
        g.snapshot.level.filter(|_| g.link.online).map(|level| (level, g.snapshot.wired))
    }

    pub fn battery_json(&self) -> (u16, Value) {
        let now = Local::now();
        let g = self.inner.lock().unwrap();
        let s = &g.snapshot;

        let age = s
            .updated_at
            .map(|t| (now - t).num_milliseconds() as f64 / 1000.0)
            .unwrap_or(-1.0);
        let age_s: f64 = if age < 0.0 { 0.0 } else { age };
        // 陈旧判定跟着节拍走：允许漏一拍，两拍没更新就算陈旧
        let ttl = (self.cfg.tick_s.max(5) * 2).max(10) as f64;
        let stale = s.updated_at.is_none() || age_s > ttl;
        let ok = s.level.is_some();

        let status = if s.wired {
            "wired"
        } else if g.link.online {
            "discharging"
        } else {
            "unknown"
        };

        let mode = if matches!(self.cfg.protocol, Protocol::Custom(_)) {
            if s.level.is_none() { "unknown" } else if s.wired { "wired" } else { "wireless" }
        } else if s.pid == WIRED_PID {
            "wired"
        } else if s.pid == 0 {
            "unknown"
        } else {
            "wireless"
        };

        let uptime = g
            .sessions
            .current()
            .map(|x| (now - x.wake_at).num_seconds().max(0));

        let value = json!({
            "ok": ok,
            "stale": stale,
            "age_s": (age_s * 10.0).round() / 10.0,
            "present": s.present,
            "diagnosis": s.diagnosis,
            "device": {
                "name": s.product,
                "vid": format!("{:04X}", self.cfg.vid),
                "pid": if s.pid == 0 { Value::Null } else { json!(format!("{:04X}", s.pid)) },
                "mode": mode,
                "interface": format!("0x{:04X}/{}B", self.cfg.usage_page, self.cfg.protocol.request().len()),
            },
            "link": {
                "state": if g.link.online { "online" } else { "offline" },
                "session_start_at": g.sessions.current().map(|x| util::rfc3339(x.wake_at)),
                "session_uptime_s": uptime,
                "session_uptime_text": uptime.map(util::dur_text),
                "offline_since": g.link.offline_since.map(util::rfc3339),
                "consecutive_fails": g.link.fails,
            },
            "battery": {
                "level": s.level,
                "level_text": s.level.map(|v| v.to_string()).unwrap_or_else(|| "--".into()),
                "status": status,
                "wired": s.wired,
            },
            "cycle": g.cycles.current_json(now, s.level),
            // 充电周期的摘要与 cycle 并列：cycle 的语义保持"放电周期"不变，
            // 老插件继续读它不会因为插着线而拿到另一种周期的数字
            "charge": g.cycles.charge_json(now),
            "source": "atk1",
            "raw": s.raw.as_ref().map(|r| atk::hex(r)),
            "read_ms": s.read_ms,
            "updated_at": s.updated_at.map(util::rfc3339),
            "error": s.error,
        });

        (if ok { 200 } else { 503 }, value)
    }

    pub fn health_json(&self) -> Value {
        let now = Local::now();
        let g = self.inner.lock().unwrap();
        json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_s": (now - self.started).num_seconds().max(0),
            // 实例代次：设置页用它确认"答复我的确实是新实例"，
            // 比 uptime_s < 20 可靠（老进程刚启动时也可能很年轻）
            "started_unix": util::unix(self.started),
            "present": g.snapshot.present,
            "last_age_s": g.snapshot.updated_at.map(|t| (now - t).num_seconds()),
            "last_error": g.snapshot.error,
            "device": format!("{:04X}", self.cfg.vid),
        })
    }

    pub fn raw_json(&self) -> Value {
        let g = self.inner.lock().unwrap();
        json!({
            "request": atk::hex(&atk::request()),
            "raw": g.snapshot.raw.as_ref().map(|r| atk::hex(r)),
            "read_ms": g.snapshot.read_ms,
            "at": g.snapshot.updated_at.map(util::rfc3339),
        })
    }

    pub fn sessions_json(&self, day: Option<&str>, now: DateTime<Local>) -> Value {
        let today = business_today(now);
        let date = match day {
            Some(s) => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok(),
            None => Some(today),
        };
        let store = { self.inner.lock().unwrap().sessions.clone() };
        let list = date.filter(|d| *d <= today)
            .map(|d| store.for_day(&self.cfg, d, now))
            .unwrap_or_default();
        let total: i64 = list.iter().map(|(_, seconds)| seconds).sum();
        let wakes = list.iter().filter(|(s, _)| Some(business_today(s.wake_at)) == date).count();
        json!({
            "day": day.map(str::to_owned).unwrap_or_else(|| today.to_string()),
            "count": list.len(),
            "wake_count": wakes,
            "online_s": total,
            "online_text": util::dur_text(total),
            "sessions": list.iter().map(|(s, seconds)| s.to_json(now, *seconds)).collect::<Vec<_>>(),
        })
    }

    pub fn daily_json(&self, start: Option<chrono::NaiveDate>, days: i64, now: DateTime<Local>) -> Value {
        let store = { self.inner.lock().unwrap().sessions.clone() };
        let rows = match start {
            Some(date) => store.daily_from(&self.cfg, date, days, now),
            None => store.daily_until(&self.cfg, days, now),
        };
        json!({ "days": rows })
    }

    /// 周视图：7 天的会话区间 + 自学习出来的时间轴范围。
    pub fn week_json(&self, start: Option<&str>, days: i64, now: DateTime<Local>) -> Value {
        // 与 daily 同步：业务日 04:00 起，凌晨未睡时"今天"仍是前一天
        let today = business_today(now);
        let days = days.clamp(1, 366);
        let summary = days > 60;

        let start_date = start
            .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            .unwrap_or_else(|| {
                if days <= 7 {
                    // 短跨度默认本周一
                    let wd = chrono::Datelike::weekday(&today).num_days_from_monday() as i64;
                    today - CDur::days(wd)
                } else {
                    // 长跨度默认滚动到今天
                    today - CDur::days(days - 1)
                }
            });

        let store = { self.inner.lock().unwrap().sessions.clone() };

        // 业务日边界逐日按本地 04:00 换算：夏令时切换日相邻边界不是 86400 秒，
        // 用固定步进会让后面的列整体偏移（审查 P2-09）
        let bounds = business_bounds(start_date, days);
        let mut raw = Vec::new();
        let stats = store.day_stats(&self.cfg, &bounds, now, (!summary).then_some(&mut raw));
        let (from_h, to_h) = if summary { (0, 24) } else {
            SessionStore::active_range(&bounds, &raw)
        };
        let segs = if summary { Vec::new() } else {
            SessionStore::merge(&raw, (self.cfg.sleep_s as i64 * 3).max(300))
        };

        let mut days_out = Vec::new();
        let mut total = 0i64;
        for (i, day) in stats.into_iter().enumerate() {
            let d0 = bounds[i];
            let d1 = bounds[i + 1];
            let mut items: Vec<Value> = Vec::new();
            for (a, b) in &segs {
                let x = (*a).max(d0);
                let y = (*b).min(d1);
                if y > x {
                    items.push(json!([x, y]));
                }
            }
            let day_total = day.online;
            total += day_total;
            days_out.push(json!({
                "date": (start_date + CDur::days(i as i64)).format("%Y-%m-%d").to_string(),
                // 这一天实际有多少秒：夏令时切换日是 23 或 25 小时。
                // 前端用 ds/span_s*24 把它归一化到统一的 24 小时轴上，
                // 否则 25 小时日多出来的那一小时会被压到轴末端（审查 P2-10 第二轮）
                "span_s": d1 - d0,
                "segments": items,
                "total_s": day_total,
            }));
        }

        json!({
            "start": start_date.format("%Y-%m-%d").to_string(),
            "end": (start_date + CDur::days(days - 1)).format("%Y-%m-%d").to_string(),
            "today": today.format("%Y-%m-%d").to_string(),
            "range": {"from": from_h, "to": to_h},
            "days": days_out,
            "total_s": total,
        })
    }

    pub fn history_json(&self, hours: i64, max_points: usize) -> Value {
        let now = Local::now();
        let from = now - CDur::hours(hours);
        // 环的起点不晚于查询起点 → 完整覆盖这段窗口，不必读盘。
        // 预热失败（环为空）或窗口超过环长时才回退到磁盘，磁盘只补环未覆盖的部分。
        let (ring, covered) = {
            let g = self.inner.lock().unwrap();
            let ring: Vec<Point> = g
                .history
                .ring()
                .iter()
                .filter(|p| p.at >= from)
                .cloned()
                .collect();
            let covered = g
                .history
                .ring()
                .front()
                .map(|p| p.at <= from)
                .unwrap_or(false);
            (ring, covered)
        };

        let points = if covered {
            ring
        } else {
            let mut points = History::load_range(&self.cfg, from, now);
            match points.last() {
                Some(last) => {
                    let last_at = last.at;
                    points.extend(ring.into_iter().filter(|p| p.at.timestamp() > last_at.timestamp()));
                }
                None => points = ring,
            }
            points
        };

        // 极值要在降采样之前算：桶平均会把 100%→5% 的尖峰抹成 52%
        let levels: Vec<u8> = points.iter().filter_map(|p| p.level).collect();
        let stats = json!({
            "min": levels.iter().min(),
            "max": levels.iter().max(),
            "first": levels.first(),
            "last": levels.last(),
        });

        let points = History::downsample(points, max_points);
        json!({
            "from": util::rfc3339(from),
            "to": util::rfc3339(now),
            "count": points.len(),
            "points": points.iter().map(|p| json!({
                "t": util::unix(p.at),
                "at": util::rfc3339(p.at),
                "level": p.level,
                "wired": if p.wired { 1 } else { 0 },
                "link": if p.online { "online" } else { "offline" },
            })).collect::<Vec<_>>(),
            "stats": stats,
        })
    }

    pub fn set_backup_status(&self, status: String) {
        *self.backup_status.lock().unwrap() = status;
    }

    pub fn cycles_json(&self, limit: usize) -> Value {
        let now = Local::now();
        let (level, cycles, sessions) = {
            let g = self.inner.lock().unwrap();
            (g.snapshot.level, g.cycles.clone(), g.sessions.clone())
        };
        // 列表与统计共用一次读盘：以前是各读一遍 cycles.csv
        let rows = util::read_rows(&self.cfg.cycles_path());
        json!({
            "current": cycles.current_json(now, level),
            "charge": cycles.charge_json(now),
            "history": CycleStore::history_from(&rows, limit),
            "stats": CycleStore::stats_from(&rows),
            "backup_status": self.backup_status.lock().unwrap().clone(),
            "insights": crate::insights::summarize(&rows, sessions.mean_daily_hours(&self.cfg, now)),
        })
    }
}

/// 枚举并打开电量接口。
///
/// 服务与 `hidread once` 共用这一处：候选筛选（VID / PID / UsagePage / 输出报告
/// 长度）与"有线模式优先"的策略只该有一份实现，否则两条路径迟早选出不同接口。
pub fn open_device(cfg: &Config) -> Result<(hid::HidIface, hid::Device)> {
    open_target(cfg).map(|o| (o.iface, o.dev)).map_err(|(_, e)| e)
}

fn open_target(cfg: &Config) -> Result<Opened, (Diagnosis, anyhow::Error)> {
    let ifaces = hid::enumerate().map_err(|e| (Diagnosis::EnumerationFailed, e))?;
    let mut cands: Vec<hid::HidIface> = ifaces
        .into_iter()
        .filter(|i| {
            i.vid == cfg.vid
                && cfg.pids.contains(&i.pid)
                && i.usage_page == cfg.usage_page
                && cfg.protocol.fits(i.input_len, i.output_len)
        })
        .collect();

    if cands.is_empty() {
        return Err((Diagnosis::NoMatch, anyhow!(
            "没有找到电量接口（VID={:04X}, UsagePage=0x{:04X}），dongle/线缆插好了吗？",
            cfg.vid,
            cfg.usage_page
        )));
    }

    // ATK 插着线时优先有线接口：无线接口可能仍在，但不会给出有效帧
    cands.sort_by_key(|i| i.pid != WIRED_PID);
    let iface = cands.remove(0);
    let dev = hid::Device::open(&iface).map_err(|e| (Diagnosis::OpenFailed, e))?;
    Ok(Opened { iface, dev })
}

#[cfg(test)]
mod tests {
    use super::jitter;

    #[test]
    fn diagnosis_tracks_latest_sample_even_with_cached_level() {
        use super::*;
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!("hidread-diag-{}", std::process::id()));
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let app = App::new(cfg.clone()).unwrap();
        let sample = |result| {
            app.apply_result(&mut app.inner.lock().unwrap(), Local::now(), result);
            app.battery_json().1
        };
        let reply = |raw| TickResult::Reply {
            iface: hid::HidIface {
                path: String::new(), product: String::new(), vid: cfg.vid, pid: cfg.pids[0],
                usage_page: cfg.usage_page, usage: 0, input_len: 17, output_len: 17, feature_len: 0,
            },
            raw, ms: 1,
        };
        let valid = || reply(vec![8,4,0,0,0,2,15,0,14,138,0,0,0,0,0,0,160]);
        let mut candidate = cfg.clone();
        let p: Value = serde_json::from_str(crate::protocol::EXAMPLE).unwrap();
        candidate.protocol = Protocol::from_json(&p).unwrap();
        assert_eq!(app.trial_result(&candidate, valid())["level"], 15);
        assert!(app.tested(&p));
        assert_eq!(app.trial_result(&candidate, reply(vec![0;17]))["reason"], "invalid_reply");
        assert!(!app.tested(&p));
        assert_eq!(app.trial_result(&candidate, TickResult::NoReply)["reason"], "no_reply");
        assert_eq!(app.cfg.protocol.json(), "atk");
        assert!(!cfg.session_state_path().exists());
        assert!(!cfg.cycle_state_path().exists());
        assert!(!cfg.history_path(Local::now().date_naive()).exists());
        assert_eq!(app.battery_json().1["battery"]["level"], Value::Null);
        assert_eq!(app.battery_json().1["diagnosis"], Value::Null);
        for (reason, code) in [(Diagnosis::NoMatch, "no_match"), (Diagnosis::OpenFailed, "open_failed"),
                               (Diagnosis::EnumerationFailed, "enumeration_failed")] {
            assert_eq!(sample(TickResult::Unavailable(reason, String::new()))["diagnosis"], code);
        }
        assert_eq!(sample(valid())["diagnosis"], Value::Null);
        let timeout = sample(TickResult::NoReply);
        assert_eq!(timeout["battery"]["level"], 15);
        assert_eq!(timeout["diagnosis"], "no_valid_reply");
        assert_eq!(sample(reply(vec![0; 17]))["diagnosis"], "no_valid_reply");
        assert_eq!(sample(TickResult::ReadError(String::new()))["diagnosis"], "read_failed");
        assert_eq!(sample(valid())["diagnosis"], Value::Null);
        drop(app);
        std::fs::remove_dir_all(cfg.data_dir).unwrap();
    }

    #[test]
    fn damaged_cycle_state_blocks_session_repair_until_retry() {
        use super::*;
        use std::fs;
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!("hidread-repair-{}", std::process::id()));
        fs::create_dir(&cfg.data_dir).unwrap();
        let session = br#"{"id":42,"wake_unix":100,"last_seen_unix":200}"#;
        fs::write(cfg.session_state_path(), session).unwrap();
        fs::write(cfg.cycle_state_path(), "{bad").unwrap();
        for result in [App::new_readonly(cfg.clone()), App::new(cfg.clone())] {
            assert!(result.err().unwrap().to_string().contains("cycle-state.json"));
            assert_eq!(fs::read(cfg.session_state_path()).unwrap(), session);
            assert_eq!(fs::read_to_string(cfg.cycle_state_path()).unwrap(), "{bad");
            assert!(!cfg.sessions_path().exists());
        }
        fs::write(cfg.cycle_state_path(), r#"{"last_wired":false}"#).unwrap();
        App::new(cfg.clone()).unwrap();
        App::new(cfg.clone()).unwrap();
        assert_eq!(util::read_rows(&cfg.sessions_path()).len(), 1);
        fs::remove_dir_all(cfg.data_dir).unwrap();
    }

    #[test]
    fn year_summary_includes_leap_day_without_merging_idle_minutes() {
        use super::*;
        use chrono::TimeZone;
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!("hidread-year-{}", std::process::id()));
        let base = Local.with_ymd_and_hms(2024, 2, 29, 2, 0, 0).unwrap().timestamp();
        for (id, a, b) in [(1, base, base + 600), (2, base + 660, base + 7800)] {
            util::append_line(&cfg.sessions_path(), &format!("{id},x,{a},x,{b},{},no_reply", b - a)).unwrap();
        }
        let app = App::new_readonly(cfg).unwrap();
        let now = Local.with_ymd_and_hms(2025, 1, 1, 4, 0, 0).unwrap();
        let year = app.week_json(Some("2024-01-01"), 366, now);
        assert_eq!(year["days"][59]["date"], "2024-02-29");
        assert_eq!(year["days"][59]["total_s"], 600);
        assert_eq!(year["total_s"], 7740);
        let month = app.week_json(Some("2024-02-01"), 29, now);
        assert_eq!(month["total_s"], year["total_s"]);
        assert_eq!(month["range"]["to"], 24);
        std::fs::remove_dir_all(&app.cfg.data_dir).unwrap();
    }

    #[test]
    fn history_merges_disk_and_ring_at_second_precision() {
        use super::*;
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!("hidread-ring-{}", std::process::id()));
        let app = App::new_readonly(cfg).unwrap();
        let point = Point {
            at: DateTime::from_timestamp(Local::now().timestamp() - 5, 123_000_000)
                .unwrap()
                .with_timezone(&Local),
            level: Some(80),
            wired: false,
            online: true,
            read_ms: 10,
        };
        app.inner.lock().unwrap().history.record(&app.cfg, point, true).unwrap();
        assert_eq!(app.history_json(24, 100)["count"], 1);
        std::fs::remove_dir_all(&app.cfg.data_dir).unwrap();
    }

    #[test]
    fn jitter_stays_in_range() {
        for base in [5u64, 10, 20, 60, 300] {
            let span = (base / 10).max(1);
            let low = base.saturating_sub(span).max(5);
            let high = (base + span).max(low);
            for _ in 0..200 {
                let v = jitter(base);
                assert!(v >= low, "base={base} v={v} low={low}");
                assert!(v <= high, "base={base} v={v} high={high}");
            }
        }
    }

    #[test]
    fn jitter_actually_varies() {
        let vals: std::collections::HashSet<u64> = (0..64).map(|_| jitter(60)).collect();
        assert!(vals.len() > 1, "抖动没有产生变化");
    }
}
