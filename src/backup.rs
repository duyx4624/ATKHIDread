//! 只在采样线程两拍之间运行。核心快照按周轮换，已结束的采样日按月分目录保存。
use std::fs;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use chrono::{Datelike, Months, NaiveDate};

use crate::config::Config;
use crate::util;

const KEEP_WEEKS: usize = 6;
const MARKER: &str = ".hidread-backup";

fn owned(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && fs::read(dir.join(MARKER)).is_ok_and(|v| v == b"hidread-v1")
}
const LEDGERS: [&str; 4] = [
    "cycles.csv", "sessions.csv", "cycle-state.json", "session-state.json",
];

pub fn run(cfg: &Config, settings: &Config, today: NaiveDate) -> Result<NaiveDate> {
    let root = cfg.data_dir.join("backups");
    fs::create_dir_all(&root)?;
    let latest = weekly(&root, &cfg.data_dir, settings, today).context("备份账本")?;
    archive(&root, cfg, today).context("归档采样记录")?;
    Ok(latest)
}

fn weekly(root: &Path, data: &Path, settings: &Config, today: NaiveDate) -> Result<NaiveDate> {
    let mut weeks = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(date) = name.to_str().and_then(|s| s.strip_prefix("weekly-"))
            .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()) else {
            continue;
        };
        if date <= today && owned(&entry.path()) {
            weeks.push((date, entry.path()));
        }
    }
    weeks.sort_by_key(|w| w.0);
    if weeks.last().is_none_or(|(day, _)| (today - *day).num_days() >= 7) {
        let dest = root.join(format!("weekly-{today}"));
        let stage = root.join(".weekly.tmp");
        // 同一实例串行写，重试只清除上次未完成的已知文件。
        if stage.try_exists()? {
            ensure!(owned(&stage), "备份临时目录已被占用");
            remove_week(&stage)?;
        }
        ensure!(!dest.try_exists()?, "备份目录已被占用：{}", dest.display());
        fs::create_dir(&stage)?;
        fs::write(stage.join(MARKER), b"hidread-v1")?;
        for name in LEDGERS {
            let src = data.join(name);
            if src.try_exists()? {
                fs::copy(&src, stage.join(name)).with_context(|| format!("复制 {name}"))?;
            }
        }
        // 沿用设置页读到的配置，保留相对目录，忽略临时 CLI 覆盖。
        util::write_json_atomic(&stage.join("config.json"), &settings.to_json())?;
        fs::rename(&stage, &dest)?;
        weeks.push((today, dest));
    }
    for (_, dir) in weeks.iter().rev().skip(KEEP_WEEKS) {
        remove_week(dir)?;
    }
    Ok(weeks.last().unwrap().0)
}

fn remove_week(dir: &Path) -> Result<()> {
    for name in LEDGERS.into_iter().chain(["config.json", "config.json.tmp", MARKER]) {
        let path = dir.join(name);
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
    }
    // 不递归删除，用户放进备份目录的额外文件必须保留。
    fs::remove_dir(dir)?;
    Ok(())
}

fn history_date(path: &Path) -> Option<NaiveDate> {
    let name = path.file_name()?.to_str()?;
    let date = name.strip_prefix("history-")?.strip_suffix(".csv")?;
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

pub(crate) fn first_archive_day(today: NaiveDate) -> NaiveDate {
    today.with_day(1).unwrap() - Months::new(11)
}

fn archive(root: &Path, cfg: &Config, today: NaiveDate) -> Result<()> {
    let first = first_archive_day(today);
    for (day, src) in crate::history::record_files(cfg)? {
        if day < first || day >= today || src.path() != cfg.history_path(day) {
            continue;
        }
        let dir = root.join(format!("monthly-{}", day.format("%Y-%m")));
        let dest = dir.join(src.file_name());
        if !dir.try_exists()? {
            fs::create_dir(&dir)?;
            fs::write(dir.join(MARKER), b"hidread-v1")?;
        }
        ensure!(owned(&dir),
                "归档目录已被占用：{}", dir.display());
        if dest.try_exists()? {
            ensure!(dest.is_file(), "备份目标不是文件：{}", dest.display());
            continue;
        }
        let tmp = dest.with_extension("csv.tmp");
        fs::copy(src.path(), &tmp)?;
        fs::rename(tmp, dest)?;
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let dir = entry.path();
        let name = entry.file_name();
        let Some(month) = name.to_str().and_then(|s| s.strip_prefix("monthly-")) else {
            continue;
        };
        let Ok(day) = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d") else {
            continue;
        };
        if day >= first || !owned(&dir) { continue; }
        for file in fs::read_dir(&dir)? {
            let file = file?;
            if file.file_type()?.is_file()
                && history_date(&file.path()).is_some_and(|d| d.with_day(1) == Some(day))
            {
                fs::remove_file(file.path())?;
            }
        }
        fs::remove_file(dir.join(MARKER))?;
        fs::remove_dir(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Days;

    fn fixture(name: &str) -> (Config, NaiveDate) {
        let mut cfg = Config::default();
        cfg.data_dir = std::env::temp_dir().join(format!(
            "hidread-backup-{}-{name}-{}", std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&cfg.data_dir).unwrap();
        (cfg, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap())
    }

    #[test]
    fn weekly_snapshot_is_stable_and_rotates() {
        let (cfg, today) = fixture("weekly");
        let settings = Config::default();
        for name in LEDGERS {
            fs::write(cfg.data_dir.join(name), name).unwrap();
        }
        let root = cfg.data_dir.join("backups");
        let first = root.join("weekly-2026-01-01");
        let foreign = root.join("weekly-2000-01-01");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("sessions.csv"), "other").unwrap();
        assert_eq!(run(&cfg, &settings, today).unwrap(), today);
        fs::write(cfg.sessions_path(), "updated").unwrap();
        assert_eq!(run(&cfg, &settings, today + Days::new(6)).unwrap(), today);
        for name in LEDGERS {
            assert_eq!(fs::read_to_string(first.join(name)).unwrap(), name);
        }
        let saved: serde_json::Value = util::read_json_file(&first.join("config.json")).unwrap().unwrap();
        assert_eq!(saved, settings.to_json());
        for n in 1..=6 {
            let date = today + Days::new(n * 7);
            assert_eq!(run(&cfg, &settings, date).unwrap(), date);
        }
        assert!(!first.exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 7);
        assert_eq!(fs::read_to_string(foreign.join("sessions.csv")).unwrap(), "other");
        fs::remove_dir_all(cfg.data_dir).unwrap();
    }

    #[test]
    fn failed_copy_can_retry_without_losing_previous_snapshot() {
        let (cfg, today) = fixture("retry");
        fs::write(cfg.sessions_path(), "previous").unwrap();
        run(&cfg, &cfg, today).unwrap();
        fs::create_dir(cfg.cycle_state_path()).unwrap();
        let next = today + Days::new(8);
        assert!(run(&cfg, &cfg, next).is_err());
        let root = cfg.data_dir.join("backups");
        assert!(!root.join("weekly-2026-01-09").exists());
        assert_eq!(fs::read_to_string(root.join("weekly-2026-01-01/sessions.csv")).unwrap(), "previous");
        fs::remove_dir(cfg.cycle_state_path()).unwrap();
        assert_eq!(run(&cfg, &cfg, next).unwrap(), next);
        assert!(!root.join(".weekly.tmp").exists());
        fs::remove_dir_all(cfg.data_dir).unwrap();
    }

    #[test]
    fn archives_only_closed_days_and_rotates_by_calendar_month() {
        let (cfg, today) = fixture("history");
        for d in ["2025-02-28", "2025-12-31", "2026-01-01"] {
            let path = cfg.history_path(d.parse().unwrap());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "first").unwrap();
        }
        run(&cfg, &cfg, today).unwrap();
        let root = cfg.data_dir.join("backups");
        assert!(root.join("monthly-2025-02/history-2025-02-28.csv").exists());
        assert!(!root.join("monthly-2026-01").exists());
        fs::write(cfg.history_path("2026-01-01".parse().unwrap()), "complete").unwrap();
        fs::remove_file(cfg.history_path("2025-12-31".parse().unwrap())).unwrap();
        run(&cfg, &cfg, today + Months::new(1)).unwrap();
        assert!(!root.join("monthly-2025-02").exists());
        assert!(root.join("monthly-2025-12/history-2025-12-31.csv").exists());
        assert_eq!(fs::read_to_string(root.join("monthly-2026-01/history-2026-01-01.csv")).unwrap(), "complete");
        fs::remove_dir_all(cfg.data_dir).unwrap();
    }
}
