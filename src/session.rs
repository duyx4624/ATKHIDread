//! 会话（在线窗口）记录与每日聚合。
//!
//! 会话终点取「最后一次成功应答」的时刻，而不是「判定离线」的时刻：
//! 判离线需要连续 N 次失败，若用失败时刻收尾，每段会凭空多出 1–2 分钟。
//!
//! 三条数据安全约定（对应审查 P1-01/02、P2-06）：
//! - **只读查询不修账本**：`load_readonly` 只读状态文件，绝不归档、不删文件；
//!   只有拿到单实例锁的服务进程才允许修复。
//! - **先写成功再丢记录**：收尾一律「append 成功 → 才丢内存与状态文件」；
//!   写失败的行挂进 `pending`，下一拍重试，不会凭空少一段。
//! - **启动按 id 对账**：状态文件里那条如果已经在 CSV 里，就不再重复入账——
//!   这挡住了「写完 CSV、没来得及更新状态就退出」造成的重复归档。
//! - **恢复的会话是「待确认」**：重启后先不认作持续在线，等第一次应答再决定
//!   续接还是按最后观测收尾，避免设备长期不应答时在线时长无限增长。

use std::collections::VecDeque;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, Timelike};
use serde_json::{json, Value};

use crate::config::Config;
use crate::util;

#[derive(Debug, Clone)]
pub struct Session {
    pub id: u64,
    pub wake_at: DateTime<Local>,
    pub sleep_at: Option<DateTime<Local>>,
    pub end_reason: String,
}

impl Session {
    pub fn duration_s(&self, now: DateTime<Local>) -> i64 {
        (self.sleep_at.unwrap_or(now) - self.wake_at).num_seconds().max(0)
    }

    fn clipped(&self, from: i64, to: i64, now: DateTime<Local>) -> (i64, i64) {
        let a = self.wake_at.timestamp().max(from);
        let b = self.sleep_at.unwrap_or(now).min(now).timestamp().min(to);
        (a, b.max(a))
    }

    pub fn to_json(&self, now: DateTime<Local>, online_s: i64) -> Value {
        let d = self.duration_s(now);
        json!({
            "wake_at": util::rfc3339(self.wake_at),
            "sleep_at": self.sleep_at.map(util::rfc3339),
            "duration_s": d,
            "duration_text": util::dur_text(d),
            "online_s": online_s,
            "online_text": util::dur_text(online_s),
            "end_reason": self.end_reason,
        })
    }
}

// ---------------------------------------------------------------------------
// 业务日：本地 04:00 到次日 03:59
// ---------------------------------------------------------------------------

/// 某个业务日的起点（本地 04:00 的时间戳）。
///
/// 夏令时切换日相邻两个 04:00 不一定差 86400 秒，所以边界必须逐日按本地时间
/// 换算，不能用 `d0 + i * 86400` 推算（审查 P2-09）。
pub fn business_day_start(date: NaiveDate) -> Option<i64> {
    date.and_hms_opt(4, 0, 0)
        .and_then(|d| d.and_local_timezone(Local).earliest())
        .map(|d| d.timestamp())
}

/// `days + 1` 个连续业务日边界（含首尾）。
pub fn business_bounds(first: NaiveDate, days: i64) -> Vec<i64> {
    let base = business_day_start(first).unwrap_or(0);
    (0..=days.max(0))
        .map(|i| {
            business_day_start(first + ChronoDuration::days(i))
                // 极端情况（时区恰在 04:00 跳变）退回固定步进，至少保证单调
                .unwrap_or(base + i * 86_400)
        })
        .collect()
}

/// 当前时刻所属的业务日：凌晨 0–4 点算前一天。
pub fn business_today(now: DateTime<Local>) -> NaiveDate {
    if now.hour() < 4 {
        now.date_naive() - ChronoDuration::days(1)
    } else {
        now.date_naive()
    }
}

/// 把一段在线区间映射到"业务日内第几小时"的桶里。
///
/// 步进必须按**真实偏移**算，不能用夹到 0..23 的桶号：夏令时回拨那天有 25 小时，
/// 最后一个小时的偏移是 24，夹成 23 之后 `next` 停在原地，循环永远不前进
/// （审查 P2-09 第二轮）。这里保证每次至少前进一小时。
fn mark_hours(hit_day: &mut [bool; 24], day_start: i64, a: i64, b: i64) {
    let mut t = a;
    loop {
        let off = (t - day_start).max(0);
        let h = ((off / 3_600).clamp(0, 23)) as usize;
        hit_day[h] = true;
        let next = day_start + (off / 3_600 + 1) * 3_600;
        if next >= b || next <= t {
            break;
        }
        t = next;
    }
}

#[derive(Clone)]
pub struct SessionStore {
    open: Option<Session>,
    /// 从状态文件恢复、本次进程还没拿到应答的会话：(会话, 最后观测时刻)。
    ///
    /// 不直接当 `open` 用：服务停过一段时间后设备可能一直不回来，
    /// 若当成持续在线，`daily`/`/session` 会把这段空档一直算进在线时长。
    resume: Option<(Session, DateTime<Local>)>,
    /// 已决定收尾、但还没写进 CSV 的行（按发生顺序排队）。
    ///
    /// 用队列而不是单个槽位：连续两次收尾都写失败时，后一条不能把前一条盖掉
    /// （审查 P1-02 第二轮）。队列只增不减地保留到写成功为止。
    pending: VecDeque<String>,
    next_id: u64,
}

impl SessionStore {
    #[cfg(test)]
    fn load(cfg: &Config) -> Self {
        Self::try_load(cfg).unwrap()
    }

    /// 服务进程用：允许修复状态文件（归档过期会话、清理残留快照）。
    pub fn try_load(cfg: &Config) -> Result<Self> {
        Self::load_with(cfg, true, Local::now())
    }

    /// 只读查询用（CLI 的 `sessions` / `cycles` / `daily`）：绝不写账本。
    ///
    /// 审查 P1-01：查询命令没有单实例锁，若也执行"过期就归档并删除快照"，
    /// 服务还在跑但设备暂时不应答时，一次查询就会把正在使用的会话截断，
    /// 稍后服务再收尾同一 id，账本里就多出一段重复。
    pub fn load_readonly(cfg: &Config) -> Result<Self> {
        Self::load_with(cfg, false, Local::now())
    }

    fn load_with(cfg: &Config, repair: bool, now: DateTime<Local>) -> Result<Self> {
        let (next_id, ids) = util::ledger_ids(&cfg.sessions_path(), "session_id", Self::valid_row)?;
        let mut store = Self {
            open: None,
            resume: None,
            pending: VecDeque::new(),
            next_id,
        };

        #[derive(serde::Deserialize)]
        struct State {
            id: u64,
            wake_unix: i64,
            last_seen_unix: Option<i64>,
        }
        let path = cfg.session_state_path();
        let Some(state) = util::read_json_file::<State>(&path)? else {
            return Ok(store);
        };
        let time = |ts| DateTime::from_timestamp(ts, 0)
            .map(|t| t.with_timezone(&Local))
            .with_context(|| format!("状态时间戳无效：{}", path.display()));
        let wake_at = time(state.wake_unix)?;
        let last_at = time(state.last_seen_unix.unwrap_or(state.wake_unix))?;
        let id = state.id;
        store.next_id = store.next_id.max(id.checked_add(1).context("会话 ID 已用尽")?);

        // 已入账（上次写完 CSV、状态文件没删干净）：不重复归档
        if ids.contains(&id) {
            if repair {
                let _ = std::fs::remove_file(cfg.session_state_path());
            }
            return Ok(store);
        }

        let stale = (now - last_at).num_seconds() > (cfg.tick_s as i64 * 3).max(180);
        let session = Session {
            id,
            wake_at,
            sleep_at: None,
            end_reason: if stale { "service_stop" } else { "ongoing" }.into(),
        };

        if !repair {
            // 复用待确认会话的查询路径，只在内存中算到末次观测。
            if stale {
                store.resume = Some((session, last_at.max(wake_at)));
            } else {
                store.open = Some(session);
            }
            return Ok(store);
        }

        if stale {
            // 服务/机器停过：按最后观测收尾。追加成功才删快照；
            // 失败就把这一行**排进待写队列**——只留文件是不够的，
            // 首拍的 flush 看到"没有进行中的会话"会顺手把快照删掉，
            // 那一行就再也没有第二次机会了。
            let line = Self::row(&session, last_at.max(wake_at), "service_stop");
            match util::append_record(&cfg.sessions_path(), &line, Self::valid_row) {
                Ok(()) => {
                    let _ = std::fs::remove_file(cfg.session_state_path());
                }
                Err(_) => store.pending.push_back(line),
            }
            return Ok(store);
        }

        // 未过期：待确认。第一次应答再决定续接（间隔够近）还是收尾（间隔太远）
        store.resume = Some((session, last_at));
        Ok(store)
    }

    fn valid_row(r: &[String]) -> bool {
        (r.len() >= 7 && r[0] == "session_id") || Self::parse_row(r).is_some()
    }

    fn parse_row(r: &[String]) -> Option<Session> {
        if r.len() < 7 || r[5].parse::<u64>().is_err()
            || !matches!(r[6].as_str(), "no_reply" | "service_stop" | "host_suspend")
        {
            return None;
        }
        let wake_at = DateTime::from_timestamp(r[2].parse().ok()?, 0)?.with_timezone(&Local);
        let end = DateTime::from_timestamp(r[4].parse().ok()?, 0)?.with_timezone(&Local);
        (end >= wake_at).then_some(Session {
            id: r[0].parse().ok()?,
            wake_at,
            sleep_at: Some(end),
            end_reason: r[6].clone(),
        })
    }

    fn row(s: &Session, end: DateTime<Local>, reason: &str) -> String {
        let end = end.max(s.wake_at);
        let duration = (end - s.wake_at).num_seconds().max(0);
        format!(
            "{},{},{},{},{},{},{}",
            s.id,
            util::rfc3339(s.wake_at),
            util::unix(s.wake_at),
            util::rfc3339(end),
            util::unix(end),
            duration,
            reason
        )
    }

    /// 已结束的会话（按文件顺序，即开始时间顺序）。
    fn closed(cfg: &Config) -> Vec<Session> {
        util::read_rows(&cfg.sessions_path())
            .into_iter()
            .filter_map(|r| Self::parse_row(&r))
            .collect()
    }

    /// 全部会话（含进行中的、以及重启后待确认的那条）。
    ///
    /// 待确认的会话按「最后观测」收尾：那之后的空档没有证据算在线。
    fn all(&self, cfg: &Config) -> Vec<Session> {
        let mut v = Self::closed(cfg);
        // 读取快照后，节拍线程可能已将同一会话归档。以已落盘的终点为准。
        let active = self.open.as_ref().or_else(|| self.resume.as_ref().map(|(s, _)| s));
        if active.is_some_and(|s| v.iter().any(|row| row.id == s.id)) {
            return v;
        }
        if let Some(s) = &self.open {
            v.push(s.clone());
        }
        if let Some((s, last)) = &self.resume {
            let mut s = s.clone();
            s.sleep_at = Some(*last);
            if s.end_reason == "ongoing" {
                s.end_reason = "no_reply".into();
            }
            v.push(s);
        }
        v
    }

    /// 排除首次启动当天和今天，保留中间未使用的整天，至少观察三个完整业务日。
    pub fn mean_daily_hours(&self, cfg: &Config, now: DateTime<Local>) -> Option<f64> {
        let all = self.all(cfg);
        let first = all.iter().map(|s| s.wake_at).min()?;
        let today = business_today(now);
        let days = (today - business_today(first)).num_days().saturating_sub(1).min(14);
        if days < 3 {
            return None;
        }
        let from = business_day_start(today - ChronoDuration::days(days))?;
        let to = business_day_start(today)?;
        let seconds: i64 = all.iter().map(|s| {
            let start = s.wake_at.timestamp().max(from);
            let end = s.sleep_at.unwrap_or(now).timestamp().min(to);
            (end - start).max(0)
        }).sum();
        (seconds > 0).then_some(seconds as f64 / 3600.0 / days as f64)
    }

    pub fn current(&self) -> Option<&Session> {
        self.open.as_ref()
    }

    /// 是否还"追着"一段会话（进行中或待确认）。
    ///
    /// 用于判断要不要记一条 online 事件：重启后续上旧会话不该再记一次上线。
    pub fn tracking(&self) -> bool {
        self.open.is_some() || self.resume.is_some()
    }

    /// 待确认会话的最后观测时刻，用来初始化链路的 `last_seen`。
    pub fn resume_last_seen(&self) -> Option<DateTime<Local>> {
        self.resume.as_ref().map(|(_, t)| *t)
    }

    /// 按顺序补写积压的行。每一拍都会调用（设备离线时也一样），写成功一条出队一条。
    ///
    /// 状态文件只在"没有进行中的会话、且队列已清空"时才删：它还可能是
    /// 正在计时的会话的唯一快照，提前删掉会让一次崩溃丢掉整段。
    pub fn flush(&mut self, cfg: &Config) -> Result<()> {
        while let Some(line) = self.pending.front() {
            util::append_record(&cfg.sessions_path(), line, Self::valid_row)?;
            self.pending.pop_front();
        }
        // 只有"没有进行中的会话、也没有积压的行"才说明快照已经没有用处
        if self.open.is_none() && self.resume.is_none() && self.pending.is_empty() {
            let _ = std::fs::remove_file(cfg.session_state_path());
        }
        Ok(())
    }

    /// 队列里还有多少条没写出去（诊断用）。
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn ensure_open(&mut self, cfg: &Config, at: DateTime<Local>) -> Result<()> {
        // 先补写积压的行。补不上就**不推进状态**：否则新会话的 persist 会改写
        // 状态文件，重启后积压的那条既不在 CSV 也不在状态里，等于凭空蒸发
        // （审查 P1-02 第二轮）。
        self.flush(cfg)?;

        if self.open.is_some() {
            return self.persist(cfg, at);
        }

        // 重启前那段会话：间隔够近就续上，太远就按最后观测收尾后重新开始
        if let Some((s, last_at)) = self.resume.take() {
            let max_gap = (cfg.tick_s as i64 * 3).max(180);
            if (at - last_at).num_seconds() <= max_gap {
                let id = s.id;
                self.next_id = self.next_id.max(id + 1);
                self.open = Some(s);
                return self.persist(cfg, at);
            }
            let line = Self::row(&s, last_at, "no_reply");
            if let Err(e) = util::append_record(&cfg.sessions_path(), &line, Self::valid_row) {
                // 写不进去就留着待确认，下一拍再试，别丢这一段
                self.resume = Some((s, last_at));
                return Err(e);
            }
            self.next_id = self.next_id.max(s.id + 1);
        }

        let s = Session {
            id: self.next_id,
            wake_at: at,
            sleep_at: None,
            end_reason: "ongoing".into(),
        };
        self.next_id += 1;
        self.open = Some(s);
        self.persist(cfg, at)
    }

    /// 落盘当前会话状态；`last_seen_unix` 用于下次启动判断这段空档是否该计入在线。
    fn persist(&self, cfg: &Config, at: DateTime<Local>) -> Result<()> {
        let Some(s) = &self.open else {
            return Ok(());
        };
        util::write_json_atomic(
            &cfg.session_state_path(),
            &json!({
                "id": s.id,
                "wake_at": util::rfc3339(s.wake_at),
                "wake_unix": util::unix(s.wake_at),
                "last_seen_unix": util::unix(at),
            }),
        )
    }

    /// 收尾当前会话。
    ///
    /// 行先入队再尝试落盘：写失败也**不会丢**，留在队列里让下一拍补写；
    /// 旧实现先 `take()` 再写，一次写失败就整段消失（审查 P1-02）。
    pub fn close(&mut self, cfg: &Config, at: DateTime<Local>, reason: &str) -> Result<()> {
        let Some(s) = &self.open else {
            return Ok(());
        };
        let line = Self::row(s, at, reason);
        self.open = None;
        self.pending.push_back(line);
        self.flush(cfg)
    }

    /// 收尾"待确认"的会话（重启后一直没应答）。
    pub fn close_resume(&mut self, cfg: &Config, reason: &str) -> Result<()> {
        let Some((s, last_at)) = self.resume.take() else {
            return Ok(());
        };
        self.pending.push_back(Self::row(&s, last_at, reason));
        self.flush(cfg)
    }

    /// 保留会话原始起止，另列当日在线秒数。刚唤醒的零秒会话也计入开始日。
    pub fn for_day(
        &self, cfg: &Config, day: NaiveDate, now: DateTime<Local>,
    ) -> Vec<(Session, i64)> {
        let bounds = business_bounds(day, 1);
        let mut out = self
            .all(cfg)
            .into_iter()
            .filter_map(|s| {
                let (a, b) = s.clipped(bounds[0], bounds[1], now);
                let started = s.wake_at <= now && (bounds[0]..bounds[1]).contains(&s.wake_at.timestamp());
                (b > a || started).then_some((s, b - a))
            })
            .collect::<Vec<_>>();
        out.sort_by_key(|(s, _)| s.wake_at);
        out
    }

    /// 依据正在查看的业务日自动裁剪。与前端一样把 23/25 小时日映射到 24 格。
    pub fn active_range(bounds: &[i64], spans: &[(i64, i64)]) -> (u8, u8) {
        let mut hit = [false; 24];
        for window in bounds.windows(2) {
            let (start, end) = (window[0], window[1]);
            let width = end - start;
            if width <= 0 { continue; }
            for &(a, b) in spans {
                let a = a.max(start);
                let b = b.min(end);
                if b <= a { continue; }
                let left = (a - start) * 86_400 / width;
                let right = ((b - start) * 86_400 + width - 1) / width;
                mark_hours(&mut hit, 0, left, right);
            }
        }
        let first = hit.iter().position(|x| *x);
        let last = hit.iter().rposition(|x| *x).unwrap_or(0);
        let Some(f) = first else { return (0, 24) };

        // 两端各留余量；若活跃只到 24:00 之前，就不必把次日凌晨也画进来
        let mut from = f.saturating_sub(1);
        // last 是小时索引：20 表示 00:00–01:00。之前写成 `<= 20` 会把
        // 凌晨 0 点后的活动压回 20（00:00），导致 00:13 的会话在图上被裁掉。
        let mut to = if last < 20 {
            (last + 2).min(20)
        } else {
            (last + 2).min(24)
        };
        while to - from < 8 {
            if to < 24 {
                to += 1;
            } else if from > 0 {
                from -= 1;
            } else {
                break;
            }
        }
        (from as u8, to as u8)
    }

    /// 取 `[from, to)` 内所有会话区间（未合并、已裁剪、已排序）。
    ///
    /// `/week` 既要合并区间画图、又要原始区间统计，只读一次 CSV。
    pub fn spans_between(
        &self,
        cfg: &Config,
        from: i64,
        to: i64,
        now: DateTime<Local>,
    ) -> Vec<(i64, i64)> {
        let mut out: Vec<(i64, i64)> = self.all(cfg)
            .into_iter()
            .filter_map(|s| {
                let (a, b) = s.clipped(from, to, now);
                (b > a).then_some((a, b))
            })
            .collect();
        out.sort();
        out
    }

    /// 合并相邻区间（仅用于画图，统计时长必须用未合并的）。
    ///
    /// 输入需已按起点排序——`spans_between` 保证这一点。
    pub fn merge(spans: &[(i64, i64)], gap: i64) -> Vec<(i64, i64)> {
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for &(a, b) in spans {
            if let Some(last) = merged.last_mut() {
                if a - last.1 <= gap {
                    last.1 = last.1.max(b);
                    continue;
                }
            }
            merged.push((a, b));
        }
        merged
    }

    /// 最近若干业务日的每小时在线分钟数。只在输出时取整，总时长保留秒。
    pub fn usage(&self, cfg: &Config, days: i64, now: DateTime<Local>) -> Vec<Value> {
        let days = days.clamp(1, 90);
        let first = business_today(now) - ChronoDuration::days(days - 1);
        let bounds = business_bounds(first, days);
        let spans = self.spans_between(cfg, bounds[0], now.timestamp(), now);

        let mut out = Vec::new();
        for (i, window) in bounds.windows(2).enumerate() {
            let day = first + ChronoDuration::days(i as i64);
            let mut hours = [0i64; 24];
            for &(s, e) in &spans {
                let mut a = s.max(window[0]);
                let b = e.min(window[1]);
                // 按本地钟点归桶。夏令时回拨的重复小时共享一格，跳过的小时留空。
                while a < b {
                    let t = DateTime::from_timestamp(a, 0).unwrap().with_timezone(&Local);
                    let h = ((t.hour() + 20) % 24) as usize;
                    let next = (a + 3600 - i64::from(t.num_seconds_from_midnight() % 3600)).min(b);
                    hours[h] += next - a;
                    a = next;
                }
            }

            let total_s = hours.iter().sum::<i64>();
            out.push(json!({
                "date": day.format("%Y-%m-%d").to_string(),
                "hours": hours.map(|s| s / 60),
                "total_s": total_s,
            }));
        }

        out
    }

    /// 最近 `days` 天的每日聚合（含今天）。
    ///
    /// 时长口径与 `/week` 一致：按业务日裁剪，跨午夜的会话不会整段压在前一天。
    /// `sessions` 计数仍按"开始日"归属，所以它与时长不是同一个分母。
    pub fn daily_until(&self, cfg: &Config, days: i64, now: DateTime<Local>) -> Vec<Value> {
        let days = days.clamp(1, 400);
        let start = business_today(now) - ChronoDuration::days(days - 1);
        self.daily_from(cfg, start, days, now)
    }

    /// 只返回已开始的业务日，避免将本月或本年未来的日期计为零使用。
    pub fn daily_from(
        &self, cfg: &Config, start: NaiveDate, days: i64, now: DateTime<Local>,
    ) -> Vec<Value> {
        let today = business_today(now);
        let days = days.clamp(1, 400).min((today - start).num_days() + 1);
        let mut out = Vec::new();

        // 只读一次 sessions.csv：之前是每天读一遍，90 天视图要读 90 次
        let all = self.all(cfg);
        let bounds = business_bounds(start, days);
        for (i, window) in bounds.windows(2).enumerate() {
            let day = start + ChronoDuration::days(i as i64);
            let date = day.format("%Y-%m-%d").to_string();
            let (d0, d1) = (window[0], window[1]);
            let win_end = d1.min(now.timestamp());

            let (mut online, mut longest, mut wakes) = (0, 0, 0);
            let mut first_wake = None;
            let mut last_sleep = None;
            for s in &all {
                let (a, b) = s.clipped(d0, d1, now);
                online += b - a;
                longest = longest.max(b - a);
                // 唤醒和休眠各按事件发生的业务日归属。
                if s.wake_at <= now && (d0..d1).contains(&s.wake_at.timestamp()) {
                    wakes += 1;
                    first_wake = Some(s.wake_at.min(first_wake.unwrap_or(s.wake_at)));
                }
                if let Some(t) = s.sleep_at.filter(|t| *t <= now && (d0..d1).contains(&t.timestamp())) {
                    last_sleep = last_sleep.max(Some(t));
                }
            }

            // 读入边界两侧的相邻点，电量按点归属，有线时长按区间裁剪。
            let cap = cfg.history_interval_s as i64 + cfg.tick_s.max(5) as i64;
            let local = |ts| DateTime::from_timestamp(ts, 0)
                .map(|t| t.with_timezone(&Local))
                .unwrap_or(now);
            let points = crate::history::History::load_range(
                cfg, local(d0 - cap), local(d1 + cap).min(now),
            );
            let levels: Vec<u8> = points.iter()
                .filter(|p| (d0..d1).contains(&p.at.timestamp()))
                .filter_map(|p| p.level)
                .collect();

            let mut wired_s = 0i64;
            for (i, p) in points.iter().enumerate() {
                if !p.wired || !p.online {
                    continue;
                }
                let start = p.at.timestamp();
                // 基线间隔允许一拍抖动，末点最多外推一拍。
                let end = points.get(i + 1)
                    .map(|next| next.at.timestamp().min(start + cap))
                    .unwrap_or(start + cfg.tick_s as i64);
                wired_s += (end.min(win_end) - start.max(d0)).max(0);
            }

            out.push(json!({
                "date": date,
                "sessions": wakes,
                "online_s": online,
                "online_text": util::dur_text(online),
                "offline_s": (win_end - d0 - online).max(0),
                "first_wake": first_wake.map(|t| t.format("%H:%M").to_string()),
                "last_sleep": last_sleep.map(|t| t.format("%H:%M").to_string()),
                "longest_s": longest,
                "level": {
                    "first": levels.first(),
                    "last": levels.last(),
                    "min": levels.iter().min(),
                    "max": levels.iter().max(),
                },
                "wired_s": wired_s,
            }));
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str) -> Config {
        let mut c = Config::default();
        c.data_dir =
            std::env::temp_dir().join(format!("hidread-session-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c.data_dir);
        std::fs::create_dir_all(&c.data_dir).unwrap();
        c
    }

    fn at(day: chrono::NaiveDate, h: u32, m: u32) -> DateTime<Local> {
        day.and_hms_opt(h, m, 0)
            .unwrap()
            .and_local_timezone(Local)
            .single()
            .unwrap()
    }

    fn append_session(c: &Config, id: u64, w: DateTime<Local>, e: DateTime<Local>, reason: &str) {
        util::append_line(
            &c.sessions_path(),
            &format!(
                "{id},{},{},{},{},{},{}",
                util::rfc3339(w),
                util::unix(w),
                util::rfc3339(e),
                util::unix(e),
                (e - w).num_seconds(),
                reason
            ),
        )
        .unwrap();
    }

    #[test]
    fn historical_daily_range_stops_at_today_and_reads_the_next_morning() {
        let c = cfg("daily-start");
        let day = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        let next = day.succ_opt().unwrap();
        append_session(&c, 1, at(day, 23, 0), at(next, 5, 0), "no_reply");
        let p = at(next, 3, 45);
        util::append_line(&c.history_path("2024-03-01".parse().unwrap()),
            &format!("{},{},74,0,online,12", util::rfc3339(p), util::unix(p))).unwrap();
        let s = SessionStore::load(&c);
        let now = at(next, 6, 0);
        let past = s.daily_from(&c, day, 1, now);
        assert_eq!(past[0]["date"], "2024-02-29");
        assert_eq!(past[0]["level"]["min"], 74);
        assert_eq!(past[0]["online_s"], 5 * 3600);
        let days = s.daily_from(&c, day, 31, now);
        assert_eq!(days.len(), 2);
        assert_eq!(days[1]["online_s"], 3600);
        assert_eq!(days, s.daily_until(&c, 2, now));
        assert!(s.daily_from(&c, next.succ_opt().unwrap(), 7, now).is_empty());
    }

    #[test]
    fn usage_sums_seconds_before_converting_to_minutes() {
        let c = cfg("usage-seconds");
        let day = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let start = at(day, 4, 0);
        for (id, a, b) in [(1, 0, 31), (2, 600, 631), (3, 3599, 3602)] {
            append_session(
                &c, id, start + ChronoDuration::seconds(a), start + ChronoDuration::seconds(b),
                "no_reply",
            );
        }
        let store = SessionStore::load_readonly(&c).unwrap();
        let now = at(day, 6, 0);
        let usage = store.usage(&c, 1, now);
        assert_eq!(usage[0]["hours"][0], 1);
        assert_eq!(usage[0]["hours"][1], 0);
        assert_eq!(usage[0]["total_s"], 65);
        assert_eq!(store.daily_until(&c, 1, now)[0]["online_s"], 65);
    }

    #[test]
    fn ongoing_session_splits_at_four_without_an_extra_wake() {
        let c = cfg("ongoing-split");
        let day = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let mut store = SessionStore::load(&c);
        store.ensure_open(&c, at(day, 3, 30)).unwrap();
        assert!(store.for_day(&c, day, at(day, 4, 0)).is_empty());
        let now = at(day, 4, 30);
        let daily = store.daily_until(&c, 2, now);
        let usage = store.usage(&c, 2, now);
        for i in 0..2 {
            assert_eq!(daily[i]["online_s"], 1800);
            assert_eq!(usage[i]["total_s"], 1800);
        }
        assert_eq!(daily[0]["sessions"], 1);
        assert_eq!(daily[1]["sessions"], 0);
        assert_eq!(store.for_day(&c, day, now)[0].1, 1800);
        assert_eq!(store.for_day(&c, day.pred_opt().unwrap(), now)[0].1, 1800);
        store.close(&c, now, "no_reply").unwrap();
        let closed = store.daily_until(&c, 2, now);
        assert_eq!(closed[0]["first_wake"], "03:30");
        assert_eq!(closed[0]["last_sleep"], Value::Null);
        assert_eq!(closed[1]["first_wake"], Value::Null);
        assert_eq!(closed[1]["last_sleep"], "04:30");
    }

    #[test]
    fn daily_clips_cross_midnight_sessions() {
        let c = cfg("clip");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let w = at(day, 23, 0);
        let e = at(day + ChronoDuration::days(1), 2, 0);
        append_session(&c, 1, w, e, "no_reply");

        let store = SessionStore::load(&c);
        let days = store.daily_until(&c, 2, at(day + ChronoDuration::days(1), 12, 0));
        assert_eq!(days[0]["date"], "2026-11-20");
        assert_eq!(days[0]["online_s"], 10800, "业务日 04:00 起：23:00→次日02:00 全归 11-20");
        assert_eq!(days[1]["online_s"], 0, "11-21 业务日从 04:00 才开始");
        assert_eq!(days[0]["sessions"], 1);
        assert_eq!(days[1]["sessions"], 0, "会话计数仍按开始日归属");
    }

    /// 业务日的尾巴（次日 00:00–04:00）必须算进前一天的电量与有线时长。
    #[test]
    fn daily_reads_history_past_midnight() {
        let c = cfg("tail");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        // 次日 01:00 与 01:05 各一个有线采样点（写在 11-21 的文件里）
        for i in 0..2 {
            let t = at(day + ChronoDuration::days(1), 1, 0) + ChronoDuration::seconds(i * 300);
            util::append_line(
                &c.history_path("2026-11-21".parse().unwrap()),
                &format!("{},{},80,1,online,10", util::rfc3339(t), util::unix(t)),
            )
            .unwrap();
        }
        let store = SessionStore::load(&c);
        // now 是 11-21 02:00 → 业务日还是 11-20；days=2 时输出 [11-19, 11-20]
        let days = store.daily_until(&c, 2, at(day + ChronoDuration::days(1), 2, 0));
        assert_eq!(days[0]["date"], "2026-11-19");
        assert_eq!(days[1]["date"], "2026-11-20");
        // 300 s 的采样间隔 + 末点外推一拍（60 s）：末点之后没有观测，
        // 只推到"还剩多少时间"，绝不越出业务日
        assert_eq!(
            days[1]["wired_s"], 360,
            "次日 01:00–01:05 的插线时长应归 11-20 业务日"
        );
        assert_eq!(days[1]["level"]["min"], 80);
    }

    #[test]
    fn wired_seconds_follow_sample_spacing() {
        let c = cfg("wired");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        // 300s 一个基线点，全部有线在线：2 个间隔 × 300s + 末点 1 个 tick
        for i in 0..3 {
            let t = at(day, 10, 0) + ChronoDuration::seconds(i * 300);
            util::append_line(
                &c.history_path("2026-11-20".parse().unwrap()),
                &format!("{},{},80,1,online,10", util::rfc3339(t), util::unix(t)),
            )
            .unwrap();
        }
        let store = SessionStore::load(&c);
        let days = store.daily_until(&c, 1, at(day, 23, 0));
        assert_eq!(days[0]["wired_s"], 660, "2×300s + 末点 60s");
    }

    #[test]
    fn wired_seconds_tolerate_jitter() {
        let c = cfg("wired-jitter");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        // 抖动把基线拉到 320s：不能被截平到 300s，否则每段白丢 20s
        for i in 0..3 {
            let t = at(day, 10, 0) + ChronoDuration::seconds(i * 320);
            util::append_line(
                &c.history_path("2026-11-20".parse().unwrap()),
                &format!("{},{},80,1,online,10", util::rfc3339(t), util::unix(t)),
            )
            .unwrap();
        }
        let store = SessionStore::load(&c);
        let days = store.daily_until(&c, 1, at(day, 23, 0));
        assert_eq!(days[0]["wired_s"], 700, "2×320s + 末点 60s，不按 300 截断");
    }

    /// 审查 P1-01：只读查询看到过期状态时不能归档、不能删快照。
    #[test]
    fn readonly_load_never_touches_ledger() {
        let c = cfg("readonly");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 7,
                "wake_at": util::rfc3339(at(day, 9, 0)),
                "wake_unix": util::unix(at(day, 9, 0)),
                // 远早于 now：服务模式会判"过期并归档"
                "last_seen_unix": util::unix(at(day, 9, 30)),
            }),
        )
        .unwrap();

        let ro = SessionStore::load_with(&c, false, at(day, 12, 0)).unwrap();
        assert!(ro.current().is_none());
        let rows = ro.all(&c);
        assert_eq!(rows[0].sleep_at, Some(at(day, 9, 30)));
        assert_eq!(rows[0].duration_s(Local::now()), 1800);
        assert!(
            !c.sessions_path().exists(),
            "只读查询不能往 sessions.csv 里写行"
        );
        assert!(
            c.session_state_path().exists(),
            "只读查询不能删状态文件"
        );
    }

    #[test]
    fn readonly_snapshot_obeys_recovery_window_across_four() {
        let mut c = cfg("readonly-boundary");
        c.tick_s = 100;
        let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let wake = at(day, 3, 30);
        let last = at(day, 4, 30);
        let path = c.session_state_path();
        util::write_json_atomic(&path, &json!({
            "id":42, "wake_unix":wake.timestamp(), "last_seen_unix":last.timestamp()
        })).unwrap();
        let before = std::fs::read(&path).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        let boundary = last + ChronoDuration::seconds(300);
        let fresh = SessionStore::load_with(&c, false, boundary).unwrap();
        assert!(fresh.current().is_some());
        assert_eq!(fresh.for_day(&c, day, boundary)[0].1, 2100);
        let expired = SessionStore::load_with(&c, false, boundary + ChronoDuration::seconds(1)).unwrap();
        assert!(expired.current().is_none());
        let now = at(day, 12, 0);
        for d in [day.pred_opt().unwrap(), day] {
            assert_eq!(expired.for_day(&c, d, now)[0].1, 1800);
            assert_eq!(expired.daily_from(&c, d, 1, now)[0]["online_s"], 1800);
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        assert!(!c.sessions_path().exists());

        // 时钟回拨使最后观测早于唤醒时，不给这段记录补出负时长。
        util::write_json_atomic(&path, &json!({
            "id":42, "wake_unix":wake.timestamp(), "last_seen_unix":wake.timestamp() - 1
        })).unwrap();
        let reversed = SessionStore::load_with(&c, false, now).unwrap();
        assert_eq!(reversed.all(&c)[0].sleep_at, Some(wake));
    }

    /// 审查 P1-02：收尾写失败时不能丢这一行，恢复可写后要补上。
    #[test]
    fn close_keeps_line_when_append_fails() {
        let c = cfg("close-retry");
        let mut s = SessionStore::load(&c);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        s.ensure_open(&c, at(day, 9, 0)).unwrap();

        // 把 sessions.csv 变成一个目录，让 append 必然失败
        let path = c.sessions_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();

        let err = s.close(&c, at(day, 10, 0), "no_reply");
        assert!(err.is_err(), "写不进去应把错误报上来");
        assert!(s.current().is_none(), "已经决定收尾");

        // 磁盘恢复：下一拍补写，一行都不能少
        std::fs::remove_dir_all(&path).unwrap();
        s.flush(&c).unwrap();
        let rows = util::read_rows(&c.sessions_path());
        assert_eq!(rows.len(), 1, "补写成功");
        assert_eq!(rows[0][5], "3600", "时长仍是 9:00→10:00");
    }

    /// 保留坏尾行和原快照。修复后重复启动只能补写一次。
    #[test]
    fn recovery_session_tail_and_retry() {
        let c = cfg("broken-tail");
        let state = br#"{"id":42,"wake_unix":100,"last_seen_unix":200}"#;
        std::fs::write(c.session_state_path(), state).unwrap();
        for tail in ["42,2023-", "42,x,100,y,bad,100,no_reply\n", "42,x,100,y,200,100,",
                     "42,x,100,y,200,100,no_rep"] {
            std::fs::write(c.sessions_path(), tail).unwrap();
            assert!(SessionStore::try_load(&c).is_err());
            assert_eq!(std::fs::read(c.session_state_path()).unwrap(), state);
            assert_eq!(std::fs::read_to_string(c.sessions_path()).unwrap(), tail);
        }
        std::fs::write(c.sessions_path(), "41,x,10,y,20,10,no_reply").unwrap();
        SessionStore::try_load(&c).unwrap();
        std::fs::write(c.session_state_path(), state).unwrap();
        SessionStore::try_load(&c).unwrap();
        assert_eq!(SessionStore::closed(&c).len(), 2);
        assert!(!c.session_state_path().exists());
    }

    #[test]
    fn recovery_session_bad_state() {
        let c = cfg("bad-state");
        for bad in ["{bad", "{}", "[42,100,200]", r#"{"id":42,"wake_unix":0,"last_seen_unix":"bad"}"#] {
            std::fs::write(c.session_state_path(), bad).unwrap();
            assert!(SessionStore::try_load(&c).is_err());
            assert!(SessionStore::load_readonly(&c).is_err());
            assert_eq!(std::fs::read_to_string(c.session_state_path()).unwrap(), bad);
        }
    }

    #[test]
    fn restart_skips_already_archived_session() {
        let c = cfg("dedupe");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        append_session(&c, 3, at(day, 9, 0), at(day, 10, 0), "no_reply");
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 3,
                "wake_at": util::rfc3339(at(day, 9, 0)),
                "wake_unix": util::unix(at(day, 9, 0)),
                "last_seen_unix": util::unix(at(day, 10, 0)),
            }),
        )
        .unwrap();

        let s = SessionStore::load(&c);
        assert!(s.current().is_none(), "已入账的会话不该再恢复成进行中");
        assert_eq!(
            util::read_rows(&c.sessions_path()).len(),
            1,
            "不能多出第二行"
        );
        assert!(!c.session_state_path().exists(), "残留快照应被清掉");
    }

    /// 审查 P2-06：重启后待确认的会话不会无限延长，超时按最后观测收尾。
    #[test]
    fn resumed_session_is_pending_until_confirmed() {
        let c = cfg("resume");
        let last = Local::now() - ChronoDuration::seconds(30);
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 1,
                "wake_at": util::rfc3339(last - ChronoDuration::hours(1)),
                "wake_unix": util::unix(last - ChronoDuration::hours(1)),
                "last_seen_unix": util::unix(last),
            }),
        )
        .unwrap();

        let mut s = SessionStore::load(&c);
        assert!(s.current().is_none(), "恢复后先是待确认，不直接算在线");
        assert!(s.tracking(), "但仍然在追这段会话");
        // 状态文件按秒存时间戳，比较到秒
        assert_eq!(
            s.resume_last_seen().map(|t| t.timestamp()),
            Some(last.timestamp())
        );

        // 统计按最后观测收尾，而不是算到 now（否则每小时都会自己长一截）
        let all = s.all(&c);
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].duration_s(Local::now()),
            3600,
            "只算到最后观测那一秒"
        );

        // 长时间没应答：按最后观测归档
        s.close_resume(&c, "no_reply").unwrap();
        let rows = util::read_rows(&c.sessions_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][5], "3600");
        assert!(!s.tracking());
    }

    /// 重启很快（间隔在阈值内）：续上原会话，不另起一段。
    #[test]
    fn short_restart_continues_session() {
        let c = cfg("resume-continue");
        let last = Local::now() - ChronoDuration::seconds(5);
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 1,
                "wake_at": util::rfc3339(last - ChronoDuration::hours(2)),
                "wake_unix": util::unix(last - ChronoDuration::hours(2)),
                "last_seen_unix": util::unix(last),
            }),
        )
        .unwrap();

        let mut s = SessionStore::load(&c);
        s.ensure_open(&c, Local::now()).unwrap();
        assert_eq!(s.current().map(|x| x.id), Some(1), "应续上原有 id");
        assert!(!c.sessions_path().exists(), "续接不该写入新的会话行");
    }

    /// 间隔太远才拿到应答：先按最后观测收尾，再开新会话。
    #[test]
    fn late_reply_closes_then_opens_new_session() {
        let c = cfg("resume-late");
        // 加载时还没过期（100s < 180s），等到第一次应答时已经超窗
        let last = Local::now() - ChronoDuration::seconds(100);
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 5,
                "wake_at": util::rfc3339(last - ChronoDuration::hours(1)),
                "wake_unix": util::unix(last - ChronoDuration::hours(1)),
                "last_seen_unix": util::unix(last),
            }),
        )
        .unwrap();

        let mut s = SessionStore::load(&c);
        assert!(s.tracking(), "加载时仍是待确认");
        s.ensure_open(&c, Local::now() + ChronoDuration::seconds(300))
            .unwrap();
        let rows = util::read_rows(&c.sessions_path());
        assert_eq!(rows.len(), 1, "旧会话按最后观测收尾");
        assert_eq!(rows[0][0], "5");
        assert_eq!(s.current().map(|x| x.id), Some(6), "新会话另起 id");
    }

    /// 审查 P1-02 第二轮：连续两次收尾都写失败时，第二条不能把第一条盖掉。
    #[test]
    fn pending_queue_keeps_every_line_in_order() {
        let c = cfg("pending-queue");
        let mut s = SessionStore::load(&c);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        s.ensure_open(&c, at(day, 8, 0)).unwrap();

        let path = c.sessions_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.close(&c, at(day, 9, 0), "no_reply").is_err());

        // 服务在另一次收尾里又攒了一条（这里直接塞回进行中状态模拟）
        s.open = Some(Session {
            id: 2,
            wake_at: at(day, 9, 30),
            sleep_at: None,
            end_reason: "ongoing".into(),
        });
        assert!(s.close(&c, at(day, 10, 0), "no_reply").is_err());
        assert_eq!(s.pending_len(), 2, "待写记录是队列，不能互相覆盖");

        std::fs::remove_dir_all(&path).unwrap();
        s.flush(&c).unwrap();
        let rows = util::read_rows(&c.sessions_path());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "1", "先失败的那条先写");
        assert_eq!(rows[1][0], "2");
    }

    /// 审查 P1-02 第二轮：补写没成功之前不许开新会话，否则新会话的 persist
    /// 会改写状态文件，积压的那条重启后就彻底没了。
    #[test]
    fn unflushed_close_blocks_state_advance() {
        let c = cfg("block-open");
        let mut s = SessionStore::load(&c);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        s.ensure_open(&c, at(day, 8, 0)).unwrap();
        let state_before = std::fs::read(c.session_state_path()).unwrap();

        let path = c.sessions_path();
        std::fs::remove_file(&path).ok();
        std::fs::create_dir_all(&path).unwrap();
        assert!(s.close(&c, at(day, 9, 0), "no_reply").is_err());

        assert!(
            s.ensure_open(&c, at(day, 9, 30)).is_err(),
            "补写没成功就不该推进状态"
        );
        assert!(s.current().is_none());
        assert_eq!(
            std::fs::read(c.session_state_path()).unwrap(),
            state_before,
            "进行中会话的状态文件不能被改写"
        );
    }

    /// 启动时读不到账本必须保留快照，等账本恢复后再对账。
    #[test]
    fn startup_archive_failure_keeps_record() {
        let c = cfg("startup-fail");
        let last = Local::now() - ChronoDuration::hours(10);
        util::write_json_atomic(
            &c.session_state_path(),
            &json!({
                "id": 7,
                "wake_at": util::rfc3339(last - ChronoDuration::hours(1)),
                "wake_unix": util::unix(last - ChronoDuration::hours(1)),
                "last_seen_unix": util::unix(last),
            }),
        )
        .unwrap();

        // 断盘：sessions.csv 变成一个目录
        std::fs::create_dir_all(c.sessions_path()).unwrap();
        assert!(SessionStore::try_load(&c).is_err());
        assert!(c.session_state_path().exists());

        std::fs::remove_dir_all(c.sessions_path()).unwrap();
        SessionStore::try_load(&c).unwrap();
        let rows = util::read_rows(&c.sessions_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][6], "service_stop");
        assert!(!c.session_state_path().exists(), "归档成功后才清快照");
    }

    #[test]
    fn daily_mean_excludes_partial_days_and_includes_idle_days() {
        let c = cfg("daily-mean");
        let d = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let day = |n| d + ChronoDuration::days(n);
        append_session(&c, 1, at(d, 9, 0), at(d, 10, 0), "no_reply");
        append_session(&c, 2, at(day(1), 3, 0), at(day(1), 10, 0), "no_reply");
        append_session(&c, 3, at(day(4), 4, 0), at(day(4), 9, 0), "no_reply");
        let s = SessionStore::load(&c);
        assert_eq!(s.mean_daily_hours(&c, at(day(4), 3, 0)), None);
        assert_eq!(s.mean_daily_hours(&c, at(day(4), 10, 0)), Some(2.0));
    }

    #[test]
    fn archived_session_wins_over_previous_snapshot() {
        let c = cfg("snapshot");
        let mut store = SessionStore::load(&c);
        let now = Local::now();
        store.ensure_open(&c, now - ChronoDuration::minutes(5)).unwrap();
        let snapshot = store.clone();
        store.close(&c, now, "no_reply").unwrap();
        assert_eq!(snapshot.all(&c).len(), 1);
        assert_eq!(snapshot.spans_between(&c, 0, now.timestamp(), now).len(), 1);
    }

    #[test]
    fn wired_interval_straddles_business_days() {
        let c = cfg("straddle");
        let d = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        for x in [at(d, 3, 58), at(d, 4, 3)] {
            util::append_line(
                &c.history_path("2026-11-20".parse().unwrap()),
                &format!("{},{},80,1,online,10", util::rfc3339(x), util::unix(x)),
            ).unwrap();
        }
        let days = SessionStore::load(&c).daily_until(&c, 2, at(d, 4, 3));
        assert_eq!(days[0]["wired_s"], 120);
        assert_eq!(days[1]["wired_s"], 180);
        assert_eq!(days[1]["offline_s"], 180);
    }

    /// 有线时长要用 04:00 那个点当右端点：03:55 插着线、04:00 拔掉，这 5 分钟
    /// 属于前一天，但 04:00 的电量只归新一天。
    #[test]
    fn boundary_sample_still_ends_previous_wired_interval() {
        let c = cfg("wired-boundary");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let next = day + ChronoDuration::days(1);
        for (t, lv, wired) in [(at(next, 3, 55), 80, 1), (at(next, 4, 0), 75, 0)] {
            util::append_line(
                &c.history_path("2026-11-21".parse().unwrap()),
                &format!(
                    "{},{},{},{},online,10",
                    util::rfc3339(t),
                    util::unix(t),
                    lv,
                    wired
                ),
            )
            .unwrap();
        }

        let store = SessionStore::load(&c);
        let days = store.daily_until(&c, 2, at(next, 5, 0));
        assert_eq!(days[0]["date"], "2026-11-20");
        assert_eq!(
            days[0]["wired_s"], 300,
            "03:55→04:00 的有线时长归前一天"
        );
        assert_eq!(days[0]["level"]["last"], 80, "前一天的电量不含 04:00");
        assert_eq!(days[1]["level"]["first"], 75, "04:00 的电量归新一天");
        // 04:00 是无线采样，新一天从这一刻起没有有线区间
        assert_eq!(days[1]["wired_s"], 0);
    }

    /// 审查 P2-09 第二轮：25 小时业务日的最后一小时曾经让桶循环原地打转。
    #[test]
    fn hour_buckets_terminate_on_dst_days() {
        // 夏令时回拨：业务日 25 小时，最后一段落在偏移 24h 之后
        let mut day25 = [false; 24];
        mark_hours(&mut day25, 0, 86_400, 90_000);
        assert!(day25.iter().any(|x| *x), "落不进桶也不能死循环，至少要标记一格");

        // 夏令时前进：业务日 23 小时，正好铺满前 23 格，最后一格不该被点亮
        let mut day23 = [false; 24];
        mark_hours(&mut day23, 0, 0, 82_800);
        assert_eq!(day23.iter().filter(|x| **x).count(), 23);
    }

    /// 审查 P2-09 第二轮：恰好落在次日 04:00 的采样点只能归新的一天。
    #[test]
    fn boundary_sample_belongs_to_next_day_only() {
        let c = cfg("boundary");
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let d1 = at(day + ChronoDuration::days(1), 4, 0);
        util::append_line(
            &c.history_path("2026-11-21".parse().unwrap()),
            &format!("{},{},70,1,online,10", util::rfc3339(d1), util::unix(d1)),
        )
        .unwrap();

        let store = SessionStore::load(&c);
        let days = store.daily_until(&c, 2, at(day + ChronoDuration::days(1), 5, 0));
        assert_eq!(days[0]["date"], "2026-11-20");
        assert_eq!(
            days[0]["level"]["min"],
            Value::Null,
            "04:00 的点不属于前一天"
        );
        assert_eq!(days[1]["level"]["min"], 70);
        assert_eq!(days[1]["wired_s"], 60, "只有末点外推的一拍");
    }

    #[test]
    fn business_bounds_are_04_00_local() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let b = business_bounds(day, 1);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], at(day, 4, 0).timestamp());
        assert_eq!(b[1], at(day + ChronoDuration::days(1), 4, 0).timestamp());
    }
}
