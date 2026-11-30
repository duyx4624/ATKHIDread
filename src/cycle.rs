//! 周期记录：放电周期（拔线 → 再插线）与充电周期（插线 → 再拔线）。
//!
//! 两者都只认插拔线，不认电量：电量见底时放电周期仍在进行，插着线时充电周期
//! 也一直在走。防抖（`cycle_debounce_min`）对两个方向都生效：
//! - 插线后不足 N 分钟又拔线 → 判为手抖，撤销这次插线，放电周期继续计时，
//!   未满窗口的充电周期一并丢弃；
//! - 整段周期不足 N 分钟 → 判为误插拔，直接丢弃，不写 CSV。
//!
//! 插线时放电周期的收尾是**延迟确认**的：先挂进 `pending_end`，等防抖窗口过去
//! 才落盘，但记录的结束时间仍是插线时刻。这样不必事后回滚已写的 CSV。
//! 充电周期在拔线那一刻落盘——它与放电周期的起点共用同一次跳变，不需要第二次确认。

use anyhow::Result;
use chrono::{DateTime, Local};
use serde_json::{json, Value};

use crate::config::Config;
use crate::util;

/// 待写队列里的拔线边沿：时间与电量都取自"第一次观测到拔线"的那一拍。
#[derive(Debug, Clone, Copy)]
struct PendingEdge {
    at: DateTime<Local>,
    level: u8,
}

/// 周期类型。落盘为 CSV 第 14 列，旧行没有这一列，按放电处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Discharge,
    Charge,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Discharge => "discharge",
            Kind::Charge => "charge",
        }
    }
}

#[derive(Debug, Clone)]
struct Current {
    id: u64,
    kind: Kind,
    start_at: DateTime<Local>,
    /// 起点电量。放电周期必然有值；从旧状态恢复的充电周期不知道插线时读数，为 None
    start_level: Option<u8>,
    quality: String,
    /// 设备没应答的累计秒数
    offline_s: i64,
    /// 设备应答期间累计的秒数（近似"这轮真正在用多久"）
    online_s: i64,
    /// 拔线前这次充电持续了多少分钟（只在放电周期上用，开周期时定格）
    charge_min: i64,
}

impl Current {
    /// 到 `end` 为止的墙钟秒数；`end` 早于起点时按 0 处理。
    fn elapsed_s(&self, end: DateTime<Local>) -> i64 {
        (end.max(self.start_at) - self.start_at).num_seconds().max(0)
    }
}

/// 已插线、等待防抖窗口确认的收尾点。
#[derive(Debug, Clone)]
struct PendingEnd {
    /// 插线那一刻（真正的周期终点）
    at: DateTime<Local>,
    /// 插线前最后一次**无线**读数。插线瞬间设备切到有线模式，读数会因端电压
    /// 虚高（实测 10% 跳到 40%），拿它当终点会凭空多出 30 个点；拿不到无线
    /// 读数时才退回插线瞬间的值。
    level: u8,
}

/// 进行中周期的落盘间隔（秒）。
///
/// `online_s` / `offline_s` / `last_seen` 只在内存里累加；如果只在插拔跳变时
/// 落盘，任何一次重启（换 exe、重启电脑）都会把上次跳变之后的在线时长清零。
/// 每 5 分钟写一次几十字节的状态，换来"重启最多丢 5 分钟"。
const PERSIST_EVERY_S: i64 = 300;

#[derive(Clone)]
pub struct CycleStore {
    /// 进行中的放电周期（插线后防抖窗口内仍在，等确认）
    current: Option<Current>,
    /// 进行中的充电周期
    charge: Option<Current>,
    pending_end: Option<PendingEnd>,
    /// 上一次观测到的插线状态。落盘是为了重启后第一次采样能走对跳变分支：
    /// 插着线重启、随后拔线，不能误判成"服务晚于拔线启动"
    last_wired: Option<bool>,
    /// 插线前最后一次无线模式读数。插线瞬间的读数被端电压抬高，不能用来收尾
    last_unwired_level: Option<u8>,
    last_online: Option<DateTime<Local>>,
    offline_since: Option<DateTime<Local>>,
    next_id: u64,
    /// 上次把进行中周期落盘的时刻；None 表示本进程还没落过
    last_persist: Option<DateTime<Local>>,
    /// 已经决定、但还没写进账本的拔线边沿：记完整的时间与电量。
    ///
    /// 只记时间是不够的——重试时若拿新样本的电量配旧时间，同一条记录就被
    /// 拼成了两段样本（旧电量 vs 新电量），中间的重新插线也会被吞掉。
    pending_edge: Option<PendingEdge>,
}

impl CycleStore {
    pub fn load(cfg: &Config) -> Self {
        // 状态文件可能丢（手工删除/异常退出），用 CSV 里的最大 id 兜底，避免重号。
        // 同时拿到已入账的 id 集合：用来对账，防止"写完 CSV 没来得及更新状态"
        // 的那条在重启后被当成进行中重新归档一次（审查 P1-02）。
        let (next_id, archived) = Self::csv_ids(cfg);
        let mut store = Self {
            current: None,
            charge: None,
            pending_end: None,
            last_wired: None,
            last_unwired_level: None,
            last_online: None,
            offline_since: None,
            next_id,
            last_persist: None,
            pending_edge: None,
        };

        // BOM 容忍：迁移脚本旧版用 PowerShell 的 Set-Content -Encoding UTF8 写过
        // 带 BOM 的快照，直接喂 serde 会让整份状态被忽略（审查 P1-05）
        let Some(v) = util::read_json_file(&cfg.cycle_state_path()) else {
            return store;
        };

        if let Some(start_unix) = v.get("start_unix").and_then(Value::as_i64) {
            if let Some(at) = DateTime::from_timestamp(start_unix, 0).map(|t| t.with_timezone(&Local))
            {
                let id = v.get("id").and_then(Value::as_u64).unwrap_or(1);
                store.next_id = store.next_id.max(id + 1);
                if !archived.contains(&id) {
                    store.current = Some(Current {
                        id,
                        kind: Kind::Discharge,
                        start_at: at,
                        start_level: v
                            .get("start_level")
                            .and_then(Value::as_u64)
                            .map(|x| x as u8),
                        quality: v
                            .get("quality")
                            .and_then(Value::as_str)
                            .unwrap_or("partial")
                            .to_string(),
                        offline_s: v.get("offline_s").and_then(Value::as_i64).unwrap_or(0),
                        online_s: v.get("online_s").and_then(Value::as_i64).unwrap_or(0),
                        charge_min: v.get("charge_min").and_then(Value::as_i64).unwrap_or(0),
                    });
                }
            }
        }

        // 充电周期：0.2.9 起有独立 id 与起点电量；旧状态只有 charge_started_unix，
        // 只能把起点记成第一次观测（quality=estimated），不能凭空补一个电量
        let charge_start = ts_field(&v, "charge_start_unix")
            .or_else(|| ts_field(&v, "charge_started_unix"));
        if let Some(at) = charge_start {
            let id = v
                .get("charge_id")
                .and_then(Value::as_u64)
                .unwrap_or(store.next_id);
            store.next_id = store.next_id.max(id + 1);
            if !archived.contains(&id) {
                store.charge = Some(Current {
                    id,
                    kind: Kind::Charge,
                    start_at: at,
                    start_level: v
                        .get("charge_start_level")
                        .and_then(Value::as_u64)
                        .map(|x| x as u8),
                    quality: v
                        .get("charge_quality")
                        .and_then(Value::as_str)
                        .unwrap_or("estimated")
                        .to_string(),
                    offline_s: v.get("charge_offline_s").and_then(Value::as_i64).unwrap_or(0),
                    online_s: v.get("charge_online_s").and_then(Value::as_i64).unwrap_or(0),
                    charge_min: 0,
                });
            }
        }

        // 这几项决定"重启后能不能续上充电计时/插线确认/失联收尾"
        store.last_online = ts_field(&v, "last_seen_unix");
        store.last_wired = v.get("last_wired").and_then(Value::as_bool);
        store.last_unwired_level = v
            .get("last_unwired_level")
            .and_then(Value::as_u64)
            .map(|x| x as u8);
        // 状态自相矛盾（已拔线却还留着充电周期）：多半是上次在写盘中途退出，丢弃
        if store.last_wired == Some(false) {
            store.charge = None;
        }
        if let Some(p_at) = ts_field(&v, "pending_at_unix") {
            store.pending_end = Some(PendingEnd {
                at: p_at,
                level: v.get("pending_level").and_then(Value::as_u64).unwrap_or(0) as u8,
            });
        }

        store
    }

    /// 已入账的最大 id + 全部 id（只读一次 CSV）。
    fn csv_ids(cfg: &Config) -> (u64, std::collections::HashSet<u64>) {
        let mut max = 0u64;
        let mut ids = std::collections::HashSet::new();
        for r in util::read_rows(&cfg.cycles_path()) {
            if r.is_empty() || r[0] == "cycle_id" {
                continue;
            }
            if let Ok(id) = r[0].parse::<u64>() {
                max = max.max(id);
                ids.insert(id);
            }
        }
        (max + 1, ids)
    }

    /// 落盘完整状态（周期 + 插线确认进度）。
    ///
    /// 只写周期字段是不够的：`pending_end` 丢了会让一次重启把重插误判成
    /// "还在放电"，`last_seen` 丢了则 `on_offline` 永不收尾。
    fn persist(&self, cfg: &Config) -> Result<()> {
        if self.current.is_none()
            && self.charge.is_none()
            && self.pending_end.is_none()
            && self.last_wired.is_none()
        {
            let _ = std::fs::remove_file(cfg.cycle_state_path());
            return Ok(());
        }

        let mut v = json!({
            "last_seen_unix": self.last_online.map(util::unix),
            "last_wired": self.last_wired,
            "last_unwired_level": self.last_unwired_level,
        });
        if let Some(c) = &self.current {
            v["id"] = json!(c.id);
            v["start_at"] = json!(util::rfc3339(c.start_at));
            v["start_unix"] = json!(util::unix(c.start_at));
            v["start_level"] = json!(c.start_level);
            v["quality"] = json!(c.quality);
            v["offline_s"] = json!(c.offline_s);
            v["online_s"] = json!(c.online_s);
            v["charge_min"] = json!(c.charge_min);
        }
        if let Some(c) = &self.charge {
            v["charge_id"] = json!(c.id);
            v["charge_start_unix"] = json!(util::unix(c.start_at));
            // 字段名与旧版的 charge_started_unix 区分：旧版只有一个时间戳，
            // 新版是一整个周期对象，读的时候优先认新名
            v["charge_start_level"] = json!(c.start_level);
            v["charge_quality"] = json!(c.quality);
            v["charge_offline_s"] = json!(c.offline_s);
            v["charge_online_s"] = json!(c.online_s);
        }
        if let Some(p) = &self.pending_end {
            v["pending_at_unix"] = json!(util::unix(p.at));
            v["pending_level"] = json!(p.level);
        }
        util::write_json_atomic(&cfg.cycle_state_path(), &v)
    }

    /// 当前活跃的那个周期：充电中算充电周期，否则算放电周期。
    fn active_mut(&mut self) -> Option<&mut Current> {
        if self.charge.is_some() {
            self.charge.as_mut()
        } else {
            self.current.as_mut()
        }
    }

    pub fn current_json(&self, now: DateTime<Local>, last_level: Option<u8>) -> Value {
        match &self.current {
            Some(c) => {
                // 已经插线但还在防抖窗口内：时长冻结在插线时刻，别让数字继续空涨
                let end = self.pending_end.as_ref().map(|p| p.at).unwrap_or(now);
                let d = c.elapsed_s(end);
                let online = c.online_s.min(d);
                json!({
                    "start_at": util::rfc3339(c.start_at),
                    "elapsed_s": d,
                    "elapsed_text": util::dur_text(d),
                    "start_level": c.start_level,
                    "last_level": last_level,
                    // 插线那一刻的电量；周期没结束时为 null，前端据此决定是否显示箭头
                    "end_level": self.pending_end.as_ref().map(|p| p.level),
                    "quality": c.quality,
                    "offline_s": c.offline_s,
                    "online_s": online,
                    "online_text": util::hours_text(online),
                    "pending": self.pending_end.is_some(),
                })
            }
            None => Value::Null,
        }
    }

    /// 进行中充电周期的摘要。充电时设备被线供着，基本不会休眠，
    /// 所以 `online_text` 通常与墙钟几乎相等——这正是"充电时一直在线"的体现。
    pub fn charge_json(&self, now: DateTime<Local>) -> Value {
        match &self.charge {
            Some(c) => {
                let d = c.elapsed_s(now);
                let online = c.online_s.min(d);
                json!({
                    "start_at": util::rfc3339(c.start_at),
                    "elapsed_s": d,
                    "elapsed_text": util::dur_text(d),
                    "start_level": c.start_level,
                    "quality": c.quality,
                    "offline_s": c.offline_s,
                    "online_s": online,
                    "online_text": util::hours_text(online),
                })
            }
            None => Value::Null,
        }
    }

    /// 每个成功采样调用一次。
    pub fn on_sample(
        &mut self,
        cfg: &Config,
        at: DateTime<Local>,
        level: u8,
        wired: bool,
    ) -> Result<()> {
        let prev_seen = self.last_online;
        self.last_online = Some(at);

        // 只认无线模式下的读数：插线瞬间设备切到有线，端电压把读数抬高
        // （实测 10% → 40%），拿它当放电终点或充电起点会多出一截假电量
        if !wired {
            self.last_unwired_level = Some(level);
        }

        // 在线时长只累计「上次应答 → 这次应答」的短间隔。
        // 超过两拍说明中间休眠/断连过，那段不算使用；宁少不多。
        //
        // 只记到当前活跃的那个周期上：插线后防抖窗口内放电与充电两个周期同时
        // 存在，记两遍会把同一段秒数算成两倍。
        let cap = (cfg.tick_s as i64 * 2).max(120);
        if let Some(c) = self.active_mut() {
            if let Some(prev) = prev_seen {
                let step = (at - prev).num_seconds();
                if step > 0 && step <= cap {
                    c.online_s += step;
                }
            }
        }

        if let Some(t) = self.offline_since.take() {
            if let Some(c) = self.active_mut() {
                c.offline_s += (at - t).num_seconds().max(0);
            }
        }

        // ⓪ 上一拍决定要执行的拔线边沿如果没写进账本，先用**它自己的**时间和电量
        //    补完，再处理本拍。否则重试会拿这次的电量配上次的时间，中间的重新
        //    插线也记不下来（审查 P1-03 第三轮）。
        if let Some(e) = self.pending_edge.take() {
            if let Err(err) = self.finish_unplug(cfg, e.at, e.level) {
                self.pending_edge = Some(e);
                return Err(err);
            }
        }

        // 只是"看一眼"上一拍的有线状态，**先不推进**：跳变处理完、写盘成功之后
        // 才更新 last_wired。否则拔线这一拍归档失败时，下一拍变成 (false, false)
        // 走空分支，充电周期再也收不了尾
        let prev = self.last_wired;
        let grace_s = cfg.cycle_debounce_min as i64 * 60;

        // ① 挂起的插线收尾：先看防抖窗口过没过，**再**按有线状态决定确认还是撤销。
        //
        // 旧实现只按"有线/无线"分支：窗口已过、这一拍恰好已经拔线时会被当成手抖，
        // 结果放电周期没确认、充电周期没收尾，两张卡片都卡在那儿（审查 P1-03）。
        let mut jitter = false;
        if let Some(p) = self.pending_end.clone() {
            let expired = (at - p.at).num_seconds() >= grace_s;
            if expired {
                // 插线是真的：按插线时刻收尾上一段放电。若这一拍已经拔线，
                // 下面的 true→false 分支会继续收尾充电周期并开出新的放电周期。
                // 先写成功再清挂起点：写失败时留着，下一拍还能重试
                self.close(cfg, p.at, Some(p.level), "", "plugged_in")?;
                self.pending_end = None;
            } else if !wired {
                // ② 窗口内又拔了：手抖，撤销收尾，放电周期继续；
                // 这次充电没撑过防抖窗口，充电周期一并丢弃，不计入记录
                self.pending_end = None;
                jitter = true;
                if let Some(ch) = &self.charge {
                    if (at - ch.start_at).num_seconds() < grace_s {
                        self.charge = None;
                    }
                }
            }
        }

        // ③ 处理跳变
        match (prev, wired) {
            // 插线：挂起放电收尾，同时开始充电周期。
            // 两个边界都取插线前最后一次无线读数，保证放电终点与充电起点一致
            (Some(false), true) | (None, true) => {
                let edge_level = self.last_unwired_level.unwrap_or(level);
                if self.current.is_some() && self.pending_end.is_none() {
                    self.pending_end = Some(PendingEnd {
                        at,
                        level: edge_level,
                    });
                }
                if self.charge.is_none() {
                    self.start_charge(at, edge_level);
                }
            }
            // 拔线：先给充电周期收尾（`charge_min` 供放电周期引用），再开放电周期。
            // 失败就把完整边沿（时间 + 电量）留成待办，下一拍原样重试
            (Some(true), false) if !jitter => {
                if let Err(err) = self.finish_unplug(cfg, at, level) {
                    self.pending_edge = Some(PendingEdge { at, level });
                    return Err(err);
                }
            }
            // 服务晚于拔线启动：没有进行中的周期只能记一个估计起点。
            // 若状态里还留着充电周期（旧版状态没有 last_wired），先按拔线收尾
            (None, false) => {
                if self.charge.is_some() {
                    let charge_min = self.close_charge(cfg, at, Some(level), "", "unplugged")?;
                    if self.current.is_none() {
                        self.open(cfg, at, level, quality_for(cfg, level), charge_min)?;
                    }
                } else if self.current.is_none() {
                    self.open(cfg, at, level, "estimated", 0)?;
                }
            }
            _ => {}
        }

        // 跳变真正处理完（归档写成功）才推进 last_wired 并落盘。
        // finish_unplug 自己已经推进过，这里靠"内存状态和本拍是否一致"判断，
        // 不会重复写；中途失败会在上面返回，last_wired 保持旧值，下一拍重走
        if self.last_wired != Some(wired) {
            self.last_wired = Some(wired);
            self.persist(cfg)?;
            self.last_persist = Some(at);
        }

        // 进行中的周期定期落盘：online_s / offline_s / last_seen 只在内存里变，
        // 只在跳变时写盘的话，重启会把上次跳变之后的在线时长清零
        let due = self
            .last_persist
            .map(|t| (at - t).num_seconds() >= PERSIST_EVERY_S)
            .unwrap_or(true);
        if due && (self.current.is_some() || self.charge.is_some()) {
            self.persist(cfg)?;
            self.last_persist = Some(at);
        }

        Ok(())
    }

    /// 无响应时调用：长时间失联则收尾。
    pub fn on_offline(&mut self, cfg: &Config, at: DateTime<Local>) -> Result<()> {
        if self.offline_since.is_none() {
            self.offline_since = Some(at);
        }

        // 插线后设备就休眠了：最后一次采样已经是插线，按插线时刻正常收尾
        if let Some(p) = self.pending_end.clone() {
            if (at - p.at).num_seconds() >= cfg.cycle_debounce_min as i64 * 60 {
                self.close(cfg, p.at, Some(p.level), "", "plugged_in")?;
                self.pending_end = None;
                return Ok(());
            }
        }

        let dead_s = cfg.cycle_dead_hours as i64 * 3600;
        let Some(last) = self.last_online else {
            return Ok(());
        };
        if (at - last).num_seconds() <= dead_s {
            return Ok(());
        }

        if self.charge.is_some() {
            // 插着线却长时间没应答：多半是被收起来/关机了，结束时间只能取最后应答
            self.close_charge(cfg, last, None, "unknown_end", "no_reply")?;
        } else if self.current.is_some() {
            self.close(cfg, last, None, "unknown_end", "no_reply")?;
        }
        Ok(())
    }

    fn start_charge(&mut self, at: DateTime<Local>, level: u8) {
        self.charge = Some(Current {
            id: self.next_id,
            kind: Kind::Charge,
            start_at: at,
            start_level: Some(level),
            // 还在充：具体是 full 还是 partial 要等拔线那一刻才知道
            quality: "charging".to_string(),
            offline_s: 0,
            online_s: 0,
            charge_min: 0,
        });
        self.next_id += 1;
    }

    /// 拔线边沿的收尾：充电周期按拔线时刻与电量归档，然后开出放电周期。
    ///
    /// 两个动作都幂等：充电周期收尾成功后 `charge` 已清空，重试只会补开放电周期，
    /// 不会写出第二条充电记录。
    fn finish_unplug(&mut self, cfg: &Config, at: DateTime<Local>, level: u8) -> Result<()> {
        let charge_min = self.close_charge(cfg, at, Some(level), "", "unplugged")?;
        self.last_wired = Some(false);
        self.open(cfg, at, level, quality_for(cfg, level), charge_min)?;
        self.last_persist = Some(at);
        Ok(())
    }

    fn open(
        &mut self,
        cfg: &Config,
        at: DateTime<Local>,
        level: u8,
        quality: &str,
        charge_min: i64,
    ) -> Result<()> {
        // 防御：理论上不会重叠，真重叠了以新的为准，避免两段周期算同一段时间
        self.current = None;
        // 起点就用「检测到拔线的那一拍」，不做半拍补偿：
        // 这样与 history 的 wired 跳变行严格同源，两边对得上账。
        // session 前移半拍是因为会话往往只有几分钟，各偏一拍占比太大；
        // 周期动辄数小时，再引入第二套口径只会让两个数据源互相打架。
        let c = Current {
            id: self.next_id,
            kind: Kind::Discharge,
            start_at: at,
            start_level: Some(level),
            quality: quality.to_string(),
            offline_s: 0,
            online_s: 0,
            charge_min,
        };
        self.next_id += 1;
        self.current = Some(c);
        self.persist(cfg)
    }

    /// 放电周期收尾。`forced_quality` 非空时覆盖周期本身的质量（例如 unknown_end）。
    /// `end_level` 为 `None` 表示结束电量不可知（失联收尾），CSV 里写空而不是 0——
    /// 0 会被当成"真的耗到 0%"，那是伪造数据。
    ///
    /// 写盘失败时把记录**放回进行中**而不是丢掉：一次磁盘抖动不该让整段续航消失
    /// （审查 P1-02）。
    fn close(
        &mut self,
        cfg: &Config,
        at: DateTime<Local>,
        end_level: Option<u8>,
        forced_quality: &str,
        note: &str,
    ) -> Result<()> {
        let Some(c) = self.current.take() else {
            return Ok(());
        };
        let end = at.max(c.start_at);

        // 太短的插拔不配占一行：连续插拔不该在历史里留下碎渣
        if c.elapsed_s(end) < cfg.cycle_debounce_min as i64 * 60 {
            self.persist(cfg)?;
            return Ok(());
        }

        let quality = if forced_quality.is_empty() {
            c.quality.clone()
        } else {
            forced_quality.to_string()
        };
        let line = row_line(&c, end, end_level, &quality, note);
        if let Err(e) = util::append_line(&cfg.cycles_path(), &line) {
            self.current = Some(c);
            return Err(e);
        }
        self.persist(cfg)
    }

    /// 充电周期收尾，返回这次充电的分钟数（给紧随其后的放电周期当 `charge_min`）。
    fn close_charge(
        &mut self,
        cfg: &Config,
        at: DateTime<Local>,
        end_level: Option<u8>,
        forced_quality: &str,
        note: &str,
    ) -> Result<i64> {
        let Some(c) = self.charge.take() else {
            return Ok(0);
        };
        let end = at.max(c.start_at);
        let duration = c.elapsed_s(end);

        if duration < cfg.cycle_debounce_min as i64 * 60 {
            // 丢弃也要落盘：否则状态文件里还留着这条，重启后又被当成进行中
            self.persist(cfg)?;
            return Ok(0);
        }

        // 充电周期的质量只描述"充到没充到满"：
        // full / partial / estimated（起点未观测）/ unknown_end（失联收尾）。
        // 刻意不复用 charged，免得混进只统计放电周期的平均值里。
        let quality = if !forced_quality.is_empty() {
            forced_quality.to_string()
        } else if c.start_level.is_none() {
            "estimated".to_string()
        } else if end_level
            .map(|v| v >= cfg.cycle_full_level)
            .unwrap_or(false)
        {
            "full".to_string()
        } else {
            "partial".to_string()
        };

        let line = row_line(&c, end, end_level, &quality, note);
        if let Err(e) = util::append_line(&cfg.cycles_path(), &line) {
            self.charge = Some(c);
            return Err(e);
        }
        // 终态要立刻落盘：失联收尾这条路径以前不写状态，重启后旧快照会把
        // 已经入账的充电周期再恢复一次（审查 P1-02）
        self.persist(cfg)?;
        Ok((duration / 60).max(0))
    }

    /// 历史周期（按结束时间倒序）。
    ///
    /// 不能依赖"文件里的行是按时间追加的"：回填脚本会按历史顺序把旧周期补到
    /// 文件末尾，行序不再等于时间序。这里显式排序，接口契约才对得上。
    ///
    /// 服务侧用 `history_from`（与 `stats_from` 共用一次读盘），这个便捷版本
    /// 只给测试与一次性脚本用。
    #[cfg(test)]
    pub fn history(cfg: &Config, limit: usize) -> Vec<Value> {
        Self::history_from(&util::read_rows(&cfg.cycles_path()), limit)
    }

    /// 已经读进内存的行 → 历史列表。给 `/cycles` 复用，避免为列表和统计各读一次。
    pub fn history_from(rows: &[Vec<String>], limit: usize) -> Vec<Value> {
        let mut items: Vec<(i64, Value)> = rows
            .iter()
            .filter(|r| r.len() >= 12 && r[0] != "cycle_id")
            .filter_map(|r| {
                let duration = r[7].parse::<i64>().ok()?;
                // 排序键：结束时刻。旧数据缺失时退回 0，不丢行
                let end_unix = r[5].parse::<i64>().unwrap_or(0);
                // 旧数据没有第 13 列，按 0 处理；没有第 14 列，按放电处理
                let online = r.get(12).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                let kind = r.get(13).map(|s| s.as_str()).unwrap_or("discharge");
                Some((
                    end_unix,
                    json!({
                        "cycle_id": r[0].parse::<u64>().ok()?,
                        "kind": kind,
                        "start_at": r[1],
                        "end_at": r[4],
                        "start_level": r[3].parse::<u8>().ok(),
                        "end_level": r[6].parse::<u8>().ok(),
                        "duration_s": duration,
                        "duration_text": util::dur_text(duration),
                        "offline_s": r[8].parse::<i64>().unwrap_or(0),
                        "online_s": online,
                        "online_text": util::hours_text(online),
                        "charge_min": r[9].parse::<i64>().unwrap_or(0),
                        "quality": r[10],
                        "note": r[11],
                    }),
                ))
            })
            .collect();

        items.sort_by(|a, b| b.0.cmp(&a.0));
        items.truncate(limit.max(1));
        items.into_iter().map(|(_, v)| v).collect()
    }

    /// 只统计「满电出发」的放电周期，且只看最近 20 个。
    ///
    /// 起点不满的（partial）、起点靠猜的（estimated）、结束不可知的（unknown_end）
    /// 都不进平均——它们的时长天然偏短或偏长，混进来只会让续航数字失真。
    /// 充电周期同样不进：它的时长取决于你什么时候拔线，与电池续航无关。
    #[cfg(test)]
    pub fn stats(cfg: &Config) -> Value {
        Self::stats_from(&util::read_rows(&cfg.cycles_path()))
    }

    /// 同 `stats`，但复用已读入的行。
    pub fn stats_from(rows: &[Vec<String>]) -> Value {
        // 按结束时刻排序后再取"最近 20 个"：回填会打乱文件行序，
        // 不能拿文件末尾当时间末尾
        let mut items: Vec<(i64, i64)> = rows
            .iter()
            .filter(|r| r.len() >= 12 && r[0] != "cycle_id")
            .filter(|r| r.get(13).map(|k| k != "charge").unwrap_or(true))
            // charged_estimated 是旧版本留下的满电估计起点，仍然按满电看待
            .filter(|r| r[10] == "charged" || r[10] == "charged_estimated")
            .filter_map(|r| {
                let end_unix = r[5].parse::<i64>().unwrap_or(0);
                Some((end_unix, r[7].parse::<i64>().ok()?))
            })
            .collect();
        items.sort_by_key(|x| x.0);

        let start = items.len().saturating_sub(20);
        let window: Vec<i64> = items[start..].iter().map(|x| x.1).collect();

        if window.is_empty() {
            return Value::Null;
        }
        let sum: i64 = window.iter().sum();
        let avg = sum / window.len() as i64;
        json!({
            "count": window.len(),
            "avg_duration_s": avg,
            "avg_duration_text": util::dur_text(avg),
            "best": util::dur_text(*window.iter().max().unwrap()),
            "worst": util::dur_text(*window.iter().min().unwrap()),
            "window": "最近 20 个满电出发周期",
        })
    }
}

/// 一行 CSV。第 14 列 kind 是后加的，前 13 列的列位保持不变，旧数据照常解析。
fn row_line(
    c: &Current,
    end: DateTime<Local>,
    end_level: Option<u8>,
    quality: &str,
    note: &str,
) -> String {
    // 电量不可知时留空：写 0 会被误读成"真的耗到 0%"
    let start_level = c.start_level.map(|v| v.to_string()).unwrap_or_default();
    let end_level = end_level.map(|v| v.to_string()).unwrap_or_default();
    format!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
        c.id,
        util::rfc3339(c.start_at),
        util::unix(c.start_at),
        start_level,
        util::rfc3339(end),
        util::unix(end),
        end_level,
        c.elapsed_s(end),
        c.offline_s,
        c.charge_min,
        quality,
        note,
        c.online_s,
        c.kind.as_str(),
    )
}

fn quality_for(cfg: &Config, level: u8) -> &'static str {
    if level >= cfg.cycle_full_level {
        "charged"
    } else {
        "partial"
    }
}

fn ts_field(v: &Value, key: &str) -> Option<DateTime<Local>> {
    v.get(key)
        .and_then(Value::as_i64)
        .and_then(|s| DateTime::from_timestamp(s, 0))
        .map(|t| t.with_timezone(&Local))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone};

    fn cfg(name: &str) -> Config {
        let mut c = Config::default();
        c.data_dir =
            std::env::temp_dir().join(format!("hidread-cycle-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c.data_dir);
        std::fs::create_dir_all(&c.data_dir).unwrap();
        c
    }

    fn t(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 18, h, m, 0).unwrap()
    }

    /// 按类型取行；旧行没有 kind 列，视为放电
    fn rows(c: &Config, kind: &str) -> Vec<Vec<String>> {
        util::read_rows(&c.cycles_path())
            .into_iter()
            .filter(|r| !r.is_empty() && r[0] != "cycle_id")
            .filter(|r| r.get(13).map(|k| k == kind).unwrap_or(kind == "discharge"))
            .collect()
    }

    #[test]
    fn unplug_starts_and_plug_finishes() {
        let c = cfg("basic");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 100, true).unwrap(); // 插线充电
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 拔线 → 开周期

        let cur = s.current_json(t(15, 0), Some(80));
        assert_eq!(cur["quality"], "charged");
        assert_eq!(cur["elapsed_text"], "5h00m");
        assert_eq!(cur["pending"], false);

        // 电量掉到 3% 也不再收尾——旧版的 10% 阈值已经取消
        s.on_sample(&c, t(19, 0), 3, false).unwrap();
        assert_eq!(
            s.current_json(t(19, 0), Some(3))["elapsed_text"],
            "9h00m",
            "低电量不应结束周期"
        );

        // 20:00 插线：先挂起，不立刻落盘
        s.on_sample(&c, t(20, 0), 3, true).unwrap();
        assert_eq!(s.current_json(t(20, 3), Some(3))["pending"], true);
        assert_eq!(
            s.current_json(t(20, 3), Some(3))["elapsed_text"],
            "10h00m",
            "插线后时长应冻结在插线时刻"
        );
        assert!(rows(&c, "discharge").is_empty(), "确认前不写放电记录");

        // 防抖窗口走完才落盘
        s.on_sample(&c, t(20, 5), 3, true).unwrap();
        assert!(s.current_json(t(20, 6), Some(3)).is_null());

        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1);
        assert_eq!(discharge[0][7], "36000", "10:00→20:00 应为 10 小时");
        assert_eq!(discharge[0][10], "charged");
        assert_eq!(discharge[0][11], "plugged_in");
        assert_eq!(discharge[0][9], "60", "9:00→10:00 的充电应记为 60 分钟");
    }

    #[test]
    fn plug_end_level_uses_last_wireless_reading() {
        let c = cfg("inflated-plug");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 100, true).unwrap(); // 启动即充电
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 拔线，放电从 100% 开始
        s.on_sample(&c, t(19, 0), 10, false).unwrap(); // 用到 10%
        s.on_sample(&c, t(20, 0), 40, true).unwrap(); // 插线瞬间跳到 40%（虚高）

        // 防抖窗口内卡片就该显示真实终点，而不是插线瞬间的读数
        assert_eq!(
            s.current_json(t(20, 1), Some(40))["end_level"],
            10,
            "插线瞬间的读数不能当放电终点"
        );

        s.on_sample(&c, t(20, 5), 45, true).unwrap(); // 防抖确认

        let discharge = rows(&c, "discharge");
        assert_eq!(
            discharge[0][6], "10",
            "结束电量应取插线前最后一次无线读数"
        );

        s.on_sample(&c, t(21, 0), 100, false).unwrap(); // 充满拔线
        let charge = rows(&c, "charge");
        // 第一段是 9:00→10:00 的充电，最后一段才是插线后这轮
        let last = charge.last().expect("应写入充电周期");
        assert_eq!(last[3], "10", "充电起点应与放电终点一致，不用虚高值");
        assert_eq!(last[6], "100");
    }

    #[test]
    fn charge_cycle_is_recorded_on_unplug() {
        let c = cfg("charge-record");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 5, true).unwrap(); // 插线时只剩 5%
        s.on_sample(&c, t(9, 30), 60, true).unwrap();

        let ch = s.charge_json(t(9, 30));
        assert_eq!(ch["elapsed_text"], "30m", "充电中应能显示已经充了多久");
        assert_eq!(ch["start_level"], 5);
        assert!(s.current_json(t(9, 30), Some(60)).is_null(), "此时没有放电周期");

        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 充满后拔线

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][1], util::rfc3339(t(9, 0)));
        assert_eq!(charge[0][4], util::rfc3339(t(10, 0)));
        assert_eq!(charge[0][7], "3600");
        assert_eq!(charge[0][10], "full", "拔线时已满电");
        assert_eq!(charge[0][13], "charge");

        let discharge = rows(&c, "discharge");
        assert!(discharge.is_empty(), "拔线后放电周期才开始，尚未落盘");
        assert_eq!(s.current_json(t(10, 1), Some(100))["start_level"], 100);

        // 再插线并等防抖确认：这条放电周期要把刚才 60 分钟的充电写进 charge_min
        s.on_sample(&c, t(11, 0), 100, true).unwrap();
        s.on_sample(&c, t(11, 5), 100, true).unwrap();
        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1);
        assert_eq!(discharge[0][9], "60", "充电 60 分钟应折算进放电记录");
        assert_eq!(
            s.charge_json(t(11, 6))["start_at"],
            util::rfc3339(t(11, 0)),
            "插回线后又开始一轮新的充电周期"
        );
    }

    #[test]
    fn charge_ends_partial_when_unplugged_early() {
        let c = cfg("charge-partial");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 10, true).unwrap();
        s.on_sample(&c, t(9, 40), 55, false).unwrap(); // 只充到 55%

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][10], "partial");
        assert_eq!(charge[0][6], "55", "结束电量应是拔线那一刻的读数");
    }

    #[test]
    fn brief_plug_does_not_split_cycle() {
        let c = cfg("jitter-plug");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 拔线
        s.on_sample(&c, t(10, 30), 90, true).unwrap(); // 插上（可能只是想看一眼）
        s.on_sample(&c, t(10, 32), 90, false).unwrap(); // 2 分钟又拔了

        let cur = s.current_json(t(10, 32), Some(90));
        assert_eq!(cur["pending"], false, "手抖插线应被撤销");
        assert_eq!(cur["start_at"], util::rfc3339(t(10, 0)), "起点不能重算");

        s.on_sample(&c, t(20, 0), 20, true).unwrap();
        s.on_sample(&c, t(20, 5), 20, true).unwrap();

        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1);
        assert_eq!(discharge[0][7], "36000", "抖动不能把 10 小时切成两段");
        assert!(
            rows(&c, "charge").is_empty(),
            "2 分钟的手抖插线不该留下充电记录"
        );
    }

    #[test]
    fn short_cycle_is_discarded() {
        let c = cfg("too-short");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(10, 0), 100, true).unwrap();
        s.on_sample(&c, t(11, 0), 100, false).unwrap(); // 拔线
        s.on_sample(&c, t(11, 3), 100, true).unwrap(); // 3 分钟就插回
        s.on_sample(&c, t(11, 8), 100, true).unwrap(); // 防抖窗口确认

        assert!(
            rows(&c, "discharge").is_empty(),
            "3 分钟的误插拔不该写进放电历史"
        );
        assert!(s.current_json(t(11, 9), None).is_null());
    }

    #[test]
    fn low_start_level_is_partial() {
        let c = cfg("partial");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 15, true).unwrap();
        s.on_sample(&c, t(9, 30), 15, false).unwrap(); // 只充到 15% 就拔

        assert_eq!(s.current_json(t(10, 0), Some(14))["quality"], "partial");
    }

    #[test]
    fn pending_end_survives_restart() {
        let c = cfg("restart-pending");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap();
        s.on_sample(&c, t(20, 0), 5, true).unwrap(); // 挂起收尾

        let mut s2 = CycleStore::load(&c);
        s2.on_sample(&c, t(20, 3), 5, true).unwrap();
        assert_eq!(
            s2.current_json(t(20, 3), Some(5))["pending"],
            true,
            "重启后仍应记得在等确认"
        );

        s2.on_sample(&c, t(20, 6), 5, true).unwrap();
        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1);
        assert_eq!(
            discharge[0][5],
            util::unix(t(20, 0)).to_string(),
            "结束时间应是最初的插线时刻"
        );
    }

    #[test]
    fn charge_survives_restart() {
        let c = cfg("charge-restart");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 20, true).unwrap();

        let mut s2 = CycleStore::load(&c);
        let ch = s2.charge_json(t(9, 30));
        assert_eq!(ch["start_at"], util::rfc3339(t(9, 0)), "重启后充电起点不能重算");
        assert_eq!(ch["start_level"], 20);

        // 重启后拔线：不能因为"第一次采样"就误判成 estimated 放电
        s2.on_sample(&c, t(10, 0), 100, false).unwrap();
        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][7], "3600");
        assert_eq!(s2.current_json(t(10, 1), Some(100))["quality"], "charged");
    }

    #[test]
    fn legacy_charge_started_state_still_loads() {
        let c = cfg("legacy-charge");
        // 0.2.8 的状态文件只有 charge_started_unix，没有 id / 起点电量
        let v = json!({
            "last_seen_unix": util::unix(t(9, 0)),
            "charge_started_unix": util::unix(t(9, 0)),
        });
        util::write_json_atomic(&c.cycle_state_path(), &v).unwrap();

        let mut s = CycleStore::load(&c);
        let ch = s.charge_json(t(9, 30));
        assert_eq!(ch["start_at"], util::rfc3339(t(9, 0)));
        assert!(ch["start_level"].is_null(), "旧状态没有起点电量，不能瞎猜");

        s.on_sample(&c, t(10, 0), 100, false).unwrap();
        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][10], "estimated");
        assert_eq!(charge[0][3], "", "起点电量未知就留空");
    }

    #[test]
    fn charge_online_time_counts_while_charging() {
        let c = cfg("charge-online");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 40, true).unwrap();
        for step in [30, 60, 90] {
            s.on_sample(&c, t(9, 0) + ChronoDuration::seconds(step), 41, true)
                .unwrap();
        }
        let ch = s.charge_json(t(9, 2));
        assert_eq!(ch["online_s"], 90, "充电时鼠标一直在线，3×30s 应全部计入");
        assert_eq!(ch["offline_s"], 0);
    }

    #[test]
    fn long_offline_closes_as_unknown_end() {
        let c = cfg("offline");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 开周期
        s.on_sample(&c, t(11, 0), 95, false).unwrap(); // 还在用

        // 设备再也不回来：失联超过 cycle_dead_hours 必须收尾，不能变僵尸
        s.on_offline(&c, t(11, 0) + ChronoDuration::hours(25))
            .unwrap();

        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1);
        assert_eq!(discharge[0][10], "unknown_end");
    }

    #[test]
    fn long_offline_closes_charge_as_unknown_end() {
        let c = cfg("offline-charge");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 30, true).unwrap();
        s.on_sample(&c, t(9, 30), 60, true).unwrap();

        s.on_offline(&c, t(9, 30) + ChronoDuration::hours(25))
            .unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][10], "unknown_end");
        assert_eq!(charge[0][6], "", "结束电量不可知时留空");
        assert!(s.charge_json(t(9, 30) + ChronoDuration::hours(25)).is_null());
    }

    #[test]
    fn stats_only_count_charged_discharges() {
        let c = cfg("stats");
        let header = "cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note,online_s,kind";
        util::append_line(&c.cycles_path(), header).unwrap();
        for (i, (dur, q, kind)) in [
            (100_000, "charged", "discharge"),
            (50_000, "partial", "discharge"),
            (80_000, "unknown_end", "discharge"),
            (3_600, "full", "charge"),
        ]
        .iter()
        .enumerate()
        {
            util::append_line(
                &c.cycles_path(),
                &format!("{i},x,0,100,y,0,10,{dur},0,30,{q},ok,0,{kind}"),
            )
            .unwrap();
        }

        let st = CycleStore::stats(&c);
        assert_eq!(st["count"], 1, "只统计满电出发的放电周期");
        assert_eq!(st["avg_duration_text"], util::dur_text(100_000));
    }

    #[test]
    fn restart_while_discharging_keeps_cycle() {
        let c = cfg("restart-discharge");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap();

        // 放电中重启：周期应从状态文件续上，而不是重开一个
        let mut s2 = CycleStore::load(&c);
        s2.on_sample(&c, t(11, 0), 90, false).unwrap();
        let cur = s2.current_json(t(11, 0), Some(90));
        assert_eq!(cur["start_at"], util::rfc3339(t(10, 0)));
        assert_eq!(cur["elapsed_text"], "1h00m");

        assert!(
            rows(&c, "discharge").is_empty(),
            "进行中周期不应提前落盘"
        );
    }

    #[test]
    fn online_time_survives_restart_between_transitions() {
        let c = cfg("persist-online");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(10, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 开周期

        // 连续 30s 采样跨过 5 分钟落盘点：内存 390s，盘上 300s
        for i in 1..=13 {
            s.on_sample(&c, t(10, 0) + ChronoDuration::seconds(30 * i), 99, false)
                .unwrap();
        }
        assert_eq!(
            s.current_json(t(10, 7), Some(99))["online_s"],
            390,
            "内存里应持续累加"
        );

        let s2 = CycleStore::load(&c);
        assert_eq!(
            s2.current_json(t(10, 7), Some(99))["online_s"],
            300,
            "重启后至少要保住最后一次落盘的在线时长，不能归零"
        );
    }

    #[test]
    fn online_time_ignores_sleep_gaps() {
        let c = cfg("online");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(10, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 拔线 → 开周期

        for step in [30, 60, 90] {
            s.on_sample(&c, t(10, 0) + ChronoDuration::seconds(step), 99, false)
                .unwrap();
        }
        assert_eq!(
            s.current_json(t(10, 2), Some(99))["online_s"],
            90,
            "连续应答的 3×30s 应计入在线"
        );

        // 鼠标休眠 10 分钟后再醒来：这段空档是休息，不是使用
        s.on_sample(&c, t(10, 11), 99, false).unwrap();
        let cur = s.current_json(t(10, 11), Some(99));
        assert_eq!(cur["online_s"], 90, "超过两拍的长间隔不计入在线");
        assert_eq!(cur["elapsed_text"], "11m", "墙钟照常累计");
    }

    #[test]
    fn unknown_end_leaves_end_level_blank() {
        let c = cfg("blank-end");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(10, 0), 100, false).unwrap();
        s.on_sample(&c, t(11, 0), 95, false).unwrap();
        s.on_offline(&c, t(11, 0) + ChronoDuration::hours(25))
            .unwrap();

        let discharge = rows(&c, "discharge");
        assert_eq!(
            discharge[0][6], "",
            "结束电量不可知时留空，写 0 是伪造数据"
        );

        let h = CycleStore::history(&c, 10);
        let row = h.iter().find(|r| r["kind"] == "discharge").unwrap();
        assert!(row["end_level"].is_null());
    }

    #[test]
    fn history_reads_online_and_kind_columns() {
        let c = cfg("history-online");
        util::append_line(
            &c.cycles_path(),
            "cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note,online_s,kind",
        )
        .unwrap();
        util::append_line(
            &c.cycles_path(),
            "1,x,0,100,y,36000,20,36000,0,30,charged,plugged_in,12345,discharge",
        )
        .unwrap();
        util::append_line(
            &c.cycles_path(),
            "2,x,0,5,y,72000,100,3600,0,0,full,unplugged,3600,charge",
        )
        .unwrap();

        let h = CycleStore::history(&c, 2);
        assert_eq!(h[0]["kind"], "charge", "最新一条是充电周期");
        assert_eq!(h[0]["online_text"], util::hours_text(3600));
        assert_eq!(h[1]["online_s"], 12345);
        assert_eq!(h[1]["end_level"], 20);
        assert_eq!(h[1]["kind"], "discharge");
    }

    #[test]
    fn history_sorts_by_end_time_not_file_order() {
        let c = cfg("history-sort");
        // 回填脚本会把旧周期追加到文件末尾：行序 ≠ 时间序
        for (id, end_unix, kind) in [
            (1, 100, "discharge"),
            (2, 300, "charge"),
            (3, 200, "discharge"),
        ] {
            util::append_line(
                &c.cycles_path(),
                &format!("{id},x,0,100,y,{end_unix},50,60,0,0,charged,plugged_in,30,{kind}"),
            )
            .unwrap();
        }

        let h = CycleStore::history(&c, 10);
        let ids: Vec<u64> = h
            .iter()
            .map(|r| r["cycle_id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![2, 3, 1], "应按结束时间倒序，而不是文件顺序");
    }

    #[test]
    fn online_text_stays_in_hours() {
        // 在线时长不换算成天：50h51m 比 2d02h 直观
        assert_eq!(util::hours_text(183_066), "50h51m");
        assert_eq!(util::hours_text(86_400), "24h");
        assert_eq!(util::hours_text(3_600), "1h");
        assert_eq!(util::hours_text(300), "5m");
        // 墙钟仍按天，两者语义不同
        assert_eq!(util::dur_text(183_066), "2d02h");
    }

    #[test]
    fn old_rows_without_new_columns_still_parse() {
        let c = cfg("old-csv");
        util::append_line(
            &c.cycles_path(),
            "cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note",
        )
        .unwrap();
        util::append_line(
            &c.cycles_path(),
            "1,x,0,100,y,0,20,36000,0,30,charged,plugged_in",
        )
        .unwrap();

        let h = CycleStore::history(&c, 1);
        assert_eq!(h[0]["online_s"], 0, "旧行没有第 13 列，按 0 处理");
        assert_eq!(h[0]["kind"], "discharge", "旧行没有第 14 列，按放电处理");
    }

    /// 拔线重试必须用它自己的电量：中途重新插线不能被吞掉，也不能把新电量
    /// 写进旧边沿的那条记录。
    #[test]
    fn pending_unplug_keeps_its_own_level() {
        let c = cfg("edge-level");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap(); // 插线充电

        // 断盘：10:00 拔线（93%）这一拍归档失败
        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(10, 0), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 盘恢复后又插上：先按 10:00 / 93% 补完旧边沿，再记录这次插线
        s.on_sample(&c, t(10, 5), 93, true).unwrap();
        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(
            charge[0][6], "93",
            "终点电量必须是第一次拔线时的读数，不能用后来的 100%"
        );
        assert_eq!(charge[0][4], util::rfc3339(t(10, 0)));
        assert_eq!(charge[0][7], "3600", "9:00→10:00");

        // 这次插线没有被吞掉：11:00 拔线按正常流程收尾
        s.on_sample(&c, t(11, 0), 100, false).unwrap();
        assert_eq!(rows(&c, "discharge").len(), 1, "10:00→10:05 那段放电");
        assert_eq!(rows(&c, "charge").len(), 2, "10:05→11:00 这次充电要入账");
    }

    /// 审查 P1-03 第二轮：拔线那一拍归档失败，不能把 last_wired 提前推进，
    /// 否则后续无线样本都走空分支，充电周期永远收不了尾；重试也不该让边界后漂。
    #[test]
    fn unplug_retry_keeps_original_boundary() {
        let c = cfg("unplug-retry");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap(); // 插线充电

        // 断盘：cycles.csv 变成目录，拔线这一拍的归档必然失败
        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(10, 0), 90, false).is_err());

        // 盘恢复，下一拍仍是无线：必须重走拔线分支，且边界仍是首次观测到的 10:00
        std::fs::remove_dir_all(&path).unwrap();
        s.on_sample(&c, t(10, 5), 90, false).unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1, "充电周期要补上");
        assert_eq!(
            charge[0][4],
            util::rfc3339(t(10, 0)),
            "终点是第一次看到拔线的那一拍，不是重试的那一拍"
        );
        let cur = s.current_json(t(10, 6), Some(90));
        assert_eq!(cur["start_at"], util::rfc3339(t(10, 0)));
    }

    /// 审查 P1-03：防抖窗口已过、这一拍恰好已经拔线，两个周期都要正常结算。
    ///
    /// 旧实现把这种样本一律当"手抖"撤销：上一段放电没有确认、充电卡继续计时。
    #[test]
    fn expired_pending_then_unplugged_settles_both() {
        let c = cfg("expired-unplug");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(9, 0), 100, true).unwrap(); // 插线充电
        s.on_sample(&c, t(10, 0), 100, false).unwrap(); // 拔线 → 开放电
        s.on_sample(&c, t(20, 0), 20, false).unwrap(); // 用到 20%

        // 插线：挂起收尾，同时开始充电
        s.on_sample(&c, t(20, 0), 20, true).unwrap();
        // 4:50 仍插着线，但还没过 5 分钟窗口
        s.on_sample(&c, t(20, 0) + ChronoDuration::seconds(290), 20, true)
            .unwrap();
        assert!(s.current_json(t(20, 0), Some(20))["pending"]
            .as_bool()
            .unwrap_or(false));

        // 下一次成功样本在 5:50，已经拔线（中间没有其他样本）
        let unplug = t(20, 0) + ChronoDuration::seconds(350);
        s.on_sample(&c, unplug, 20, false).unwrap();

        let discharge = rows(&c, "discharge");
        assert_eq!(discharge.len(), 1, "过窗后必须确认上一段放电");
        assert_eq!(
            discharge[0][5],
            util::unix(t(20, 0)).to_string(),
            "放电结束时间应是插线那一刻"
        );

        // 两条充电记录：开头 9:00→10:00 那段，以及这次 20:00→20:05:50
        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 2, "这次插线是真的充电，也要收尾");
        let last = charge.last().unwrap();
        assert_eq!(last[4], util::rfc3339(unplug), "充电终点是拔线那一刻");
        assert_eq!(last[10], "partial", "只充到 20%，不是充满");

        let cur = s.current_json(unplug + ChronoDuration::seconds(1), Some(20));
        assert_eq!(
            cur["start_at"],
            util::rfc3339(unplug),
            "拔线后应开出新的放电周期"
        );
        assert!(!cur["pending"].as_bool().unwrap_or(true));
    }

    /// 299 秒仍算手抖：撤销收尾，放电周期不被切开。
    #[test]
    fn pending_within_debounce_is_still_jitter() {
        let c = cfg("pending-299");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(10, 0), 100, true).unwrap();
        s.on_sample(&c, t(11, 0), 100, false).unwrap();
        s.on_sample(&c, t(12, 0), 90, true).unwrap();
        s.on_sample(&c, t(12, 0) + ChronoDuration::seconds(299), 90, false)
            .unwrap();

        assert!(rows(&c, "discharge").is_empty(), "窗口内拔线是手抖");
        assert_eq!(
            s.current_json(t(12, 10), Some(90))["start_at"],
            util::rfc3339(t(11, 0)),
            "放电周期起点不变"
        );
        assert!(s.charge_json(t(12, 10)).is_null(), "未过窗的充电一并丢弃");
    }

    /// 审查 P1-02：充电周期收尾后要立刻落盘，重启不能把它又恢复成进行中。
    #[test]
    fn closed_charge_is_not_resurrected_after_restart() {
        let c = cfg("charge-reopen");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 10, true).unwrap();
        s.on_sample(&c, t(9, 30), 60, true).unwrap();
        // 长时间没应答：充电周期按最后应答收尾
        s.on_offline(&c, t(9, 30) + ChronoDuration::hours(25))
            .unwrap();
        assert_eq!(rows(&c, "charge").len(), 1);

        // 重启：状态里不能再有这条充电周期，否则拔线时会二次入账
        let s2 = CycleStore::load(&c);
        assert!(
            s2.charge_json(t(9, 30) + ChronoDuration::hours(26))
                .is_null(),
            "已入账的充电周期不能被旧快照恢复"
        );
    }

    /// 审查 P1-02：状态文件里的 id 若已在 CSV 中，不再恢复成进行中。
    #[test]
    fn restart_skips_already_archived_cycle() {
        let c = cfg("cycle-dedupe");
        util::append_line(
            &c.cycles_path(),
            &format!(
                "7,x,{},{},y,{},20,36000,0,0,charged,plugged_in,100,discharge",
                util::unix(t(10, 0)),
                util::unix(t(12, 0)),
                util::unix(t(12, 0))
            ),
        )
        .unwrap();
        util::write_json_atomic(
            &c.cycle_state_path(),
            &json!({
                "id": 7,
                "start_unix": util::unix(t(10, 0)),
                "start_level": 100,
                "quality": "charged",
                "last_seen_unix": util::unix(t(12, 0)),
            }),
        )
        .unwrap();

        let s = CycleStore::load(&c);
        assert!(
            s.current_json(t(13, 0), Some(80)).is_null(),
            "已归档的周期不该被恢复"
        );
    }
}
