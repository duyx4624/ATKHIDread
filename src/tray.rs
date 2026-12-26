//! 系统托盘：双击启动后不显示控制台，只在托盘留一个图标。
//!
//! Windows 上 `tray-icon` 依赖窗口消息循环，所以托盘必须建在主线程，
//! HTTP 服务与节拍线程各自跑在后台线程。

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, SW_SHOWNORMAL, WM_APP,
};

const REFRESH: u32 = WM_APP + 1;
const OFFLINE: &str = "hidread — 鼠标离线或尚未获取电量";

// 采样线程只通知，图标始终由消息循环所在的主线程更新。
pub fn refresh(thread: u32) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        let _ = PostThreadMessageW(thread, REFRESH, WPARAM(0), LPARAM(0));
    }
}

pub fn run(url: String, notify: bool, app: &crate::app::App) -> Result<()> {
    let menu = Menu::new();
    let open = MenuItem::new("打开设置页", true, None);
    let sep = PredefinedMenuItem::separator();
    let restart = MenuItem::new("重启服务", true, None);
    let quit = MenuItem::new("退出", true, None);
    menu.append_items(&[&open, &sep, &restart, &quit])
        .context("构建托盘菜单失败")?;

    let open_id = open.id().clone();
    let restart_id = restart.id().clone();
    let quit_id = quit.id().clone();

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false) // 左键留给双击打开页面，右键仍出菜单
        .with_tooltip(OFFLINE)
        .with_icon(battery_icon()?)
        .build()
        .context("创建托盘图标失败（explorer 未运行？）")?;

    let mut displayed = Some(None);
    let mut update = || {
        let current = app.tray_battery();
        if displayed != Some(current) {
            displayed = match show_battery(&tray, current) {
                Ok(()) => Some(current),
                Err(e) => {
                    eprintln!("更新托盘失败：{e:#}");
                    None
                }
            };
        }
    };
    update();

    // 双击图标直接打开设置页
    let url_open = url.clone();
    std::thread::spawn(move || {
        let rx = tray_icon::TrayIconEvent::receiver();
        while let Ok(ev) = rx.recv() {
            if matches!(ev, tray_icon::TrayIconEvent::DoubleClick { .. }) {
                open_url(&url_open);
            }
        }
    });

    // 只有手动双击启动才提示；开机自启靠 --autostart 跳过。
    // 必须在本线程创建（消息循环随后在下方启动），不能另开线程。
    if notify {
        crate::notice::toast("hidread 已启动", &format!("设置页 {url}"), 4);
    }

    // 菜单事件单独一个线程，避免阻塞消息循环
    let url_cl = url.clone();
    std::thread::spawn(move || {
        let rx = MenuEvent::receiver();
        while let Ok(ev) = rx.recv() {
            if ev.id == open_id {
                open_url(&url_cl);
            } else if ev.id == restart_id {
                if let Err(e) = crate::restart() {
                    eprintln!("手动重启失败：{e:#}");
                    crate::SHUTTING_DOWN
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
            } else if ev.id == quit_id {
                std::process::exit(0);
            }
        }
    });

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd.0.is_null() && msg.message == REFRESH {
                update();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn show_battery(tray: &tray_icon::TrayIcon, state: Option<(u8, bool)>) -> Result<()> {
    let (icon, tip) = match state {
        Some((level, wired)) => {
            let mode = if wired { "有线（读数可能偏高）" } else { "无线放电" };
            let icon = Icon::from_rgba(number_pixels(level, wired), 32, 32)?;
            (icon, format!("hidread — 鼠标电量 {level}% · {mode}"))
        }
        None => (battery_icon()?, OFFLINE.to_owned()),
    };
    tray.set_icon(Some(icon))?;
    tray.set_tooltip(Some(tip))?;
    Ok(())
}

fn color(level: u8, wired: bool) -> [u8; 4] {
    match (wired, level) {
        (true, _) => [85, 180, 255, 255],
        (_, 0..=20) => [255, 91, 91, 255],
        (_, 21..=40) => [255, 210, 55, 255],
        _ => [70, 224, 140, 255],
    }
}

// 按 16px 托盘网格绘制，放大两倍供高 DPI 使用。100 单独使用窄字形。
fn number_pixels(level: u8, wired: bool) -> Vec<u8> {
    const DIGITS: [[u8; 7]; 10] = [
        [14, 17, 17, 17, 17, 17, 14],
        [4, 12, 20, 4, 4, 4, 31],
        [14, 17, 1, 2, 4, 8, 31],
        [30, 1, 1, 14, 1, 1, 30],
        [2, 6, 10, 18, 31, 2, 2],
        [31, 16, 16, 30, 1, 1, 30],
        [14, 16, 16, 30, 17, 17, 14],
        [31, 1, 2, 4, 8, 8, 8],
        [14, 17, 17, 14, 17, 17, 14],
        [14, 17, 17, 15, 1, 1, 14],
    ];
    let mut rgba = vec![0; 32 * 32 * 4];
    let text = level.min(100).to_string();
    let (start, width, gap) = match text.len() {
        1 => (9, 14, 0),
        2 => (2, 12, 4),
        _ => (1, 9, 1),
    };
    // 先画深色描边，保证浅色任务栏上的对比度。
    for radius in [1usize, 0] {
        let ink = if radius == 1 { [18, 29, 43, 255] } else { color(level, wired) };
        for (i, digit) in text.bytes().enumerate() {
            let rows = DIGITS[(digit - b'0') as usize];
            for y in 4..28 {
                let row = rows[((y - 4) * 7 + 3) / 24];
                for dx in 0..width {
                    if row & (16 >> ((dx * 5 + 2) / width)) == 0 {
                        continue;
                    }
                    let x = start + i * (width + gap) + dx;
                    for py in y - radius..=y + radius {
                        for px in x - radius..=x + radius {
                            let offset = (py * 32 + px) * 4;
                            rgba[offset..offset + 4].copy_from_slice(&ink);
                        }
                    }
                }
            }
        }
    }
    rgba
}

/// 用默认浏览器打开本地状态页。
fn open_url(url: &str) {
    let verb = to_wide("open");
    let target = to_wide(url);
    unsafe {
        let h = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        // ShellExecuteW 返回值 > 32 表示成功
        let _ = h;
    }
}

/// 画一个 32×32 的电池图标（无外部资源文件）。
fn battery_icon() -> Result<Icon> {
    const S: usize = 32;
    let mut rgba = vec![0u8; S * S * 4];

    let mut put = |x: usize, y: usize, c: [u8; 4]| {
        let i = (y * S + x) * 4;
        rgba[i..i + 4].copy_from_slice(&c);
    };

    let ink = [24u8, 68, 124, 255];
    let bar = [55u8, 138, 221, 255];

    // 外壳（2px 边）
    for y in 8..24 {
        for x in 3..25 {
            let edge = y <= 9 || y >= 22 || x <= 4 || x >= 23;
            put(x, y, if edge { ink } else { [255, 255, 255, 255] });
        }
    }
    // 正极
    for y in 13..19 {
        for x in 25..28 {
            put(x, y, ink);
        }
    }
    // 电量条（约 75%）
    for y in 11..21 {
        for x in 7..20 {
            put(x, y, bar);
        }
    }

    Icon::from_rgba(rgba, S as u32, S as u32).context("图标数据无效")
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_percentage_has_a_distinct_transparent_icon() {
        let mut icons = std::collections::HashSet::new();
        for level in 0..=100 {
            let pixels = number_pixels(level, true);
            assert_eq!(pixels.len(), 32 * 32 * 4);
            assert_eq!(pixels[3], 0);
            assert!(pixels.chunks_exact(4).any(|p| p == color(level, true)));
            assert!(icons.insert(pixels));
        }
    }

    #[test]
    fn wired_color_overrides_wireless_thresholds() {
        assert_eq!(color(0, false), color(20, false));
        assert_ne!(color(20, false), color(21, false));
        assert_eq!(color(21, false), color(40, false));
        assert_ne!(color(40, false), color(41, false));
        assert_eq!(color(41, false), color(100, false));
        for level in 0..=100 {
            assert_eq!(color(level, true), color(0, true));
            assert_ne!(color(level, true), color(level, false));
        }
    }
}
