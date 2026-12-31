//! 周期记录：放电周期（拔线 → 再插线）与充电周期（插线 → 再拔线）。
//!
//! 正常采样只认插拔线，长期失联后才检查无线电量是否明显回升。
//! 防抖（`cycle_debounce_min`）对两个方向都生效：
//! - 插线后不足 N 分钟又拔线 → 判为手抖，撤销这次插线，放电周期继续计时，
//!   未满窗口的充电周期一并丢弃；
//! - 整段周期不足 N 分钟 → 判为误插拔，直接丢弃，不写 CSV。
//!
//! 插线时放电周期的收尾是**延迟确认**的：先挂进 `pending_end`，等防抖窗口过去
//! 才落盘，但记录的结束时间仍是插线时刻。这样不必事后回滚已写的 CSV。
//! 充电周期在拔线那一刻落盘——它与放电周期的起点共用同一次跳变，不需要第二次确认。

use anyhow::{Context, Result};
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

/// 周期类型，写入 CSV 第 14 列 kind。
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
    /// 统计与快照、账本统一按两端 Unix 秒相减。旧快照可能同时把短失败
    /// 算入在线和离线，输出时优先保留原先计入的在线时长。
    fn times_at(&self, end: DateTime<Local>) -> (i64, i64, i64) {
        let elapsed = (end.timestamp() - self.start_at.timestamp()).max(0);
        let online = self.online_s.min(elapsed);
        (elapsed, online, self.offline_s.min(elapsed - online))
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

// 只比较无线读数，留出电压回弹的余量。
const RECHARGE_RISE: u8 = 10;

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
    /// 已经发生、但还没归属到任何周期的在线秒数。
    ///
    /// 拔线归档失败时，新周期还没开出来，这段时间先攒着；等新周期开出
    /// （`finish_unplug`）再一次性补给它。不能因为归档失败就把设备应答
    /// 当成"没在线"。
    pending_credit_s: i64,
    /// 内存状态已经推进、但还没成功写进快照。写失败时下一拍重试，
    /// 避免状态文件停在旧值上（重启后会把已处理的跳变再处理一遍）。
    dirty: bool,
    /// 已写入 CSV、但还没被放电周期引用的充电分钟数。
    ///
    /// `close_charge` 写完行、`persist` 失败时，`charge` 已经被取走；重试会走
    /// "没有充电周期"的分支，若只返回 0，紧随其后的放电周期就丢掉了这段时长。
    pending_charge_min: Option<i64>,
    /// 已经决定、但还没写进账本的拔线边沿：记完整的时间与电量。
    ///
    /// 只记时间是不够的——重试时若拿新样本的电量配旧时间，同一条记录就被
    /// 拼成了两段样本（旧电量 vs 新电量），中间的重新插线也会被吞掉。
    pending_edge: Option<PendingEdge>,
}

impl CycleStore {
    #[cfg(test)]
    fn load(cfg: &Config) -> Self {
        Self::try_load(cfg).unwrap()
    }

    pub fn try_load(cfg: &Config) -> Result<Self> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct State {
            #[serde(rename = "start_at")]
            _start_at: Option<String>,
            id: Option<u64>,
            start_unix: Option<i64>,
            start_level: Option<u8>,
            quality: Option<String>,
            offline_s: Option<i64>,
            online_s: Option<i64>,
            charge_min: Option<i64>,
            charge_id: Option<u64>,
            charge_start_unix: Option<i64>,
            charge_start_level: Option<u8>,
            charge_quality: Option<String>,
            charge_offline_s: Option<i64>,
            charge_online_s: Option<i64>,
            last_seen_unix: Option<i64>,
            last_wired: Option<bool>,
            last_unwired_level: Option<u8>,
            pending_at_unix: Option<i64>,
            pending_level: Option<u8>,
            pending_credit_s: Option<i64>,
            pending_charge_min: Option<i64>,
            pending_edge_at_unix: Option<i64>,
            pending_edge_level: Option<u8>,
        }
        let path = cfg.cycle_state_path();
        let state = util::read_json_file::<State>(&path)
            .with_context(|| format!("请检查 {}，旧快照请先用 migrate-cycles.ps1 -Mode state 迁移", path.display()))?;
        // 若快照明确记录同一 ID 的类型，必须与账本一致。
        let (next_id, archived) = util::ledger_ids(&cfg.cycles_path(), "cycle_id", |row| {
            if !Self::valid_row(row) {
                return false;
            }
            if let (Some(v), Ok(id)) = (&state, row[0].parse::<u64>()) {
                let charge = row[13] == "charge";
                if (v.charge_id == Some(id) && !charge) || (v.id == Some(id) && charge) {
                    return false;
                }
            }
            true
        }).context("周期账本需为 14 列，请检查残行；旧账本请先用 migrate-cycles.ps1 迁移")?;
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
            pending_credit_s: 0,
            dirty: false,
            pending_charge_min: None,
            pending_edge: None,
        };
        let Some(v) = state else {
            return Ok(store);
        };
        let time = |ts| DateTime::from_timestamp(ts, 0)
            .map(|t| t.with_timezone(&Local))
            .with_context(|| format!("周期时间戳无效：{}", path.display()));
        let charge_start = v.charge_start_unix;
        anyhow::ensure!(
            v.id.is_some() == v.start_unix.is_some()
                && v.charge_id.is_some() == charge_start.is_some()
                && (charge_start.is_none() || v.last_wired.is_some())
                && v.pending_at_unix.is_some() == v.pending_level.is_some()
                && v.pending_edge_at_unix.is_some() == v.pending_edge_level.is_some()
                && (v.start_unix.is_some() || charge_start.is_some() || v.last_wired.is_some()
                    || v.pending_edge_at_unix.is_some() || v.pending_charge_min.is_some()),
            "周期状态字段不完整：{}", path.display()
        );
        anyhow::ensure!(
            [v.online_s, v.offline_s, v.charge_online_s, v.charge_offline_s, v.charge_min,
             v.pending_credit_s, v.pending_charge_min].into_iter().flatten().all(|n| n >= 0),
            "周期时长不能为负：{}", path.display()
        );
        // quality 将直接写入无转义的 CSV，不能携带分隔符或换行。
        for quality in [v.quality.as_deref(), v.charge_quality.as_deref()].into_iter().flatten() {
            anyhow::ensure!(!quality.trim().is_empty() && !quality.contains([',', '\r', '\n']),
                "周期质量字段无效：{}", path.display());
        }
        if let (Some(id), Some(start)) = (v.id, v.start_unix) {
            let start_at = time(start)?;
            store.next_id = store.next_id.max(id.checked_add(1).context("周期 ID 已用尽")?);
            if !archived.contains(&id) {
                store.current = Some(Current {
                    id,
                    kind: Kind::Discharge,
                    start_at,
                    start_level: v.start_level,
                    quality: v.quality.unwrap_or_else(|| "partial".into()),
                    offline_s: v.offline_s.unwrap_or(0),
                    online_s: v.online_s.unwrap_or(0),
                    charge_min: v.charge_min.unwrap_or(0),
                });
            }
        }
        if let (Some(id), Some(start)) = (v.charge_id, charge_start) {
            let start_at = time(start)?;
            store.next_id = store.next_id.max(id.checked_add(1).context("周期 ID 已用尽")?);
            if !archived.contains(&id) {
                store.charge = Some(Current {
                    id,
                    kind: Kind::Charge,
                    start_at,
                    start_level: v.charge_start_level,
                    quality: v.charge_quality.unwrap_or_else(|| "estimated".into()),
                    offline_s: v.charge_offline_s.unwrap_or(0),
                    online_s: v.charge_online_s.unwrap_or(0),
                    charge_min: 0,
                });
            }
        }

        store.last_online = v.last_seen_unix.map(time).transpose()?;
        store.last_wired = v.last_wired;
        store.last_unwired_level = v.last_unwired_level;
        if let (Some(ts), Some(level)) = (v.pending_at_unix, v.pending_level) {
            store.pending_end = Some(PendingEnd { at: time(ts)?, level });
        }
        store.pending_credit_s = v.pending_credit_s.unwrap_or(0);
        store.pending_charge_min = v.pending_charge_min;
        if let (Some(ts), Some(level)) = (v.pending_edge_at_unix, v.pending_edge_level) {
            store.pending_edge = Some(PendingEdge { at: time(ts)?, level });
        }
        // 状态自相矛盾（已拔线却还留着充电周期或未消费的边沿）：多半是上次在写盘中途退出。
        // 边沿已经完成收尾时，快照可能是 open 内部写下的：把待归属秒数补给新周期，
        // 丢弃旧边沿，避免重启后把已经开出的放电周期再替换一次。
        if store.last_wired == Some(false) {
            store.charge = None;
            if store.pending_edge.take().is_some() {
                if let Some(c) = store.current.as_mut() {
                    c.online_s += store.pending_credit_s;
                }
                store.pending_credit_s = 0;
            }
        }
        // current 已经带着 charge_min 时，残留的待衔接分钟数作废
        if store.current.is_some() {
            store.pending_charge_min = None;
        }
        Ok(store)
    }

    pub(crate) fn valid_row(r: &[String]) -> bool {
        if r.len() != 14 {
            return false;
        }
        if r[0] == "cycle_id" {
            return r[12] == "online_s" && r[13] == "kind";
        }
        let time = |s: &str| DateTime::from_timestamp(s.parse().ok()?, 0);
        let duration = |s: &String| s.parse::<i64>().is_ok_and(|n| n >= 0);
        r[0].parse::<u64>().is_ok()
            && matches!((time(&r[2]), time(&r[5])), (Some(a), Some(b)) if a <= b)
            && r[7..10].iter().all(duration)
            && !r[10].is_empty()
            && duration(&r[12])
            && matches!(r[13].as_str(), "charge" | "discharge")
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
            && self.pending_edge.is_none()
            && self.pending_charge_min.is_none()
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
            // 起点电量未知时写 null。
            v["charge_start_level"] = json!(c.start_level);
            v["charge_quality"] = json!(c.quality);
            v["charge_offline_s"] = json!(c.offline_s);
            v["charge_online_s"] = json!(c.online_s);
        }
        if let Some(p) = &self.pending_end {
            v["pending_at_unix"] = json!(util::unix(p.at));
            v["pending_level"] = json!(p.level);
        }
        if let Some(e) = &self.pending_edge {
            v["pending_edge_at_unix"] = json!(util::unix(e.at));
            v["pending_edge_level"] = json!(e.level);
        }
        if self.pending_credit_s != 0 {
            v["pending_credit_s"] = json!(self.pending_credit_s);
        }
        if let Some(m) = self.pending_charge_min {
            v["pending_charge_min"] = json!(m);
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
                let (d, online, offline) = c.times_at(end);
                json!({
                    "start_at": util::rfc3339(c.start_at),
                    "elapsed_s": d,
                    "elapsed_text": util::dur_text(d),
                    "start_level": c.start_level,
                    "last_level": last_level,
                    // 插线那一刻的电量；周期没结束时为 null，前端据此决定是否显示箭头
                    "end_level": self.pending_end.as_ref().map(|p| p.level),
                    "quality": c.quality,
                    "offline_s": offline,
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
                let (d, online, offline) = c.times_at(now);
                json!({
                    "start_at": util::rfc3339(c.start_at),
                    "elapsed_s": d,
                    "elapsed_text": util::dur_text(d),
                    "start_level": c.start_level,
                    "quality": c.quality,
                    "offline_s": offline,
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
        // 恢复首拍也检查失联，覆盖关机、睡眠期间没有失败采样的情况。
        let gap = self.long_gap(cfg, at);
        if let Some(last) = gap {
            self.on_offline(cfg, at)?;
            if let Some(c) = self.current.as_mut().filter(|_| self.pending_end.is_none()) {
                let rise = self.last_unwired_level.map(|v| level.saturating_sub(v));
                if !wired && rise.is_some_and(|v| v >= RECHARGE_RISE) {
                    self.close(cfg, last, None, "unknown_end", "possible_recharge")?;
                } else {
                    c.offline_s += at.timestamp() - last.timestamp();
                }
            }
            self.offline_since = None;
            self.dirty = true;
        }
        // 超时归档或账本对账后已无周期，不能沿用收尾前的连线状态。
        if self.current.is_none()
            && self.charge.is_none()
            && self.pending_edge.is_none()
            && self.pending_end.is_none()
        {
            self.last_wired = None;
            self.last_unwired_level = None;
            self.pending_charge_min = None;
        }

        // 长失联不计在线，即便 tick 很大、两拍上限超过失联阈值。
        let prev_seen = self.last_online.filter(|_| gap.is_none());
        self.last_online = Some(at);

        // 只认无线模式下的读数：插线瞬间设备切到有线，端电压把读数抬高
        // （实测 10% → 40%），拿它当放电终点或充电起点会多出一截假电量
        if !wired && self.last_unwired_level != Some(level) {
            // 下次启动要用它判断是否中途充电，不能等定时快照。
            self.dirty = true;
            self.last_unwired_level = Some(level);
        }

        let cap = (cfg.tick_s as i64 * 2).max(120);
        let grace_s = cfg.cycle_debounce_min as i64 * 60;
        let was_wired = self.last_wired;

        // ① 先做纯判断，不碰磁盘：这一拍算不算"手抖"、算不算一次真实拔线。
        //    判断完才能决定要不要立刻把拔线边沿记下来——顺序反了，一旦后续
        //    归档失败，首次拔线的时间和电量就没地方存了。
        let pending_expired = self
            .pending_end
            .as_ref()
            .map(|p| (at - p.at).num_seconds() >= grace_s)
            .unwrap_or(true);
        let mut jitter = false;
        if !pending_expired && !wired {
            // 撤销插线时把临时充电已经结算的时间归还放电。本拍间隔由 ③ 单独结算。
            self.pending_end = None;
            jitter = true;
            if let (Some(c), Some(ch)) = (&mut self.current, self.charge.take()) {
                c.online_s += ch.online_s;
                c.offline_s += ch.offline_s;
            }
        }

        // ② 真实拔线：**先记账**（时间 + 电量），再做 I/O。归档失败时这一条
        //    原样留着，下一拍用它自己的数据重试，不会被后来的样本顶掉。
        if was_wired == Some(true) && !wired && !jitter && self.pending_edge.is_none() {
            self.pending_edge = Some(PendingEdge { at, level });
        }

        // ③ 在线时长按边沿切开：边沿之前算旧周期，之后算新周期。不切的话，
        //    补写那几拍会把拔线之后的时间也记到充电周期上。
        // 边沿时间夹在 [上一拍, 本拍] 之间：连续几拍补写失败时，边沿会落到
        // 上一拍之前，此时整段间隔都属于新周期，边沿之前的部分归零。
        let split = match (self.pending_edge, prev_seen) {
            (Some(e), Some(p)) => Some(e.at.max(p).min(at)),
            (Some(e), None) => Some(e.at.min(at)),
            (None, _) => None,
        };
        // 边沿之前那段归旧周期（没有边沿时就是整段）
        let offline_since = self.offline_since.take();
        if let Some(p) = prev_seen {
            self.credit_interval(p, split.unwrap_or(at), cap, offline_since);
        }

        // ④ 按发生顺序补完遗留边沿：先收尾那段放电，再收尾充电、开出新放电。
        //    任何一步失败都原样留着，本拍不再推进状态。
        let settled = self.settle_pending(cfg, at, grace_s);

        // 边沿之后的这段：新周期已经开出来就直接记，还没开出来就先攒着
        if let (Some(_), Some(from)) = (prev_seen, split) {
            match &settled {
                Ok(()) => self.credit_interval(from, at, cap, offline_since),
                Err(_) if (at - from).num_seconds() <= cap => {
                    self.pending_credit_s += at.timestamp() - from.timestamp();
                }
                Err(_) => {}
            }
        }
        if let Err(e) = settled {
            // 边沿和待归属秒数要跟着快照走：此刻进程退出，重启后仍按原值和原时刻重放
            let _ = self.persist(cfg);
            return Err(e);
        }

        // 结算之后再读一次：补写可能已经把状态推进到"已拔线"
        let prev = self.last_wired;

        // ⑤ 插线：挂起放电收尾，同时开始充电周期。
        // 两个边界都取插线前最后一次无线读数，保证放电终点与充电起点一致
        if matches!(prev, None | Some(false)) && wired {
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
            // 新挂的收尾与新开的充电要立刻落盘。走正常插线路径时 ⑦ 会因为
            // last_wired 变化而落盘；但"补写完旧边沿后紧接一次插线"时
            // last_wired 已经是 false，⑦ 判不出变化，这里显式标一下
            self.dirty = true;
        }

        // ⑥ 服务晚于拔线启动：没有进行中的周期只能记一个估计起点。
        if prev.is_none() && !wired && self.current.is_none() {
            self.open(cfg, at, level, "estimated", 0)?;
        }

        // ⑦ 跳变推进 + 落盘。`dirty` 记住"内存已经变了但还没写出去"：
        // 写失败时下一拍补写，状态文件不会一直落后于内存。
        if self.last_wired != Some(wired) {
            self.last_wired = Some(wired);
            self.dirty = true;
        }
        if self.dirty {
            self.persist(cfg)?;
            self.dirty = false;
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

    /// 成功和失败采样共用同一失联阈值。
    fn long_gap(&self, cfg: &Config, at: DateTime<Local>) -> Option<DateTime<Local>> {
        self.last_online.filter(|last| {
            (at - *last).num_seconds() > cfg.cycle_dead_hours as i64 * 3600
        })
    }

    pub fn on_offline(&mut self, cfg: &Config, at: DateTime<Local>) -> Result<()> {
        if self.offline_since.is_none() {
            self.offline_since = Some(at);
        }

        // 已经观测到的边沿优先补写：它带着确切的时间与电量，比"失联、电量未知"
        // 精确得多。不先补的话，一次写盘失败加设备不再应答，就会把
        // "某点拔线于 93%" 记成 "no_reply、结束电量空"。
        let grace_s = cfg.cycle_debounce_min as i64 * 60;
        self.settle_pending(cfg, at, grace_s)?;

        // 防抖窗口还没过：保持挂起，等能确认再收尾
        if self.pending_end.is_some() {
            return Ok(());
        }

        let Some(last) = self.long_gap(cfg, at) else {
            return Ok(());
        };
        if self.charge.is_some() {
            self.close_charge(cfg, last, None, "unknown_end", "no_reply")?;
            self.pending_charge_min = None;
            self.dirty = true;
        } else if let Some(c) = self.current.as_mut() {
            // 放电周期允许跨周末。只标记一次，等恢复时再判断是否中途充过电。
            if c.quality != "incomplete" {
                c.quality = "incomplete".into();
                self.dirty = true;
            }
        }
        if self.dirty {
            self.persist(cfg)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn start_charge(&mut self, at: DateTime<Local>, level: u8) {
        // 新的一段充电开始，上一段遗留的分钟数不再适用
        self.pending_charge_min = None;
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

    /// 两拍上限内视为连续在线；超过上限只从首次失败起算离线。
    /// 按两端的整秒相减，让相邻间隔共用同一边界，避免每拍都截掉小数。
    fn credit_interval(
        &mut self,
        from: DateTime<Local>,
        to: DateTime<Local>,
        cap: i64,
        offline_since: Option<DateTime<Local>>,
    ) {
        let Some(c) = self.active_mut() else {
            return;
        };
        if (to - from).num_seconds() <= cap {
            c.online_s += (to.timestamp() - from.timestamp()).max(0);
        } else if let Some(t) = offline_since {
            c.offline_s += (to.timestamp() - t.max(from).timestamp()).max(0);
        }
    }

    /// 结算遗留边沿，严格按发生顺序：
    /// 1. 插线时挂起的那段放电收尾（`pending_end`）；
    /// 2. 拔线边沿（`pending_edge`）——收尾充电周期 + 开出放电周期。
    ///
    /// 第 1 步没完成时绝不做第 2 步，否则新开出来的放电周期会被当成"旧的"
    /// 再收尾一次。任何一步写失败都原样留着，由调用方下一拍重试。
    fn settle_pending(&mut self, cfg: &Config, at: DateTime<Local>, grace_s: i64) -> Result<()> {
        let mut consumed = false;
        if let Some(p) = self.pending_end.clone() {
            if (at - p.at).num_seconds() >= grace_s {
                self.close(cfg, p.at, Some(p.level), "", "plugged_in")?;
                self.pending_end = None;
                consumed = true;
            }
        }
        if let Some(e) = self.pending_edge {
            if self.pending_end.is_none() {
                self.finish_unplug(cfg, e.at, e.level)?;
                self.pending_edge = None;
                consumed = true;
            }
        }
        if consumed {
            // close/open 内部落盘时这些待办字段还在内存里；立刻补写一份干净快照。
            // 失败不算归档失败，留给下一拍 dirty 重试，避免把已经完成的事务再推进一次。
            self.dirty = true;
            if self.persist(cfg).is_ok() {
                self.dirty = false;
            }
        }
        Ok(())
    }

    /// 拔线边沿的收尾：充电周期按拔线时刻与电量归档，然后开出放电周期。
    ///
    /// 两个动作都幂等：充电周期收尾成功后 `charge` 已清空，重试只会补开放电周期，
    /// 不会写出第二条充电记录。
    fn finish_unplug(&mut self, cfg: &Config, at: DateTime<Local>, level: u8) -> Result<()> {
        let charge_min = self.close_charge(cfg, at, Some(level), "", "unplugged")?;
        self.last_wired = Some(false);
        self.open(cfg, at, level, quality_for(cfg, level), charge_min)?;
        // 归档失败期间攒下的在线时间都属于这段新放电（设备一直在应答）
        if let Some(c) = &mut self.current {
            c.online_s += self.pending_credit_s;
        }
        self.pending_credit_s = 0;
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
        self.persist(cfg)?;
        // 分钟数已经写进放电周期，别再留给下一段
        self.pending_charge_min = None;
        Ok(())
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
        if (end - c.start_at).num_seconds() < cfg.cycle_debounce_min as i64 * 60 {
            self.persist(cfg)?;
            return Ok(());
        }

        let quality = if forced_quality.is_empty() {
            c.quality.clone()
        } else {
            forced_quality.to_string()
        };
        let line = row_line(&c, end, end_level, &quality, note);
        if let Err(e) = util::append_record(&cfg.cycles_path(), &line, Self::valid_row) {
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
            // 已经收尾过（上一次走到 persist 才失败）：把当时算出的分钟数还回去，
            // 否则紧随其后的放电周期会把 charge_min 记成 0
            return Ok(self.pending_charge_min.unwrap_or(0));
        };
        let end = at.max(c.start_at);
        let duration = (end - c.start_at).num_seconds();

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
        if let Err(e) = util::append_record(&cfg.cycles_path(), &line, Self::valid_row) {
            self.charge = Some(c);
            return Err(e);
        }
        // 行已经进账：先把分钟数记下来。接下来如果 persist 失败，重试时
        // `charge` 已是 None，靠这个值才能把时长传给放电周期。
        let minutes = (duration / 60).max(0);
        self.pending_charge_min = end_level.map(|_| minutes);
        // 终态要立刻落盘：失联收尾这条路径以前不写状态，重启后旧快照会把
        // 已经入账的充电周期再恢复一次
        self.persist(cfg)?;
        Ok(minutes)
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
            .filter(|r| Self::valid_row(r) && r[0] != "cycle_id")
            .filter_map(|r| {
                let duration = r[7].parse::<i64>().ok()?;
                let end_unix = r[5].parse::<i64>().ok()?;
                let online = r[12].parse::<i64>().ok()?;
                Some((
                    end_unix,
                    json!({
                        "cycle_id": r[0].parse::<u64>().ok()?,
                        "kind": r[13],
                        "start_at": r[1],
                        "start_unix": r[2].parse::<i64>().ok(),
                        "end_unix": end_unix,
                        "end_at": r[4],
                        "start_level": r[3].parse::<u8>().ok(),
                        "end_level": r[6].parse::<u8>().ok(),
                        "duration_s": duration,
                        "duration_text": util::dur_text(duration),
                        "offline_s": r[8].parse::<i64>().unwrap_or(0),
                        "online_s": online,
                        "online_recorded": true,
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
            .filter(|r| Self::valid_row(r) && r[0] != "cycle_id")
            .filter(|r| r[13] == "discharge")
            // 满电时长统计包含估算的满电起点，续航折算仍只使用实测样本。
            .filter(|r| r[10] == "charged" || r[10] == "charged_estimated")
            .filter_map(|r| {
                let end_unix = r[5].parse::<i64>().ok()?;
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

/// 周期 CSV 固定 14 列，末两列为 online_s、kind。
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
    let (elapsed, online, offline) = c.times_at(end);
    format!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
        c.id,
        util::rfc3339(c.start_at),
        util::unix(c.start_at),
        start_level,
        util::rfc3339(end),
        util::unix(end),
        end_level,
        elapsed,
        offline,
        c.charge_min,
        quality,
        note,
        online,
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

    /// 按类型取行。
    fn rows(c: &Config, kind: &str) -> Vec<Vec<String>> {
        util::read_rows(&c.cycles_path())
            .into_iter()
            .filter(|r| !r.is_empty() && r[0] != "cycle_id")
            .filter(|r| r[13] == kind)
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
    fn old_charge_state_requires_offline_migration() {
        let c = cfg("old-charge");
        for state in [
            json!({"charge_started_unix": 100, "last_wired": true}),
            json!({"charge_started_unix": 100, "id": 1, "start_unix": 50}),
            json!({"charge_start_unix": 100, "last_wired": true}),
        ] {
            util::write_json_atomic(&c.cycle_state_path(), &state).unwrap();
            let before = std::fs::read(c.cycle_state_path()).unwrap();
            assert!(CycleStore::try_load(&c).is_err());
            assert_eq!(std::fs::read(c.cycle_state_path()).unwrap(), before);
        }
    }

    #[test]
    fn migrated_charge_can_close_without_start_level() {
        let c = cfg("migrated-charge");
        util::write_json_atomic(&c.cycle_state_path(), &json!({
            "last_seen_unix": util::unix(t(9, 0)), "last_wired": true,
            "charge_id": 1, "charge_start_unix": util::unix(t(9, 0)),
            "charge_start_level": null, "charge_quality": "estimated",
            "charge_online_s": 0, "charge_offline_s": 0,
        })).unwrap();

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
    fn unreadable_ledger_stops_recovery() {
        let c = cfg("unreadable");
        std::fs::write(c.cycles_path(), [0xff]).unwrap();
        assert!(CycleStore::try_load(&c).is_err());
    }

    #[test]
    fn long_gap_keeps_discharge_across_sleep_and_restart() {
        for mode in ["offline", "restart", "suspend"] {
            let c = cfg(mode);
            let mut s = CycleStore::load(&c);
            s.on_sample(&c, t(9, 0), 100, true).unwrap();
            s.on_sample(&c, t(10, 0), 100, false).unwrap();
            s.on_sample(&c, t(11, 0), 85, false).unwrap();
            let id = s.current.as_ref().unwrap().id;
            let back = t(11, 0) + ChronoDuration::hours(25);
            if mode == "offline" {
                s.on_offline(&c, back).unwrap();
                s.on_offline(&c, back).unwrap();
            }
            if mode != "suspend" {
                s = CycleStore::load(&c);
            }
            s.on_sample(&c, back, 94, false).unwrap();
            let cur = s.current.as_ref().unwrap();
            assert_eq!(cur.id, id);
            assert_eq!(cur.quality, "incomplete");
            assert_eq!(cur.offline_s, 25 * 3600);
            assert_eq!(cur.online_s, 0);
            assert!(rows(&c, "discharge").is_empty());
            s.on_sample(&c, back + ChronoDuration::minutes(1), 97, true).unwrap();
            s.on_sample(&c, back + ChronoDuration::minutes(7), 98, true).unwrap();
            assert_eq!(rows(&c, "discharge")[0][10], "incomplete");
            assert!(CycleStore::stats(&c).is_null());
        }
    }

    #[test]
    fn long_gap_never_counts_as_online_with_slow_polling() {
        let mut c = cfg("slow-gap");
        c.tick_s = 3600;
        c.cycle_dead_hours = 1;
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 60, false).unwrap();
        s.on_sample(&c, t(10, 5), 60, false).unwrap();
        let cur = s.current.unwrap();
        assert_eq!(cur.online_s, 0);
        assert_eq!(cur.offline_s, 3900);
    }

    #[test]
    fn closed_state_starts_estimated_discharge() {
        let c = cfg("legacy-closed");
        util::write_json_atomic(&c.cycle_state_path(), &json!({
            "last_wired": false, "last_unwired_level": 85,
            "last_seen_unix": util::unix(t(9, 0)),
        })).unwrap();
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(10, 0), 80, false).unwrap();
        assert_eq!(s.current.unwrap().quality, "estimated");
    }

    #[test]
    fn long_gap_restarts_wired_tracking() {
        let c = cfg("return-wired");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 30, true).unwrap();
        s.on_sample(&c, t(9, 30), 55, true).unwrap();
        let back = t(9, 30) + ChronoDuration::hours(25);
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, back, 100, true).unwrap();
        assert_eq!(rows(&c, "charge")[0][10], "unknown_end");
        assert_eq!(s.charge.unwrap().start_at, back);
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

        // 30s 时电量变化立即落盘，之后 5 分钟再落盘：内存 390s，盘上 330s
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
            330,
            "重启后至少要保住最后一次落盘的在线时长，不能归零"
        );
    }

    #[test]
    fn short_failure_is_counted_only_once() {
        let c = cfg("short-failure");
        let mut s = CycleStore::load(&c);
        let at = |seconds| t(9, 0) + ChronoDuration::seconds(seconds);
        s.on_sample(&c, at(0), 60, false).unwrap();
        s.on_offline(&c, at(60)).unwrap();
        s.on_sample(&c, at(90), 60, false).unwrap();
        let cur = s.current.as_ref().unwrap();
        assert_eq!((cur.online_s, cur.offline_s), (90, 0));

        // 超出连续在线上限后，从首次失败算离线，恢复时插线也只记给放电。
        s.on_offline(&c, at(150)).unwrap();
        s.on_offline(&c, at(180)).unwrap();
        s.on_sample(&c, at(300), 60, true).unwrap();
        s.on_sample(&c, at(600), 60, true).unwrap();
        let discharge = rows(&c, "discharge");
        assert_eq!(discharge[0][12], "90");
        assert_eq!(discharge[0][8], "150");
        assert_eq!(s.charge.as_ref().unwrap().offline_s, 0);
    }

    #[test]
    fn cancelled_plugs_return_time_once_even_across_restart() {
        let mut c = cfg("jitter-credit");
        let mut s = CycleStore::load(&c);
        for minute in 0..=17 {
            let wired = (6..10).contains(&minute) || (11..17).contains(&minute);
            s.on_sample(&c, t(9, minute), 60, wired).unwrap();
            if minute == 10 || minute == 17 {
                let cur = s.current.as_ref().unwrap();
                assert_eq!((cur.online_s, cur.offline_s), (minute as i64 * 60, 0));
                assert!(s.charge.is_none());
            }
            // 第二次插线让防抖跨过 5 分钟定时快照，从该快照恢复。
            if minute == 10 {
                c.cycle_debounce_min = 7;
            }
            if minute == 16 {
                s = CycleStore::load(&c);
            }
        }
        assert!(util::read_rows(&c.cycles_path()).is_empty());
    }

    #[test]
    fn cancelled_plug_returns_only_observed_time() {
        let c = cfg("jitter-offline");
        let mut s = CycleStore::load(&c);
        let at = |seconds| t(9, 0) + ChronoDuration::seconds(seconds);
        s.on_sample(&c, at(0), 60, false).unwrap();
        s.on_sample(&c, at(60), 60, true).unwrap();
        s.on_offline(&c, at(90)).unwrap();
        s.on_sample(&c, at(210), 60, true).unwrap();
        s.on_sample(&c, at(240), 60, false).unwrap();
        let cur = s.current.as_ref().unwrap();
        assert_eq!((cur.online_s, cur.offline_s), (90, 120));
    }

    #[test]
    fn fractional_ticks_use_the_same_seconds_as_cycle_endpoints() {
        let c = cfg("fractional-credit");
        let mut s = CycleStore::load(&c);
        let start = t(9, 0) + ChronoDuration::milliseconds(750);
        for step in 0..=16 {
            let at = start + ChronoDuration::milliseconds(step * 600499 / 16);
            s.on_sample(&c, at, 60, step == 16).unwrap();
        }
        s.on_sample(&c, t(9, 16), 60, true).unwrap();
        let discharge = rows(&c, "discharge");
        let row = &discharge[0];
        assert_eq!(row[12], "601");
        assert_eq!(row[12], row[7]);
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
    fn long_gap_with_recharge_leaves_end_level_blank() {
        let c = cfg("blank-end");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(10, 0), 70, false).unwrap();
        s.on_sample(&c, t(11, 0), 65, false).unwrap();
        let back = t(11, 0) + ChronoDuration::hours(25);
        s.on_offline(&c, back).unwrap();
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, back, 75, false).unwrap();
        let cur = s.current.as_ref().unwrap();
        assert_eq!(cur.start_at, back);
        assert_eq!(cur.quality, "estimated");
        assert_eq!(cur.offline_s, 0);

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
        assert_eq!(h[1]["online_recorded"], true);
        assert_eq!(h[1]["start_unix"], 0);
        assert_eq!(h[1]["end_unix"], 36000);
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
    fn short_or_extra_rows_are_excluded_from_every_cycle_query() {
        let c = cfg("strict-columns");
        for suffix in ["plugged_in", "plugged_in,3600", "plugged_in,,discharge",
                       "plugged_in,3600,", "plugged_in,3600,discharge,extra"] {
            let line = format!("1,x,100,100,y,3700,20,3600,0,30,charged,{suffix}");
            std::fs::write(c.cycles_path(), &line).unwrap();
            assert!(CycleStore::try_load(&c).is_err());
            assert!(CycleStore::history(&c, 1).is_empty());
            assert!(CycleStore::stats(&c).is_null());
            let rows = util::read_rows(&c.cycles_path());
            assert_eq!(crate::insights::summarize(&rows, None)["samples"], 0);
            assert!(crate::history::cycle(&c, 1, 100).is_none());
            assert_eq!(std::fs::read_to_string(c.cycles_path()).unwrap(), line);
        }
    }

    /// 上一段放电收尾失败时，本拍的拔线边沿不能跟着一起丢：磁盘恢复后要用
    /// 第一次看到拔线的时间与电量把充电周期补完，而不是用再下一拍的值。
    #[test]
    fn pending_discharge_failure_keeps_unplug_edge() {
        let c = cfg("pending-then-edge");
        let mut s = CycleStore::load(&c);

        s.on_sample(&c, t(8, 0), 100, false).unwrap(); // 晚启动，记一个估计起点
        s.on_sample(&c, t(9, 0), 95, true).unwrap(); // 插线：挂起放电收尾 + 开始充电

        // 断盘：这一拍要做的两件事（收尾放电、收尾充电）都写不进去
        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(9, 10), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 磁盘恢复，下一拍电量已经掉到 89：补写必须用 9:10 / 93%
        s.on_sample(&c, t(9, 15), 89, false).unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][4], util::rfc3339(t(9, 10)), "终点是首次拔线时刻");
        assert_eq!(charge[0][6], "93", "终点电量是首次拔线的读数，不是 89");
        assert_eq!(charge[0][7], "600", "9:00→9:10");

        let cur = s.current_json(t(9, 16), Some(89));
        assert_eq!(cur["start_at"], util::rfc3339(t(9, 10)));
        assert_eq!(
            cur["start_level"], 93,
            "新放电周期也用首次拔线的电量"
        );
    }

    /// 补写那几拍的时间不能记到充电头上：拔线之后的时间属于新的放电周期。
    #[test]
    fn retry_does_not_credit_post_edge_time_to_charge() {
        let mut c = cfg("edge-credit");
        // 在线时长只累计两拍以内的间隔，把节拍调大一点，5 分钟的间隔才计入
        c.tick_s = 300;
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(9, 5), 100, true).unwrap();

        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(9, 10), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 5 分钟后才补写：这 5 分钟必须算在放电周期上，不能算进充电
        s.on_sample(&c, t(9, 15), 93, false).unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge[0][12], "600", "充电在线时长 9:00→9:10，不含拔线之后");
        let cur = s.current_json(t(9, 16), Some(93));
        assert_eq!(cur["online_text"], "5m", "拔线后这 5 分钟算放电");
    }

    /// 连续两拍都写不进去：恢复后既不能把拔线后的时间记到充电上，
    /// 也不能把中间那段整段丢掉。
    #[test]
    fn repeated_failures_keep_credit_boundary() {
        let mut c = cfg("edge-credit-twice");
        c.tick_s = 300;
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(9, 5), 100, true).unwrap();

        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(9, 10), 93, false).is_err());
        assert!(s.on_sample(&c, t(9, 15), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        s.on_sample(&c, t(9, 20), 93, false).unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(
            charge[0][12], "600",
            "充电只计到 9:10，拔线之后的时间归放电"
        );
        let cur = s.current_json(t(9, 21), Some(93));
        assert_eq!(
            cur["online_text"], "10m",
            "9:10→9:20 这 10 分钟要完整算给放电周期"
        );
    }

    /// 拔线边沿还没补写，设备就不应答了：离线超时收尾前必须先按观测到的
    /// 时间和电量把它补上，不能直接记成"失联、电量未知"。
    #[test]
    fn offline_timeout_settles_observed_unplug_first() {
        let c = cfg("offline-edge");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();

        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(10, 0), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 盘恢复了，但设备从此不再应答
        s.on_offline(&c, t(10, 5)).unwrap();
        s.on_offline(&c, t(10, 0) + ChronoDuration::hours(25))
            .unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][4], util::rfc3339(t(10, 0)), "按观测到的拔线时刻收尾");
        assert_eq!(charge[0][6], "93", "结束电量是 93，不是空");
        assert_eq!(charge[0][10], "partial", "不是 unknown_end");
    }

    /// 归档连续失败但设备每拍都在应答：恢复后这段在线时长不能丢。
    #[test]
    fn repeated_archive_failures_keep_online_seconds() {
        let mut c = cfg("credit-accrue");
        // 充电要够防抖窗口才会真的写行；节拍跟着调大，单拍间隔才不会超上限
        c.tick_s = 300;
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(9, 5), 100, true).unwrap();

        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(9, 10), 93, false).is_err());
        assert!(s.on_sample(&c, t(9, 15), 93, false).is_err());
        assert!(s.on_sample(&c, t(9, 20), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 3 拍写盘都失败，但设备每拍都在应答
        s.on_sample(&c, t(9, 25), 93, false).unwrap();

        let cur = s.current_json(t(9, 26), Some(93));
        assert_eq!(
            cur["online_text"], "15m",
            "9:10→9:25 整整 15 分钟都要算给放电周期"
        );
    }

    /// 失联收尾的充电时长不能留给后面某次拔线。
    #[test]
    fn unknown_end_charge_minutes_not_reused() {
        let c = cfg("stale-charge-min");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(9, 30), 80, true).unwrap(); // 充了 30 分钟

        s.on_offline(&c, t(9, 30) + ChronoDuration::hours(25))
            .unwrap();
        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][10], "unknown_end", "失联收尾");

        // 之后拔线：新开的放电周期不该带上一段充电的时长
        s.on_sample(&c, t(9, 30) + ChronoDuration::hours(26), 80, false)
            .unwrap();
        assert_eq!(
            s.current.as_ref().expect("应已开出放电周期").charge_min,
            0,
            "失联收尾的充电没有对应的放电周期"
        );
    }

    /// 充电行已经入账、快照写失败时，充电分钟数要能被下一次重试接住。
    #[test]
    fn charge_minutes_survive_snapshot_failure() {
        let c = cfg("charge-min");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();

        // 让 persist 失败、append 成功：把状态文件的位置占成一个目录
        let state = c.cycle_state_path();
        std::fs::remove_file(&state).ok();
        std::fs::create_dir_all(&state).unwrap();
        assert!(s.on_sample(&c, t(10, 0), 93, false).is_err());
        assert_eq!(rows(&c, "charge").len(), 1, "充电行已经写进账本");
        std::fs::remove_dir_all(&state).unwrap();

        // 重试：充电周期已经不在内存里，但要记得它充了 60 分钟
        s.on_sample(&c, t(10, 5), 93, false).unwrap();
        let cur = s.current.as_ref().expect("放电周期应该已经开出");
        assert_eq!(cur.charge_min, 60, "放电周期要带上充电时长");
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

    #[test]
    fn recovery_requires_all_fourteen_columns() {
        let c = cfg("broken-tail");
        let state = br#"{"id":42,"start_unix":100,"start_level":80}"#;
        std::fs::write(c.cycle_state_path(), state).unwrap();
        for tail in ["42,2023-", "42,x,100,80,y,500,50,400,0,0,partial,plugged_in",
                     "42,x,100,80,y,500,50,400,0,0,partial,plugged_in,60",
                     "42,x,100,80,y,500,50,400,0,0,partial,plugged_in,60,disch"] {
            std::fs::write(c.cycles_path(), tail).unwrap();
            assert!(CycleStore::try_load(&c).is_err());
            assert_eq!(std::fs::read(c.cycle_state_path()).unwrap(), state);
            assert_eq!(std::fs::read_to_string(c.cycles_path()).unwrap(), tail);
        }
        std::fs::write(c.cycles_path(), "42,x,100,80,y,500,50,400,0,0,partial,plugged_in,60,discharge").unwrap();
        for _ in 0..2 {
            assert!(CycleStore::try_load(&c).unwrap().current.is_none());
        }
        assert_eq!(CycleStore::history(&c, 10).len(), 1);
    }

    #[test]
    fn incomplete_cycle_fields_cannot_hide_active_snapshot() {
        let c = cfg("partial-note");
        let state = br#"{"id":42,"start_unix":100,"start_level":80,"online_s":300,"last_wired":false,"last_seen_unix":400}"#;
        std::fs::write(c.cycle_state_path(), state).unwrap();
        for suffix in ["partial,plug", "partial,no_rep", "backfill,hist", "full,unplugged,300",
                       "partial,plugged_in,300,discharge,extra"] {
            let line = format!("42,x,100,80,y,500,50,400,0,0,{suffix}");
            std::fs::write(c.cycles_path(), &line).unwrap();
            for _ in 0..2 {
                assert!(CycleStore::try_load(&c).is_err(), "{suffix}");
                assert_eq!(std::fs::read(c.cycle_state_path()).unwrap(), state);
                assert_eq!(std::fs::read_to_string(c.cycles_path()).unwrap(), line);
            }
        }
        std::fs::write(c.cycles_path(), "41,x,10,80,y,90,50,80,0,0,interrupted,plugged_in,60,discharge").unwrap();
        let mut s = CycleStore::try_load(&c).unwrap();
        assert_eq!(s.current.as_ref().unwrap().online_s, 300);
        s.close(&c, t(9, 0), Some(50), "", "plugged_in").unwrap();
        for _ in 0..2 {
            std::fs::write(c.cycle_state_path(), state).unwrap();
            assert!(CycleStore::try_load(&c).unwrap().current.is_none());
            assert_eq!(CycleStore::history(&c, 10).len(), 2);
        }
    }

    #[test]
    fn complete_cycles_and_backfills_are_valid_without_final_newline() {
        let c = cfg("legacy-notes");
        for suffix in ["charged_estimated,,300,discharge", "partial,ok,300,discharge",
                       "unknown_end,no_reply,300,discharge", "backfill,history,300,charge",
                       "incomplete,plugged_in,300,discharge", "custom,plug,300,discharge"] {
            let line = format!("42,x,100,80,y,500,50,400,0,0,{suffix}");
            std::fs::write(c.cycles_path(), &line).unwrap();
            assert_eq!(CycleStore::try_load(&c).unwrap().next_id, 43);
            assert_eq!(CycleStore::history(&c, 1).len(), 1);
            assert_eq!(std::fs::read_to_string(c.cycles_path()).unwrap(), line);
        }
    }

    #[test]
    fn charge_snapshot_needs_a_matching_charge_record() {
        let c = cfg("missing-kind");
        let state = br#"{"charge_id":42,"charge_start_unix":100,"last_wired":true}"#;
        std::fs::write(c.cycle_state_path(), state).unwrap();
        let prefix = "42,x,100,20,y,500,,400,0,0,unknown_end,no_reply,300";
        std::fs::write(c.cycles_path(), prefix).unwrap();
        assert!(CycleStore::try_load(&c).is_err());
        assert_eq!(std::fs::read(c.cycle_state_path()).unwrap(), state);
        std::fs::write(c.cycles_path(), format!("{prefix},charge")).unwrap();
        assert!(CycleStore::try_load(&c).unwrap().charge.is_none());
    }

    #[test]
    fn recovery_cycle_bad_state() {
        let c = cfg("bad-state");
        for bad in ["{bad", "{}", r#"{"id":42,"start_unix":"bad","last_wired":false}"#,
                    r#"{"id":42,"start_unix":100,"quality":"bad,value"}"#,
                    r#"{"id":42,"start_unix":100,"offline_s":-1}"#] {
            std::fs::write(c.cycle_state_path(), bad).unwrap();
            assert!(CycleStore::try_load(&c).is_err());
            assert_eq!(std::fs::read_to_string(c.cycle_state_path()).unwrap(), bad);
        }
        std::fs::remove_file(c.cycle_state_path()).unwrap();
        std::fs::create_dir(c.cycle_state_path()).unwrap();
        assert!(CycleStore::try_load(&c).is_err());
    }

    #[test]
    fn retry_does_not_duplicate_an_unterminated_record() {
        let c = cfg("retry-tail");
        let path = c.cycles_path();
        let prefix = "42,x,100,80,y,500,50,400,0,0,partial,plugged_in,60";
        let line = format!("{prefix},discharge");
        std::fs::write(&path, prefix).unwrap();
        assert!(util::append_record(&path, &line, CycleStore::valid_row).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), prefix);
        std::fs::write(&path, &line).unwrap();
        util::append_record(&path, &line, CycleStore::valid_row).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{line}\n"));
    }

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

    /// 充电中失联、恢复时已拔线：失联秒数必须记在边沿前的充电周期上，
    /// 不能算到刚开出来的放电周期头上。
    #[test]
    fn offline_seconds_credit_pre_edge_charge() {
        let c = cfg("offline-edge-credit");
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 30, true).unwrap();
        s.on_sample(&c, t(9, 10), 60, true).unwrap();
        s.on_offline(&c, t(9, 20)).unwrap(); // 9:20 起设备不应答
        s.on_sample(&c, t(9, 25), 60, false).unwrap(); // 恢复时观测到拔线

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1);
        assert_eq!(charge[0][8], "300", "失联 5 分钟应记在充电周期上");
        let cur = s.current_json(t(9, 26), Some(60));
        assert_eq!(cur["offline_s"], 0, "新放电周期不该背充电期间的失联");
    }

    /// 拔线归档失败后进程退出：待重放的边沿与待归属在线秒数要随快照恢复，
    /// 重启后按首次观测到的时间和电量收尾，不能漂到重启那一拍。
    #[test]
    fn failed_unplug_replays_edge_after_restart() {
        let mut c = cfg("restart-edge");
        c.tick_s = 300;
        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(9, 0), 100, true).unwrap();
        s.on_sample(&c, t(9, 5), 100, true).unwrap();

        let path = c.cycles_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.on_sample(&c, t(9, 10), 93, false).is_err());
        assert!(s.on_sample(&c, t(9, 15), 93, false).is_err());
        std::fs::remove_dir_all(&path).unwrap();

        // 模拟进程在归档恢复前退出：从状态文件重新装载
        let mut s2 = CycleStore::load(&c);
        s2.on_sample(&c, t(9, 20), 91, false).unwrap();

        let charge = rows(&c, "charge");
        assert_eq!(charge.len(), 1, "充电周期要补上且只写一条");
        assert_eq!(
            charge[0][4],
            util::rfc3339(t(9, 10)),
            "终点应是首次观测到的拔线时刻"
        );
        assert_eq!(charge[0][6], "93", "终点电量用首次拔线的读数");
        let cur = s2.current_json(t(9, 21), Some(91));
        assert_eq!(cur["start_at"], util::rfc3339(t(9, 10)));
        assert_eq!(cur["start_level"], 93);
        assert_eq!(
            cur["online_text"], "10m",
            "9:10→9:20 的在线时间跨两次失败与一次重启也要完整归给新放电"
        );
    }

    /// 充电行已经入账、快照也写下了待衔接分钟数，但进程在开出放电周期前退出：
    /// 重启后重放边沿，放电周期要带上原 charge_min 与待归属秒数，且充电行不重复。
    #[test]
    fn restart_after_charge_row_keeps_charge_min() {
        let c = cfg("restart-charge-min");
        util::append_line(
            &c.cycles_path(),
            "1,x,0,20,y,0,60,60,60,0,partial,unplugged,0,charge",
        )
        .unwrap();
        util::write_json_atomic(
            &c.cycle_state_path(),
            &json!({
                "last_seen_unix": util::unix(t(10, 0)),
                "last_wired": true,
                "last_unwired_level": 93,
                "pending_edge_at_unix": util::unix(t(10, 0)),
                "pending_edge_level": 93,
                "pending_charge_min": 60,
                "pending_credit_s": 300,
            }),
        )
        .unwrap();

        let mut s = CycleStore::load(&c);
        s.on_sample(&c, t(10, 5), 93, false).unwrap();

        assert_eq!(rows(&c, "charge").len(), 1, "充电行不能二次入账");
        let cur = s.current_json(t(10, 6), Some(93));
        assert_eq!(cur["start_at"], util::rfc3339(t(10, 0)));
        assert_eq!(cur["start_level"], 93);
        assert_eq!(s.current.as_ref().unwrap().charge_min, 60);
        assert_eq!(cur["online_text"], "5m", "待归属的 300 秒要补给新周期");
    }
}
