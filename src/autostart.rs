//! 开机自启：写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。
//!
//! 只动当前用户、只写一个值，不需要管理员权限，也不需要计划任务。
//!
//! 注册的命令**不再带** `--data-dir`：数据目录由 exe 同级的 `config.json` 决定
//! （相对路径也按 exe 目录解析），网页上改了数据目录，下次开机就跟着生效。
//! 旧版把绝对路径钉在注册表里，命令行优先级又高于配置文件，于是"网页改目录"
//! 对自启实例永远不生效（审查 P2-07）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_EXPAND_SZ, REG_VALUE_TYPE,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "hidread";

/// 期望写入的命令行（纯计算，不碰注册表）。
///
/// 不带 `--data-dir`：数据目录由 exe 同级的 `config.json` 决定，
/// 这样设置页改了数据目录，自启实例也用的是新目录。
pub fn command() -> Result<String> {
    let exe = std::env::current_exe().context("取可执行文件路径失败")?;
    let exe = strip_extended(exe);
    Ok(format!("\"{}\" serve --autostart", exe.display()))
}

/// 写入自启项，返回实际注册的命令行。
pub fn install() -> Result<String> {
    let cmd = command()?;
    set_value(&cmd)?;
    Ok(cmd)
}

/// 把旧版"钉了 --data-dir"的自启命令迁移成新格式。
///
/// `default_dir` 必须是**去掉命令行覆盖之后**程序会用的数据目录
/// （即 `Config::load(&[])` 的解析结果），不是当前实例实际在用的目录：
/// 当前实例可能正是靠 `--data-dir` 指到别处的，把命令里的 `--data-dir` 摘掉后
/// 它会改读 config.json，目录就变了（审查 P2-07 第二轮）。
///
/// 只有两者一致才迁移；不一致说明这条旧命令是"刻意钉住当前目录"，
/// 保持原样反而更安全——下次在设置页保存配置时会按新格式重写。
pub fn migrate_if_stale(default_dir: &Path) -> Result<bool> {
    let Some(cmd) = status()? else {
        return Ok(false);
    };
    let Some(pinned) = parse_data_dir_arg(&cmd) else {
        return Ok(false);
    };
    let pinned = std::path::absolute(&pinned).unwrap_or(pinned);
    let fallback =
        std::path::absolute(default_dir).unwrap_or_else(|_| default_dir.to_path_buf());
    if !same_path(&pinned, &fallback) {
        return Ok(false);
    }
    install()?;
    Ok(true)
}

/// 从命令行里抠出 `--data-dir` 的取值（支持带引号与不带引号两种写法）。
fn parse_data_dir_arg(cmd: &str) -> Option<PathBuf> {
    let idx = cmd.find("--data-dir")?;
    let rest = cmd[idx + "--data-dir".len()..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        return Some(PathBuf::from(&stripped[..end]));
    }
    let end = rest
        .find(char::is_whitespace)
        .unwrap_or_else(|| rest.len());
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(&rest[..end]))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .map(|x| strip_extended(x))
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// 只有键或值确实不存在才算未安装。权限不足等错误必须由调用方处理。
fn registry_found(code: WIN32_ERROR, action: &'static str) -> Result<bool> {
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    code.ok().context(action)?;
    Ok(true)
}

/// 删除自启项；原本不存在时返回 `false`。
pub fn uninstall() -> Result<bool> {
    let sub = wide(RUN_KEY);
    let name = wide(VALUE_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        let opened = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if !registry_found(opened, "打开 Run 注册表项以删除自启项失败")? {
            return Ok(false);
        }

        let res = RegDeleteValueW(hkey, PCWSTR(name.as_ptr()));
        let _ = RegCloseKey(hkey);

        registry_found(res, "删除自启项失败")
    }
}

/// 读取当前自启命令；未安装返回 `None`。
pub fn status() -> Result<Option<String>> {
    let sub = wide(RUN_KEY);
    let name = wide(VALUE_NAME);

    unsafe {
        let mut hkey = HKEY::default();
        let opened = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        );
        if !registry_found(opened, "打开 Run 注册表项以读取自启项失败")? {
            return Ok(None);
        }

        let mut kind = REG_VALUE_TYPE::default();
        let mut size = 0u32;
        let probe = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut size),
        );
        if probe.is_err() {
            let _ = RegCloseKey(hkey);
            registry_found(probe, "查询自启项长度失败")?;
            return Ok(None);
        }

        let mut buf = vec![0u8; size as usize];
        let read = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        );
        let _ = RegCloseKey(hkey);
        if !registry_found(read, "读取自启项失败")? {
            return Ok(None);
        }
        if !matches!(kind, REG_SZ | REG_EXPAND_SZ) || size % 2 != 0 {
            anyhow::bail!("自启项不是有效的注册表字符串");
        }
        let wide_str: Vec<u16> = buf[..size as usize]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();

        Ok(Some(String::from_utf16(&wide_str).context("自启项包含无效 UTF-16")?))
    }
}

fn set_value(cmd: &str) -> Result<()> {
    let sub = wide(RUN_KEY);
    let name = wide(VALUE_NAME);
    let mut data: Vec<u8> = cmd
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|u| u.to_le_bytes())
        .collect();

    unsafe {
        let mut hkey = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()
        .context("打开/创建 Run 注册表项失败")?;

        let res = RegSetValueExW(hkey, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(&data));
        let _ = RegCloseKey(hkey);
        data.clear();
        res.ok().context("写入 Run 值失败")?;
        Ok(())
    }
}

/// 去掉 canonicalize 带来的 `\\?\` 前缀，注册表里更好看（CreateProcess 两种都认）。
fn strip_extended(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_MORE_DATA, ERROR_SUCCESS};

    #[test]
    fn only_missing_registry_entries_mean_not_installed() {
        assert!(registry_found(ERROR_SUCCESS, "test").unwrap());
        assert!(!registry_found(ERROR_FILE_NOT_FOUND, "test").unwrap());
        for code in [ERROR_ACCESS_DENIED, ERROR_MORE_DATA] {
            let err = registry_found(code, "读取自启项失败").unwrap_err();
            assert!(format!("{err:#}").contains("读取自启项失败"));
        }
    }
}
