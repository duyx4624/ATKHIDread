//! 历史采样：内存环形缓冲（24h）+ 按天 CSV 落盘。

use std::collections::{BTreeSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use serde_json::{json, Value};
use crate::session::{business_day_start, business_today};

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

        let date = p.at.date_naive();
        let line = format!(
            "{},{},{},{},{},{}",
            util::rfc3339(p.at),
            util::unix(p.at),
            p.level.map(|v| v.to_string()).unwrap_or_default(),
            if p.wired { 1 } else { 0 },
            if p.online { "online" } else { "offline" },
            p.read_ms
        );
        util::append_line(&cfg.history_path(date), &line)?;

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

    /// 每个状态段保留首尾和桶内峰谷，离线断点及短暂插线不受点数预算影响。
    pub fn downsample(points: Vec<Point>, max: usize) -> Vec<Point> {
        let n = points.len();
        if max == 0 || n <= max {
            return points;
        }
        let bucket = n.div_ceil(max) * 2;
        let mut out: Vec<Point> = Vec::with_capacity(max.min(n) + 16);
        let mut i = 0;
        while i < n {
            let state = (points[i].online, points[i].wired);
            let mut j = i + 1;
            while j < n && (points[j].online, points[j].wired) == state {
                j += 1;
            }
            let run = &points[i..j];
            let mut keep = vec![0, run.len() - 1];
            for (k, chunk) in run.chunks(bucket).enumerate() {
                let offset = k * bucket;
                let mut lo = 0;
                let mut hi = 0;
                for (idx, p) in chunk.iter().enumerate() {
                    if p.level < chunk[lo].level { lo = idx; }
                    if p.level > chunk[hi].level { hi = idx; }
                }
                keep.extend([offset + lo, offset + hi]);
            }
            keep.sort_unstable();
            keep.dedup();
            out.extend(keep.into_iter().map(|idx| run[idx].clone()));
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
        read_range(cfg, from, to, None)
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

        let mut total: u64 = entries.flatten().filter_map(|e| e.metadata().ok())
            .filter(|m| m.is_file()).map(|m| m.len()).sum();
        let Ok(records) = record_files(cfg) else { return };
        let mut files = Vec::new();
        for (date, entry) in records {
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    eprintln!("无法读取日文件大小，跳过清理 {}：{e}", entry.path().display());
                    continue;
                }
            };
            total += meta.len();
            files.push((date, entry.path(), meta.len()));
        }

        let limit = cfg.data_max_mb * 1024 * 1024;
        if total <= limit {
            return;
        }

        // 按日期升序，先删最旧的
        files.sort_by_key(|(d, _, _)| *d);
        let today = Local::now().date_naive();
        let keep_from = today - ChronoDuration::days(7);
        let archive_from = crate::backup::first_archive_day(today);
        let mut now_total = total;

        for (date, path, size) in files {
            if now_total <= limit {
                break;
            }
            if date >= keep_from {
                break;
            }
            // 只在即将清理仍应有月归档的采样时比对，避免覆盖任一版本。
            if date >= archive_from && path == cfg.history_path(date) {
                let archived = archived_history_path(cfg, date);
                if let Err(e) = verify_archive(&path, &archived) {
                    eprintln!(
                        "保留采样 {}，无法确认月归档 {}：{e:#}",
                        path.display(), archived.display()
                    );
                    continue;
                }
            }
            if std::fs::remove_file(&path).is_ok() {
                now_total = now_total.saturating_sub(size);
            }
        }
    }
}

fn verify_archive(src: &Path, archived: &Path) -> Result<()> {
    anyhow::ensure!(archived.symlink_metadata()?.is_file(), "归档不是普通文件");
    let mut original = std::fs::File::open(src)?;
    let mut copy = std::fs::File::open(archived)?;
    anyhow::ensure!(original.metadata()?.len() == copy.metadata()?.len(), "文件长度不同");
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    loop {
        let n = original.read(&mut a)?;
        if n == 0 {
            break;
        }
        copy.read_exact(&mut b[..n])?;
        anyhow::ensure!(a[..n] == b[..n], "文件内容不同");
    }
    Ok(())
}

/// 每日统计在一次查询内复用重叠的自然日文件。单次曲线和 CSV 查询逐日读取。
pub type DayCache = std::collections::BTreeMap<NaiveDate, Vec<Point>>;

pub fn read_range(
    cfg: &Config, from: DateTime<Local>, to: DateTime<Local>, mut cache: Option<&mut DayCache>,
) -> Vec<Point> {
    let mut out = Vec::new();
    let first = from.date_naive();
    let last = to.date_naive();
    if let Some(days) = &mut cache {
        days.retain(|date, _| *date >= first && *date <= last);
    }
    let range = from.timestamp()..=to.timestamp();
    for day in first.iter_days().take_while(|d| *d <= last) {
        if let Some(days) = &mut cache {
            let points = days.entry(day).or_insert_with(|| read_day(cfg, day));
            out.extend(points.iter().filter(|p| range.contains(&p.at.timestamp())).cloned());
        } else {
            out.extend(read_day(cfg, day).into_iter().filter(|p| range.contains(&p.at.timestamp())));
        }
    }
    out.sort_by_key(|p| p.at);
    out
}

pub fn history_csv(cfg: &Config, days: i64) -> impl Iterator<Item = String> {
    let now = Local::now();
    let from = now - chrono::Duration::days(days);
    let points = History::load_range(cfg, from, now);

    let header = String::from("ts,ts_unix,level,wired,link,read_ms\n");
    std::iter::once(header).chain(points.into_iter().map(|p| {
        format!(
            "{},{},{},{},{},{}\n",
            util::rfc3339(p.at),
            util::unix(p.at),
            p.level.map(|v| v.to_string()).unwrap_or_default(),
            if p.wired { 1 } else { 0 },
            if p.online { "online" } else { "offline" },
            p.read_ms
        )
    }))
}

fn read_day(cfg: &Config, day: NaiveDate) -> Vec<Point> {
    let mut points: Vec<_> = util::read_rows(&history_file(cfg, day)).into_iter()
        .filter_map(|row| {
            if row.len() < 6 { return None; }
            let ts = row[1].parse().ok()?;
            let at = DateTime::from_timestamp(ts, 0)?.with_timezone(&Local);
            Some(Point {
                at,
                level: row[2].parse::<u8>().ok().filter(|v| *v <= 100),
                wired: row[3] == "1",
                online: row[4] == "online",
                read_ms: row[5].parse().unwrap_or(0),
            })
        }).collect();
    points.sort_by_key(|p| p.at);
    points
}

/// 主文件缺失时才取月归档，避免将同一天的备份重复计入。
fn history_file(cfg: &Config, day: NaiveDate) -> PathBuf {
    let live = cfg.history_path(day);
    if live.try_exists().unwrap_or(true) {
        return live;
    }
    archived_history_path(cfg, day)
}

fn archived_history_path(cfg: &Config, day: NaiveDate) -> PathBuf {
    cfg.data_dir.join("backups").join(format!("monthly-{}", day.format("%Y-%m")))
        .join(format!("history-{day}.csv"))
}

/// 只枚举 records/YYYY/MM 下日期与路径一致的日文件，避免误清理用户文件。
pub(crate) fn record_files(cfg: &Config) -> std::io::Result<Vec<(NaiveDate, std::fs::DirEntry)>> {
    let root = cfg.data_dir.join("records");
    let mut files = Vec::new();
    if !root.try_exists()? {
        return Ok(files);
    }
    if !root.symlink_metadata()?.is_dir() {
        return Err(std::io::Error::other("records 必须是普通目录"));
    }
    let mut dirs = vec![root];
    for width in [4, 2] {
        let mut next = Vec::new();
        for dir in dirs {
            for item in std::fs::read_dir(dir)? {
                let entry = item?;
                let name = entry.file_name();
                let bytes = name.as_encoded_bytes();
                if bytes.len() == width && bytes.iter().all(u8::is_ascii_digit)
                    && entry.file_type()?.is_dir()
                {
                    next.push(entry.path());
                }
            }
        }
        dirs = next;
    }
    for dir in dirs {
        for item in std::fs::read_dir(dir)? {
            let entry = item?;
            let name = entry.file_name();
            let Some((kind, date)) = name.to_str().and_then(|n| n.strip_suffix(".csv"))
                .and_then(|n| n.split_once('-')) else { continue };
            let Ok(day) = date.parse::<NaiveDate>() else { continue };
            let expected = match kind {
                "history" => cfg.history_path(day),
                "events" => cfg.events_path(day),
                _ => continue,
            };
            if entry.path() == expected && entry.file_type()?.is_file() {
                files.push((day, entry));
            }
        }
    }
    Ok(files)
}

fn recorded_dates(cfg: &Config) -> Result<BTreeSet<NaiveDate>> {
    let mut dates = BTreeSet::new();
    for (day, entry) in record_files(cfg)? {
        if entry.path() == cfg.history_path(day) {
            dates.insert(day);
        }
    }
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(cfg.data_dir.join("backups")) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("monthly-") {
                dirs.push(e.path());
            }
        }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for e in entries.flatten() {
            if let Ok(d) = NaiveDate::parse_from_str(&e.file_name().to_string_lossy(), "history-%Y-%m-%d.csv") {
                dates.insert(d);
            }
        }
    }
    Ok(dates)
}

#[derive(Default)]
struct DayLevels {
    min: u8,
    max: u8,
    last: u8,
    wired: bool,
    count: usize,
}

/// 日期参数为包含首尾的业务日。长窗口按文件读取，内存中只保留每日统计。
pub fn period(cfg: &Config, start: Option<NaiveDate>, end: NaiveDate, max: usize) -> Result<Value> {
    // 短窗口直接读取指定的日文件，单日详情不用扫描数年归档。
    let dates = match start {
        Some(d) if (end - d).num_days() < 90 => {
            (0..=(end - d).num_days() + 1).map(|i| d + ChronoDuration::days(i)).collect()
        }
        _ => recorded_dates(cfg)?,
    };
    let start = start.unwrap_or_else(|| {
        // 最早的采样若在凌晨，归入上一个业务日；空文件不决定图的起点。
        dates.iter().find_map(|&date| {
            read_day(cfg, date).first().map(|p| business_today(p.at))
        }).unwrap_or(end).min(end)
    });
    anyhow::ensure!(start <= end, "起始日期不能晚于结束日期");
    let boundary = |d| business_day_start(d).ok_or_else(|| anyhow::anyhow!("业务日无效"));
    let from = boundary(start)?;
    let next = end.succ_opt().ok_or_else(|| anyhow::anyhow!("日期越界"))?;
    let until = boundary(next)?;
    let daily = (end - start).num_days() >= 90;
    let dates = dates.range(start..=next).copied();
    let mut data = summarize(cfg, dates, from, until, max, daily);
    data["start"] = json!(start);
    data["end"] = json!(end);
    Ok(data)
}

/// 以账本中的秒级边界读取，不把下一周期的插线电压跳升计为放电终点。
pub fn cycle(cfg: &Config, id: u64, max: usize) -> Option<Value> {
    let row = util::read_rows(&cfg.cycles_path()).into_iter()
        .find(|r| crate::cycle::CycleStore::valid_row(r) && r[0].parse::<u64>().ok() == Some(id))?;
    let from = row[2].parse::<i64>().ok()?;
    let end = row[5].parse::<i64>().ok()?;
    if end <= from { return None; }
    let date = |ts| DateTime::from_timestamp(ts, 0).map(|t| t.with_timezone(&Local).date_naive());
    let first = date(from)?;
    let last = date(end)?;
    let dates = recorded_dates(cfg).ok()?;
    // 失联结束时 end 是最后一次成功观测，应保留该点。
    let until = if row[10] == "unknown_end" { end + 1 } else { end };
    let mut data = summarize(cfg, dates.range(first..=last).copied(), from, until, max, false);
    data["until_s"] = json!(end);
    Some(data)
}

fn summarize(
    cfg: &Config, dates: impl Iterator<Item = NaiveDate>, from: i64, until: i64,
    max: usize, daily: bool,
) -> Value {
    let mut points = Vec::new();
    let mut days = std::collections::BTreeMap::<NaiveDate, DayLevels>::new();
    let mut samples = 0usize;
    let mut low = None::<u8>;
    let mut high = None::<u8>;
    for date in dates {
        for p in read_day(cfg, date) {
            if !(from..until).contains(&p.at.timestamp()) { continue; }
            samples += 1;
            if let Some(v) = p.level {
                low = Some(low.unwrap_or(v).min(v));
                high = Some(high.unwrap_or(v).max(v));
                if daily {
                    let d = days.entry(business_today(p.at)).or_default();
                    d.min = if d.count == 0 { v } else { d.min.min(v) };
                    d.max = d.max.max(v);
                    d.last = v;
                    d.wired |= p.wired;
                    d.count += 1;
                }
            }
            if !daily { points.push(p); }
        }
    }
    let points = History::downsample(points, max);
    let summaries: Vec<_> = days.into_iter().map(|(date, d)| json!({
        "date": date, "min": d.min, "max": d.max, "last": d.last, "wired": d.wired,
    })).collect();
    json!({
        "from_s": from, "until_s": until,
        "daily": daily, "days": summaries, "samples": samples,
        "stats": { "min": low, "max": high },
        "points": points.iter().map(|p| json!({
            "t": p.at.timestamp(), "at": util::rfc3339(p.at), "level": p.level,
            "wired": p.wired, "link": if p.online { "online" } else { "offline" },
        })).collect::<Vec<_>>(),
    })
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
    fn purge_preserves_late_samples_without_overwriting_the_archive() {
        let mut c = cfg("late-samples");
        let today = Local::now().date_naive();
        let day = today - ChronoDuration::days(12);
        let src = c.history_path(day);
        util::append_line(&src, "initial").unwrap();
        crate::backup::run(&c, &c, today).unwrap();
        util::append_line(&src, "late").unwrap();
        crate::backup::run(&c, &c, today).unwrap();
        c.data_max_mb = 16;
        std::fs::File::create(c.sessions_path()).unwrap().set_len(16 * 1024 * 1024).unwrap();
        History::purge(&c);

        let archive = archived_history_path(&c, day);
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "initial\nlate\n");
        assert_eq!(std::fs::read_to_string(archive).unwrap(), "initial\n");
        std::fs::remove_dir_all(c.data_dir).unwrap();
    }

    #[test]
    fn purge_skips_unverified_days_but_continues_with_safe_files() {
        use std::os::windows::fs::OpenOptionsExt;
        use chrono::{Datelike, Months};
        let mut c = cfg("archive-check");
        c.data_max_mb = 0;
        let first = Local::now().date_naive().with_day(1).unwrap() - Months::new(11);
        let days = [-1, 0, 1, 2, 3, 4].map(|n| first + ChronoDuration::days(n));
        let [expired, missing, truncated, different, unreadable, identical] = days;
        let archive = |date| archived_history_path(&c, date);
        let bytes = vec![b'x'; 20_000];
        for date in days {
            let path = c.history_path(date);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &bytes).unwrap();
        }
        std::fs::create_dir_all(archive(missing).parent().unwrap()).unwrap();
        std::fs::write(archive(truncated), &bytes[..100]).unwrap();
        let mut altered = bytes.clone();
        altered[19_999] = b'y';
        std::fs::write(archive(different), &altered).unwrap();
        std::fs::write(archive(unreadable), &bytes).unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0)
            .open(archive(unreadable)).unwrap();
        std::fs::write(archive(identical), &bytes).unwrap();
        util::append_line(&c.events_path(identical), "event").unwrap();
        History::purge(&c);
        drop(lock);

        for date in [missing, truncated, different, unreadable] {
            assert_eq!(std::fs::read(c.history_path(date)).unwrap(), bytes);
        }
        assert!(!c.history_path(expired).exists());
        assert!(!c.history_path(identical).exists());
        assert!(!c.events_path(identical).exists());
        assert_eq!(std::fs::read(archive(different)).unwrap(), altered);
        assert_eq!(std::fs::read(archive(identical)).unwrap(), bytes);
        std::fs::remove_dir_all(c.data_dir).unwrap();
    }

    #[test]
    fn records_cross_year_and_purge_only_matching_daily_files() {
        let mut c = cfg("records");
        let mut h = History::new();
        for (year, month, day) in [(2023, 12, 31), (2024, 1, 1)] {
            let at = Local.with_ymd_and_hms(year, month, day, 12, 0, 0).unwrap();
            h.record(&c, point(at, 70, false), true).unwrap();
            util::append_line(&c.events_path(at.date_naive()), "event").unwrap();
        }
        let dec = c.data_dir.join("records/2023/12/history-2023-12-31.csv");
        let jan = c.data_dir.join("records/2024/01/events-2024-01-01.csv");
        assert!(dec.is_file() && jan.is_file());
        let flat = c.data_dir.join("history-2023-12-30.csv");
        let misplaced = jan.with_file_name("events-2023-12-31.csv");
        std::fs::copy(&dec, &flat).unwrap();
        std::fs::copy(&jan, &misplaced).unwrap();
        assert_eq!(record_files(&c).unwrap().len(), 4);
        assert_eq!(recorded_dates(&c).unwrap().len(), 2);
        assert_eq!(period(&c, None, t(9, 0).date_naive(), 100).unwrap()["samples"], 2);
        let recent = c.events_path(Local::now().date_naive());
        util::append_line(&recent, "new").unwrap();
        c.data_max_mb = 0;
        History::purge(&c);
        assert!(!dec.exists() && !jan.exists());
        assert!(flat.exists() && misplaced.exists() && recent.exists());
        std::fs::remove_dir_all(c.data_dir).unwrap();
    }

    #[test]
    fn cycle_curve_uses_exact_edges_and_archived_points() {
        let cfg = cfg("cycle-edges");
        let mut store = History::new();
        for (minute, level, wired) in [(1, 99, true), (2, 80, false), (3, 73, false), (4, 92, true)] {
            store.record(&cfg, point(t(9, minute), level, wired), true).unwrap();
        }
        let dir = cfg.data_dir.join("backups/monthly-2026-11");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::rename(cfg.history_path("2026-11-29".parse().unwrap()), dir.join("history-2026-11-29.csv")).unwrap();
        for (id, quality) in [(1, "partial"), (2, "unknown_end")] {
            util::append_line(&cfg.cycles_path(), &format!(
                "{id},x,{},80,x,{},73,120,0,0,{quality},test,60,discharge",
                t(9, 2).timestamp(), t(9, 4).timestamp()
            )).unwrap();
        }
        let h = cycle(&cfg, 1, 100).unwrap();
        assert_eq!(h["samples"], 2);
        assert_eq!(h["stats"]["max"], 80);
        assert_eq!(h["points"][1]["level"], 73);
        assert_eq!(cycle(&cfg, 2, 100).unwrap()["samples"], 3);
        assert!(cycle(&cfg, 3, 100).is_none());
    }

    #[test]
    fn archive_fallback_and_business_day_boundaries() {
        let c = cfg("archived");
        let mut h = History::new();
        for (at, level) in [(t(3, 59), 40), (t(4, 0), 30), (t(16, 0), 65)] {
            h.record(&c, point(at, level, level == 65), true).unwrap();
        }
        let path = c.history_path("2026-11-29".parse().unwrap());
        let dir = c.data_dir.join("backups/monthly-2026-11");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::rename(&path, dir.join("history-2026-11-29.csv")).unwrap();
        let today = t(4, 0).date_naive();
        let prev = today.pred_opt().unwrap();
        let old = period(&c, Some(prev), prev, 100).unwrap();
        assert_eq!(old["samples"], 1);
        assert_eq!(old["stats"]["min"], 40);
        let long = period(&c, None, today + ChronoDuration::days(370), 100).unwrap();
        assert_eq!(long["start"], "2026-11-28");
        assert_eq!(long["days"][1]["min"], 30);
        assert_eq!(long["days"][1]["max"], 65);
        assert_eq!(long["days"][1]["wired"], true);
        assert!(long["points"].as_array().unwrap().is_empty());
        h.record(&c, point(t(8, 0), 77, false), true).unwrap();
        let live = period(&c, Some(today), today, 100).unwrap();
        assert_eq!(live["samples"], 1);
        assert_eq!(live["points"][0]["level"], 77);
        assert!(period(&c, Some(today), prev, 100).is_err());
    }

    #[test]
    fn all_uses_first_observed_business_day_for_detail_cutoff() {
        let c = cfg("cutoff");
        let mut h = History::new();
        let first = t(12, 0).date_naive();
        h.record(&c, point(t(12, 0), 54, false), true).unwrap();
        let at_90 = period(&c, None, first + ChronoDuration::days(89), 100).unwrap();
        assert_eq!(at_90["start"], first.to_string());
        assert_eq!(at_90["daily"], false);
        assert_eq!(at_90["points"][0]["level"], 54);
        let at_91 = period(&c, None, first + ChronoDuration::days(90), 100).unwrap();
        assert_eq!(at_91["daily"], true);
        assert_eq!(at_91["days"][0]["last"], 54);
    }

    #[test]
    fn downsample_preserves_real_extrema_and_endpoints() {
        let mut points: Vec<_> = (0..100).map(|i| {
            point(t(4, 0) + ChronoDuration::minutes(i), 50, false)
        }).collect();
        points[24].level = Some(3);
        points[25].level = Some(98);
        let out = History::downsample(points, 5);
        assert!(out.iter().any(|p| p.level == Some(3)));
        assert!(out.iter().any(|p| p.level == Some(98)));
        assert_eq!(out.first().unwrap().at, t(4, 0));
        assert_eq!(out.last().unwrap().at, t(5, 39));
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

        let rows = util::read_rows(&c.history_path("2026-11-29".parse().unwrap()));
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
