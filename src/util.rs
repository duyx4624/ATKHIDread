//! 时间、时长与 CSV 的小工具。

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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

/// 仅文件不存在时返回 None。兼容 Windows PowerShell 写入的 UTF-8 BOM。
pub fn read_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("读取状态失败：{}", path.display())),
    };
    let json = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    // serde 也能从位置数组构造结构体，快照只接受具名字段。
    anyhow::ensure!(json.trim_ascii_start().starts_with(b"{"),
        "状态文件损坏，预期 JSON 对象：{}", path.display());
    serde_json::from_slice(json)
        .map(Some)
        .with_context(|| format!("状态文件损坏：{}", path.display()))
}

/// 对账与查询使用相同的记录校验。无法确认完整性时保留原件，停止恢复。
pub fn ledger_ids(path: &Path, header: &str, valid: impl Fn(&[String]) -> bool)
    -> Result<(u64, std::collections::HashSet<u64>)>
{
    let mut ids = std::collections::HashSet::new();
    let mut max = 0;
    for (i, row) in try_read_rows(path)?.iter().enumerate() {
        anyhow::ensure!(valid(row), "账本记录不完整或损坏：{}，第 {} 条", path.display(), i + 1);
        if row[0] != header {
            let id = row[0].parse::<u64>()?;
            ids.insert(id);
            max = max.max(id);
        }
    }
    Ok((max.checked_add(1).context("账本 ID 已用尽")?, ids))
}

/// 仅累积账本需要检查尾行。正常追加只读末字节；缺换行时才核对末行，
/// 避免失败重试把半行拼到新记录前，或把已写完正文的同一行再写一次。
pub fn append_record(path: &Path, line: &str, valid: fn(&[String]) -> bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).read(true).append(true).open(path)
        .with_context(|| format!("打开账本失败：{}", path.display()))?;
    if f.metadata()?.len() > 0 {
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            let text = fs::read_to_string(path)?;
            let tail = text.trim_start_matches('\u{feff}').lines().last().unwrap_or("").trim();
            if !tail.is_empty() {
                let fields = split_row(tail);
                anyhow::ensure!(valid(&fields),
                    "账本尾行不完整：{}", path.display());
            }
            f.write_all(b"\n")?;
            if tail == line {
                return Ok(());
            }
        }
    }
    writeln!(f, "{line}").with_context(|| format!("追加账本失败：{}", path.display()))
}

fn split_row(line: &str) -> Vec<String> {
    line.split(',').map(|c| c.trim().to_string()).collect()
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
        .map(split_row)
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

        let v: serde_json::Value = read_json_file(&p).unwrap().unwrap();
        assert_eq!(v["id"], 7);
        assert!(read_json_file::<serde_json::Value>(&dir.join("missing.json")).unwrap().is_none());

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
