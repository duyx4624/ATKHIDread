//! 时间、时长与 CSV 的小工具。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Local, SecondsFormat};
use anyhow::{Context, Result};

pub fn rfc3339(t: DateTime<Local>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub fn unix(t: DateTime<Local>) -> i64 {
    t.timestamp()
}

/// 人读时长：`6d17h` / `3h07m` / `12m` / `45s`
pub fn dur_text(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86_400 {
        format!("{}d{:02}h", s / 86_400, (s % 86_400) / 3600)
    } else if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

/// 小时口径：**不换算成天**，`50h51m` / `7h` / `43m`。
///
/// 给"在线时长"这类几十小时的量用：`2d02h` 要先在脑子里除一次 24，
/// 而 `50h51m` 直接就是一个可比的数字。
pub fn hours_text(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3600 {
        return dur_text(s);
    }
    let h = s / 3600;
    let m = (s % 3600) / 60;
    if m == 0 {
        format!("{h}h")
    } else {
        format!("{h}h{m:02}m")
    }
}

/// 读一个 JSON 文件，容忍 UTF-8 BOM。
///
/// Windows PowerShell 5.1 的 `Set-Content -Encoding UTF8` 会写 BOM，
/// 而 `serde_json::from_str` 遇到 BOM 直接报错——旧实现于是把整份状态快照
/// 静默忽略，进行中的周期/会话凭空消失（审查 P1-05）。
pub fn read_json_file(path: &Path) -> Option<serde_json::Value> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<serde_json::Value>(text).ok()
}

/// 追加一行到 CSV，顺带确保父目录存在。
pub fn append_line(path: &Path, line: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// 查询时跳过空行，表头由调用方处理。
pub fn read_rows(path: &Path) -> Vec<Vec<String>> {
    try_read_rows(path).unwrap_or_else(|e| {
        eprintln!("{e:#}");
        Vec::new()
    })
}

/// 启动对账只能把不存在的账本视为空。拒绝访问、编码错误等必须中止恢复。
pub fn try_read_rows(path: &Path) -> Result<Vec<Vec<String>>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("读取账本失败：{}", path.display())),
    };
    Ok(text.trim_start_matches('\u{feff}').lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split(',').map(|c| c.trim().to_string()).collect())
        .collect())
}

/// 写 JSON 状态文件（先写 .tmp 再替换）。
pub fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    // Rust 的 fs::rename 在 Windows 上走 MoveFileExW(MOVEFILE_REPLACE_EXISTING)，
    // 可以直接覆盖已存在的文件；先删旧文件只会在替换前制造一个"文件不存在"的窗口。
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_json_file_tolerates_bom() {
        let dir = std::env::temp_dir().join(format!("hidread-util-bom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // PowerShell 5.1 的 Set-Content -Encoding UTF8 就是这么写的
        let p = dir.join("state.json");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(br#"{"id":7,"start_unix":100}"#);
        std::fs::write(&p, bytes).unwrap();

        let v = read_json_file(&p).expect("带 BOM 的 JSON 不应被整份忽略");
        assert_eq!(v["id"], 7);
        assert!(read_json_file(&dir.join("missing.json")).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_json_atomic_replaces_existing() {
        let dir = std::env::temp_dir().join(format!("hidread-util-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("state.json");

        write_json_atomic(&p, &serde_json::json!({"n": 1})).unwrap();
        write_json_atomic(&p, &serde_json::json!({"n": 2})).unwrap();

        let text = std::fs::read_to_string(&p).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["n"], 2, "后写的快照应覆盖旧文件");
        assert!(
            !p.with_extension("json.tmp").exists(),
            "临时文件不应残留"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
