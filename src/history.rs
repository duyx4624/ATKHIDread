//! 历史采样：内存环形缓冲（24h）+ 按天 CSV 落盘。

use std::collections::VecDeque;

use anyhow::Result;
use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate};

use crate::config::Config;
use crate::util;

/// 一个采样点。
#[derive(Debug, Clone)]
pub struct Point {
    pub at: DateTime<Local>,
    pub level: Option<u8>,
    pub wired: bool,
    pub online: bool,
    pub read_ms: u32,
}

#[derive(Clone)]
pub struct History {
    ring: VecDeque<Point>,
    last_level: Option<u8>,
    last_online: Option<bool>,
    last_wired: Option<bool>,
    last_write: Option<DateTime<Local>>,
}

impl History {
    pub fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(1500),
            last_level: None,
            last_online: None,
            last_wired: None,
            last_write: None,
        }
    }

    /// 决定是否落盘：值变化、连接状态变化、**插拔状态变化**、或距上次基线超过 `history_interval_s`。
    ///
    /// 插拔状态必须单独判：拔线那一刻电量通常没变、链路也仍算 online，
    /// 只靠另外两个条件会被判成"没有新信息"，于是周期起点（12:21:02）
    /// 和曲线上的插拔标记（12:22:06）差出一整拍。
    pub fn record(&mut self, cfg: &Config, p: Point, force: bool) -> Result<bool> {
        let changed = self.last_level != p.level;
        let link_changed = self.last_online != Some(p.online);
        let wired_changed = self.last_wired != Some(p.wired);
        let baseline_due = self
            .last_write
            .map(|t| (p.at - t).num_seconds() >= cfg.history_interval_s as i64)
            .unwrap_or(true);

        let should_write =
            force || changed || link_changed || wired_changed || (baseline_due && p.online);
        if !should_write {
            return Ok(false);
        }

        if !p.online && !link_changed && !force && !wired_changed {
            return Ok(false);
        }

        let date = p.at.format("%Y-%m-%d").to_string();
        let line = format!(
            "{},{},{},{},{},{}",
            util::rfc3339(p.at),
            util::unix(p.at),
            p.level.map(|v| v.to_string()).unwrap_or_default(),
            if p.wired { 1 } else { 0 },
            if p.online { "online" } else { "offline" },
            p.read_ms
        );
        util::append_line(&cfg.history_path(&date), &line)?;

        self.last_level = p.level;
        self.last_online = Some(p.online);
        self.last_wired = Some(p.wired);
        self.last_write = Some(p.at);

        self.ring.push_back(p);
        while self.ring.len() > 1500 {
            self.ring.pop_front();
        }
        Ok(true)
    }

    /// 启动时把最近 24h 的磁盘数据灌回内存环形缓冲。
    ///
    /// 否则进程一重启，`/history?hours<=24` 就读内存、返回空，
    /// 曲线要等重新攒够采样点才出现。
    pub fn preload(&mut self, cfg: &Config) -> Result<()> {
        let now = Local::now();
        let from = now - ChronoDuration::hours(24);
        let points = Self::load_range(cfg, from, now);

        if let Some(last) = points.last() {
            self.last_level = last.level;
            self.last_online = Some(last.online);
            self.last_wired = Some(last.wired);
            self.last_write = Some(last.at);
        }
        for p in points {
            self.ring.push_back(p);
        }
        while self.ring.len() > 1500 {
            self.ring.pop_front();
        }
        Ok(())
    }

    /// 桶降采样：把 `points` 压缩到约 `max` 个点。
    ///
    /// 先按「在线/离线 × 有线/无线」切成连续段，**每段至少保留一个点**，
    /// 再在段内做桶平均。旧实现直接按全局桶投票，`在线 → 离线 → 在线` 的桶
    /// 会投出一个在线点，离线断点就这么消失（审查 P2-15）——而曲线正是靠
    /// `level: null` 断开的，丢掉断点等于把断链画成直线。
    ///
    /// 转折点优先于点数预算：状态段多于预算时宁可多几点，也不抹掉断点。
    pub fn downsample(points: Vec<Point>, max: usize) -> Vec<Point> {
        let n = points.len();
        if max == 0 || n <= max {
            return points;
        }
        let bucket = n.div_ceil(max).max(1);
        let mut out: Vec<Point> = Vec::with_capacity(max.min(n) + 16);
        let mut i = 0;
        while i < n {
            let state = (points[i].online, points[i].wired);
            let mut j = i + 1;
            while j < n && (points[j].online, points[j].wired) == state {
                j += 1;
            }
            let run = &points[i..j];
            // 段内按桶抽点；段比桶短时整段只出一个点
            let step = bucket.min(run.len());
            let mut k = 0;
            while k < run.len() {
                let end = (k + step).min(run.len());
                out.push(aggregate(&run[k..end]));
                k = end;
            }
            i = j;
        }
        out
    }

    /// 最近 24h 的内存数据。
    pub fn ring(&self) -> &VecDeque<Point> {
        &self.ring
    }

    /// 从磁盘读指定区间（用于超过 24h 的查询）。
    pub fn load_range(
        cfg: &Config,
        from: DateTime<Local>,
        to: DateTime<Local>,
    ) -> Vec<Point> {
        let mut out = Vec::new();
        let mut day: NaiveDate = from.date_naive();
        let last = to.date_naive();

        while day <= last {
            let path = cfg.history_path(&day.format("%Y-%m-%d").to_string());
            for row in util::read_rows(&path) {
                if row.len() < 6 {
                    continue;
                }
                let Ok(ts) = row[1].parse::<i64>() else {
                    continue;
                };
                if ts < from.timestamp() || ts > to.timestamp() {
                    continue;
                }
                let Some(at) = DateTime::from_timestamp(ts, 0).map(|t| t.with_timezone(&Local))
                else {
                    continue;
                };
                out.push(Point {
                    at,
                    level: row[2].parse::<u8>().ok(),
                    wired: row[3] == "1",
                    online: row[4] == "online",
                    read_ms: row[5].parse::<u32>().unwrap_or(0),
                });
            }
            day = match day.succ_opt() {
                Some(d) => d,
                None => break,
            };
        }

        out.sort_by_key(|p| p.at);
        out
    }

    /// 清理按天文件：不再按天数，而是按数据目录总量（MB）。
    ///
    /// 从最旧的 `history-*.csv` / `events-*.csv` 开始删，直到回落到上限以内；
    /// 最近 7 天永远保留，避免一次异常写入把当天数据也清掉。
    /// `sessions.csv` / `cycles.csv` 这些累积文件不参与，删了会丢历史。
    pub fn purge(cfg: &Config) {
        let Ok(entries) = std::fs::read_dir(&cfg.data_dir) else {
            return;
        };

        let mut files: Vec<(NaiveDate, std::path::PathBuf, u64)> = Vec::new();
        let mut total = 0u64;

        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let size = meta.len();
            total += size;

            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(rest) = name
                .strip_prefix("history-")
                .or_else(|| name.strip_prefix("events-"))
            else {
                continue;
            };
            let Some(date_str) = rest.strip_suffix(".csv") else {
                continue;
            };
            if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                files.push((date, path, size));
            }
        }

        let limit = cfg.data_max_mb * 1024 * 1024;
        if total <= limit {
            return;
        }

        // 按日期升序，先删最旧的
        files.sort_by_key(|(d, _, _)| *d);
        let keep_from = Local::now().date_naive() - ChronoDuration::days(7);
        let mut now_total = total;

        for (date, path, size) in files {
            if now_total <= limit {
                break;
            }
            if date >= keep_from {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                now_total = now_total.saturating_sub(size);
            }
        }
    }
}

/// 一段状态相同的点 → 一个代表点：时间取末点、电量取均值、状态沿用段内状态。
fn aggregate(c: &[Point]) -> Point {
    let levels: Vec<u32> = c.iter().filter_map(|p| p.level).map(|v| v as u32).collect();
    let online = c.first().map(|p| p.online).unwrap_or(false);
    // 离线段不给电量值：否则零星读数会被连成一条"其实一直在用"的假曲线
    let level = if online && !levels.is_empty() {
        Some((levels.iter().sum::<u32>() / levels.len() as u32) as u8)
    } else {
        None
    };
    Point {
        at: c.last().map(|p| p.at).expect("段非空"),
        level,
        wired: c.first().map(|p| p.wired).unwrap_or(false),
        online,
        read_ms: c.iter().map(|p| p.read_ms).sum::<u32>() / c.len().max(1) as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone};

    fn cfg(name: &str) -> Config {
        let mut c = Config::default();
        c.data_dir =
            std::env::temp_dir().join(format!("hidread-history-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&c.data_dir);
        std::fs::create_dir_all(&c.data_dir).unwrap();
        c
    }

    fn t(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 29, h, m, 0).unwrap()
    }

    fn point(at: DateTime<Local>, level: u8, wired: bool) -> Point {
        Point {
            at,
            level: Some(level),
            wired,
            online: true,
            read_ms: 2,
        }
    }

    #[test]
    fn wired_toggle_is_persisted_even_if_level_steady() {
        let c = cfg("wired-toggle");
        let mut h = History::new();

        assert!(h.record(&c, point(t(12, 16), 100, true), false).unwrap());
        // 拔线瞬间：电量和链路都没变，只有 wired 翻转，也必须落盘
        assert!(
            h.record(&c, point(t(12, 21), 100, false), false).unwrap(),
            "插拔状态变化不能因为电量和链路没变就被丢掉"
        );

        let rows = util::read_rows(&c.history_path("2026-11-29"));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][3], "0", "最后一行应已翻成无线");
    }

    #[test]
    fn steady_state_still_skips() {
        let c = cfg("steady");
        let mut h = History::new();

        assert!(h.record(&c, point(t(12, 0), 80, false), false).unwrap());
        // 10 秒后同值同态，基线也没到：不该写
        assert!(!h
            .record(
                &c,
                point(t(12, 0) + ChronoDuration::seconds(10), 80, false),
                false
            )
            .unwrap());
    }

    /// 审查 P2-15：长跨度降采样不能把"在线 → 离线 → 在线"的断点投票抹掉。
    #[test]
    fn downsample_keeps_short_offline_gap() {
        let base = t(12, 0);
        let mut pts: Vec<Point> = Vec::new();
        for i in 0..200 {
            pts.push(point(base + ChronoDuration::seconds(i * 60), 90, false));
        }
        // 单个离线点夹在中间：桶投票会把它吃掉
        pts.push(Point {
            at: base + ChronoDuration::seconds(200 * 60),
            level: None,
            wired: false,
            online: false,
            read_ms: 0,
        });
        for i in 0..400 {
            pts.push(point(
                base + ChronoDuration::seconds((201 + i) * 60),
                90,
                false,
            ));
        }

        let out = History::downsample(pts, 20);
        assert!(
            out.iter().any(|p| p.level.is_none()),
            "离线断点必须保留，否则曲线会把断链画成直线"
        );
        assert!(out.len() >= 3, "三段状态至少各出一个点");
        assert!(out.len() <= 40, "仍应显著压缩（实际 {} 点）", out.len());
    }

    /// 插拔转折同样要留：有线/无线混在一段里会被画成一条线。
    #[test]
    fn downsample_keeps_wired_transition() {
        let base = t(12, 0);
        let mut pts: Vec<Point> = Vec::new();
        for i in 0..300 {
            pts.push(point(base + ChronoDuration::seconds(i * 60), 60, i > 150));
        }
        let out = History::downsample(pts, 10);
        assert!(out.iter().any(|p| p.wired));
        assert!(out.iter().any(|p| !p.wired));
    }
}
