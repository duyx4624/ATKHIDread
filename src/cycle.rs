//! 放电周期：一次「拔线 → 再插线」之间的离线续航。
//!
//! 边界只认插拔线，不再用电量阈值收尾——电量见底时周期仍在进行，
//! 卡片上能看到这轮到底跑了多久（旧版到 10% 就归档，恰好是用户最想看的时刻）。
//!
//! 防抖（`cycle_debounce_min`）解决「连续插拔污染记录」：
//! - 插线后不足 N 分钟又拔线 → 判为手抖，撤销这次插线，周期继续计时；
//! - 整段周期不足 N 分钟 → 判为误插拔，直接丢弃，不写 CSV。
//!
//! 插线收尾是**延迟确认**的：插线那一刻先挂进 `pending_end`，等防抖窗口过去
//! 才落盘，但记录的结束时间仍是插线时刻。这样不必事后回滚已写的 CSV。

use anyhow::Result;
use chrono::{DateTime, Local};
use serde_json::{json, Value};

use crate::config::Config;
use crate::util;

#[derive(Debug, Clone)]
struct Current {
    id: u64,
    start_at: DateTime<Local>,
    start_level: u8,
    quality: String,
    /// 设备没应答的累计秒数
    offline_s: i64,
    /// 设备应答期间累计的秒数（近似"这轮真正在用多久"）
    online_s: i64,
    /// 拔线前这次充电持续了多少分钟（在 open 时定格）
    charge_min: i64,
}

/// 已插线、等待防抖窗口确认的收尾点。
#[derive(Debug, Clone)]
struct PendingEnd {
    /// 插线那一刻（真正的周期终点）
    at: DateTime<Local>,
    level: u8,
}

#[derive(Clone)]
pub struct CycleStore {
    current: Option<Current>,
    pending_end: Option<PendingEnd>,
    charge_started: Option<DateTime<Local>>,
    last_wired: Option<bool>,
    last_online: Option<DateTime<Local>>,
    offline_since: Option<DateTime<Local>>,
    next_id: u64,
}

impl CycleStore {
    pub fn load(cfg: &Config) -> Self {
        let mut store = Self {
            current: None,
            pending_end: None,
            charge_started: None,
            last_wired: None,
            last_online: None,
            offline_since: None,
            // 状态文件可能丢（手工删除/异常退出），用 CSV 里的最大 id 兜底，避免重号
            next_id: Self::next_id_from_csv(cfg),
        };

        if let Ok(text) = std::fs::read_to_string(cfg.cycle_state_path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(start_unix) = v.get("start_unix").and_then(Value::as_i64) {
                    if let Some(at) =
                        DateTime::from_timestamp(start_unix, 0).map(|t| t.with_timezone(&Local))
                    {
                        let id = v.get("id").and_then(Value::as_u64).unwrap_or(1);
                        store.current = Some(Current {
                            id,
                            start_at: at,
                            start_level: v
                                .get("start_level")
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u8,
                            quality: v
                                .get("quality")
                                .and_then(Value::as_str)
                                .unwrap_or("partial")
                                .to_string(),
                            offline_s: v.get("offline_s").and_then(Value::as_i64).unwrap_or(0),
                            online_s: v.get("online_s").and_then(Value::as_i64).unwrap_or(0),
                            charge_min: v.get("charge_min").and_then(Value::as_i64).unwrap_or(0),
                        });
                        store.next_id = store.next_id.max(id + 1);
                    }
                }
                // 这几项决定"重启后能不能续上充电计时/插线确认/失联收尾"
                store.last_online = ts_field(&v, "last_seen_unix");
                store.charge_started = ts_field(&v, "charge_started_unix");
                if let Some(p_at) = ts_field(&v, "pending_at_unix") {
                    store.pending_end = Some(PendingEnd {
                        at: p_at,
                        level: v
                            .get("pending_level")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u8,
                    });
                }
            }
        }

        store
    }

    fn next_id_from_csv(cfg: &Config) -> u64 {
        util::read_rows(&cfg.cycles_path())
            .iter()
            .filter(|r| !r.is_empty() && r[0] != "cycle_id")
            .filter_map(|r| r[0].parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            + 1
    }

    /// 落盘完整状态（周期 + 插线确认进度）。
    ///
    /// 只写周期字段是不够的：`pending_end` 丢了会让一次重启把重插误判成
    /// "还在放电"，`last_seen` 丢了则 `on_offline` 永不收尾。
    fn persist(&self, cfg: &Config) -> Result<()> {
        if self.current.is_none() && self.pending_end.is_none() && self.charge_started.is_none() {
            let _ = std::fs::remove_file(cfg.cycle_state_path());
            return Ok(());
        }

        let mut v = json!({
            "last_seen_unix": self.last_online.map(util::unix),
            "charge_started_unix": self.charge_started.map(util::unix),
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
        if let Some(p) = &self.pending_end {
            v["pending_at_unix"] = json!(util::unix(p.at));
            v["pending_level"] = json!(p.level);
        }
        util::write_json_atomic(&cfg.cycle_state_path(), &v)
    }

    pub fn current_json(&self, now: DateTime<Local>, last_level: Option<u8>) -> Value {
        match &self.current {
            Some(c) => {
                // 已经插线但还在防抖窗口内：时长冻结在插线时刻，别让数字继续空涨
                let end = self.pending_end.as_ref().map(|p| p.at).unwrap_or(now);
                let d = (end - c.start_at).num_seconds().max(0);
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

        // 在线时长只累计「上次应答 → 这次应答」的短间隔。
        // 超过两拍说明中间休眠/断连过，那段不算使用；宁少不多。
        if let (Some(c), Some(prev)) = (self.current.as_mut(), prev_seen) {
            let step = (at - prev).num_seconds();
            let cap = (cfg.tick_s as i64 * 2).max(120);
            if step > 0 && step <= cap {
                c.online_s += step;
            }
        }

        if let Some(t) = self.offline_since.take() {
            if let Some(c) = self.current.as_mut() {
                c.offline_s += (at - t).num_seconds().max(0);
            }
        }

        let prev = self.last_wired.replace(wired);
        let grace_s = cfg.cycle_debounce_min as i64 * 60;

        // ① 插线状态：防抖窗口走完才真正收尾
        let mut jitter = false;
        if wired {
            if let Some(p) = self.pending_end.clone() {
                if (at - p.at).num_seconds() >= grace_s {
                    self.pending_end = None;
                    self.close(cfg, p.at, Some(p.level), "", "plugged_in")?;
                }
            }
        } else if self.pending_end.take().is_some() {
            // ② 插上又拔了：手抖，撤销收尾，周期继续
            jitter = true;
            // 这次充电没撑过防抖窗口，不该计入 charge_min
            if let Some(s) = self.charge_started {
                if (at - s).num_seconds() < grace_s {
                    self.charge_started = None;
                }
            }
            self.persist(cfg)?;
        }

        // ③ 处理跳变
        match (prev, wired) {
            (Some(false), true) => {
                // 插线：挂起收尾，等防抖窗口确认
                if self.current.is_some() && self.pending_end.is_none() {
                    self.pending_end = Some(PendingEnd { at, level });
                }
                if self.charge_started.is_none() {
                    self.charge_started = Some(at);
                }
                self.persist(cfg)?;
            }
            (Some(true), false) if !jitter => {
                // 拔线：开一个新区间，起点就是这一刻
                let quality = quality_for(cfg, level);
                // open 内部要把 charge_min 定格，必须排在清 charge_started 之前
                self.open(cfg, at, level, quality, "unplugged")?;
                self.charge_started = None;
                self.persist(cfg)?;
            }
            (None, true) => {
                // 服务启动时已经在充电：本次充电从这时候算起，
                // 若已有进行中周期，同样挂起收尾（结束时间取首次采样时刻）
                if self.current.is_some() && self.pending_end.is_none() {
                    self.pending_end = Some(PendingEnd { at, level });
                }
                if self.charge_started.is_none() {
                    self.charge_started = Some(at);
                }
                self.persist(cfg)?;
            }
            (None, false) => {
                // 服务晚于拔线启动：没有进行中的周期只能记一个估计起点
                if self.current.is_none() {
                    self.open(cfg, at, level, "estimated", "estimated_start")?;
                }
            }
            _ => {}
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
                self.pending_end = None;
                self.close(cfg, p.at, Some(p.level), "", "plugged_in")?;
                return Ok(());
            }
        }

        let Some(c) = &self.current else {
            return Ok(());
        };
        let dead_s = cfg.cycle_dead_hours as i64 * 3600;
        if let Some(last) = self.last_online {
            if (at - last).num_seconds() > dead_s {
                self.close(cfg, last, None, "unknown_end", "no_reply")?;
            }
        } else {
            let _ = c;
        }
        Ok(())
    }

    fn open(
        &mut self,
        cfg: &Config,
        at: DateTime<Local>,
        level: u8,
        quality: &str,
        note: &str,
    ) -> Result<()> {
        // 防御：理论上不会重叠，真重叠了以新的为准，避免两段周期算同一段时间
        self.current = None;
        let c = Current {
            id: self.next_id,
            start_at: at,
            start_level: level,
            quality: quality.to_string(),
            offline_s: 0,
            online_s: 0,
            // 必须在清掉 charge_started 之前定格
            charge_min: self
                .charge_started
                .map(|s| (at - s).num_minutes().max(0))
                .unwrap_or(0),
        };
        self.next_id += 1;
        let _ = note;
        self.current = Some(c);
        self.persist(cfg)
    }

    /// 收尾。`forced_quality` 非空时覆盖周期本身的质量（例如 unknown_end）。
    /// `end_level` 为 `None` 表示结束电量不可知（失联收尾），CSV 里写空而不是 0——
    /// 0 会被当成"真的耗到 0%"，那是伪造数据。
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
        let duration = (end - c.start_at).num_seconds().max(0);

        // 太短的插拔不配占一行：连续插拔不该在历史里留下碎渣
        if duration < cfg.cycle_debounce_min as i64 * 60 {
            self.persist(cfg)?;
            return Ok(());
        }

        let quality = if forced_quality.is_empty() {
            c.quality.clone()
        } else {
            forced_quality.to_string()
        };

        // 结束电量不可知时留空：写 0 会被误读成"真的耗到 0%"
        let end_level_text = end_level.map(|v| v.to_string()).unwrap_or_default();

        // online_s 追加在第 13 列，前 12 列的列位保持不变，旧数据照常解析
        let line = format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{}",
            c.id,
            util::rfc3339(c.start_at),
            util::unix(c.start_at),
            c.start_level,
            util::rfc3339(end),
            util::unix(end),
            end_level_text,
            duration,
            c.offline_s,
            c.charge_min,
            quality,
            note,
            c.online_s
        );
        util::append_line(&cfg.cycles_path(), &line)?;
        self.persist(cfg)
    }

    /// 历史周期（按结束时间倒序）。
    pub fn history(cfg: &Config, limit: usize) -> Vec<Value> {
        let mut rows: Vec<Value> = util::read_rows(&cfg.cycles_path())
            .into_iter()
            .filter(|r| r.len() >= 12 && r[0] != "cycle_id")
            .filter_map(|r| {
                let duration = r[7].parse::<i64>().ok()?;
                // 旧数据没有第 13 列，按 0 处理
                let online = r.get(12).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                Some(json!({
                    "cycle_id": r[0].parse::<u64>().ok()?,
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
                }))
            })
            .collect();

        rows.reverse();
        rows.truncate(limit.max(1));
        rows
    }

    /// 只统计「满电出发」的周期，且只看最近 20 个。
    ///
    /// 起点不满的（partial）、起点靠猜的（estimated）、结束不可知的（unknown_end）
    /// 都不进平均——它们的时长天然偏短或偏长，混进来只会让续航数字失真。
    pub fn stats(cfg: &Config) -> Value {
        let durations: Vec<i64> = util::read_rows(&cfg.cycles_path())
            .into_iter()
            .filter(|r| r.len() >= 12 && r[0] != "cycle_id")
            // charged_estimated 是旧版本留下的满电估计起点，仍然按满电看待
            .filter(|r| r[10] == "charged" || r[10] == "charged_estimated")
            .filter_map(|r| r[7].parse::<i64>().ok())
            .collect();

        let start = durations.len().saturating_sub(20);
        let window = &durations[start..];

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
        c.data_dir = std::env::temp_dir().join(format!("hidread-cycle-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c.data_dir);
        std::fs::create_dir_all(&c.data_dir).unwrap();
        c
    }

    fn t(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 18, h, m, 0).unwrap()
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
        assert!(util::read_rows(&c.cycles_path()).is_empty(), "确认前不写 CSV");

        // 防抖窗口走完才落盘
        s.on_sample(&c, t(20, 5), 3, true).unwrap();
        assert!(s.current_json(t(20, 6), Some(3)).is_null());

        let rows = util::read_rows(&c.cycles_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][7], "36000", "10:00→20:00 应为 10 小时");
        assert_eq!(rows[0][10], "charged");
        assert_eq!(rows[0][11], "plugged_in");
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

        let rows = util::read_rows(&c.cycles_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][7], "36000", "抖动不能把 10 小时切成两段");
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
            util::read_rows(&c.cycles_path()).is_empty(),
            "3 分钟的误插拔不该写进历史"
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
        let rows = util::read_rows(&c.cycles_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0][5],
            util::unix(t(20, 0)).to_string(),
            "结束时间应是最初的插线时刻"
        );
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

        let rows = util::read_rows(&c.cycles_path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][10], "unknown_end");
    }

    #[test]
    fn stats_only_count_charged_cycles() {
        let c = cfg("stats");
        let header = "cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note";
        util::append_line(&c.cycles_path(), header).unwrap();
        for (i, (dur, q)) in [
            (100_000, "charged"),
            (50_000, "partial"),
            (80_000, "unknown_end"),
        ]
        .iter()
        .enumerate()
        {
            util::append_line(
                &c.cycles_path(),
                &format!("{i},x,0,100,y,0,10,{dur},0,30,{q},ok"),
            )
            .unwrap();
        }

        let st = CycleStore::stats(&c);
        assert_eq!(st["count"], 1, "只有满电出发的周期参与统计");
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

        let rows = util::read_rows(&c.cycles_path());
        assert!(rows.is_empty(), "进行中周期不应提前落盘");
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

        let rows = util::read_rows(&c.cycles_path());
        assert_eq!(rows[0][6], "", "结束电量不可知时留空，写 0 是伪造数据");

        let h = CycleStore::history(&c, 10);
        assert!(h[0]["end_level"].is_null());
    }

    #[test]
    fn history_reads_online_column() {
        let c = cfg("history-online");
        util::append_line(
            &c.cycles_path(),
            "cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note,online_s",
        )
        .unwrap();
        util::append_line(
            &c.cycles_path(),
            "1,x,0,100,y,0,20,36000,0,30,charged,plugged_in,12345",
        )
        .unwrap();

        let h = CycleStore::history(&c, 1);
        assert_eq!(h[0]["online_s"], 12345);
        assert_eq!(h[0]["online_text"], util::hours_text(12345));
        assert_eq!(h[0]["end_level"], 20);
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
    fn old_rows_without_online_column_still_parse() {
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
    }
}
