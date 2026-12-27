//! 系统托盘：双击启动后不显示控制台，只在托盘留一个图标。
//!
//! Windows 上 `tray-icon` 依赖窗口消息循环，所以托盘必须建在主线程，
//! HTTP 服务与节拍线程各自跑在后台线程。

use crate::config::TrayStyle;
use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, SW_SHOWNORMAL, WM_APP,
};

const REFRESH: u32 = WM_APP + 1;
static TRAY_THREAD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
const OFFLINE: &str = "hidread — 鼠标离线或尚未获取电量";

// 采样线程只通知，图标始终由消息循环所在的主线程更新。
pub fn refresh() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    let Some(&thread) = TRAY_THREAD.get() else { return };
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

    let style = app.cfg.tray_style;
    let dark = dark_taskbar();
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false) // 左键留给双击打开页面，右键仍出菜单
        .with_tooltip(OFFLINE)
        .with_icon(tray_icon(style, dark, None)?)
        .build()
        .context("创建托盘图标失败（explorer 未运行？）")?;

    // 托盘创建成功后才允许投递，纯后台模式没有消息循环。
    TRAY_THREAD.get_or_init(|| unsafe { windows::Win32::System::Threading::GetCurrentThreadId() });
    let mut displayed = Some((None, dark));
    let mut update = || {
        let current = (app.tray_battery(), dark_taskbar());
        if displayed != Some(current) {
            displayed = match show_battery(&tray, style, current.1, current.0) {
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
        crate::notice::toast(&url, style, dark, app.tray_battery());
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

fn show_battery(
    tray: &tray_icon::TrayIcon,
    style: TrayStyle,
    dark: bool,
    state: Option<(u8, bool)>,
) -> Result<()> {
    let icon = tray_icon(style, dark, state)?;
    let tip = match state {
        Some((level, wired)) => {
            let mode = if wired { "有线（读数可能偏高）" } else { "无线放电" };
            format!("hidread — 鼠标电量 {level}% · {mode}")
        }
        None => OFFLINE.to_owned(),
    };
    tray.set_icon(Some(icon))?;
    tray.set_tooltip(Some(tip))?;
    Ok(())
}

fn dark_taskbar() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut light = 0u32;
    let mut size = 4;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut light as *mut u32).cast()),
            Some(&mut size),
        ).is_err() || light == 0
    }
}

fn tray_icon(style: TrayStyle, dark: bool, state: Option<(u8, bool)>) -> Result<Icon> {
    Icon::from_rgba(pixels(style, dark, state), 32, 32).context("托盘图标数据无效")
}

// tools/build-tray-masks.ps1 生成的 32×32 单通道透明度图层。
pub(crate) fn pixels(style: TrayStyle, dark: bool, state: Option<(u8, bool)>) -> Vec<u8> {
    const MASKS: &[u8; 17 * 1024] = include_bytes!("tray-masks.bin");
    let flat = style == TrayStyle::Flat;
    let line = if dark { 0xe2e8f0 } else { 0x354256 };
    let ink = if flat { 0x162a38 } else { line };
    let mut rgba = vec![0u8; 4096];
    // 数字和滚轮完全落在实心底色或透明区，水平偏移只移动居中的数字。
    let mut paint = |layer: usize, shift: isize, rgb: u32| {
        let mask = &MASKS[layer * 1024..][..1024];
        for (i, &alpha) in mask.iter().enumerate() {
            if alpha == 0 {
                continue;
            }
            let at = (i as isize + shift) as usize * 4;
            let px = &mut rgba[at..at + 4];
            let a = alpha as u32;
            let bg = px[3] as u32 * (255 - a) / 255;
            for (dst, src) in px[..3].iter_mut().zip(&rgb.to_be_bytes()[1..]) {
                *dst = ((a * *src as u32 + bg * *dst as u32) / (a + bg)) as u8;
            }
            px[3] = (a + bg) as u8;
        }
    };
    if let Some((level, wired)) = state {
        let palette = match (flat, dark) {
            (true, _) => [0xff9999, 0xf4cb83, 0x84dbbc, 0x94c7fc],
            (false, true) => [0xff8585, 0xffd16e, 0x68e7b2, 0x8bc8ff],
            (false, false) => [0xd53649, 0xa46100, 0x00855d, 0x146bc5],
        };
        let tone = palette[match (wired, level) {
            (true, _) => 3,
            (_, 0..=20) => 0,
            (_, 21..=40) => 1,
            _ => 2,
        }];
        paint(flat as usize, 0, if flat { tone } else { line });
        paint(2, 0, ink);
        let digit = if flat { ink } else { tone };
        match level as usize {
            n @ 0..=9 => paint(6 + n, 0, digit),
            n @ 10..=99 => {
                paint(6 + n / 10, -6, digit);
                paint(6 + n % 10, 6, digit);
            }
            _ => paint(16, 0, digit),
        }
    } else {
        let grey = if dark { 0xb5bfce } else { 0x657488 };
        paint(if flat { 4 } else { 3 }, 0, grey);
        if flat {
            // 镂空斜线透出任务栏背景。
            for (px, &slash) in rgba.chunks_exact_mut(4).zip(&MASKS[5 * 1024..6 * 1024]) {
                px[3] = (px[3] as u16 * (255 - slash as u16) / 255) as u8;
            }
        } else {
            paint(5, 0, grey);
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

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_styles_cover_all_readings_and_offline() {
        for dark in [true, false] {
            let a = TrayStyle::Outline;
            let b = TrayStyle::Flat;
            assert_ne!(pixels(a, dark, None), pixels(b, dark, None));
            for style in [a, b] {
                let mut icons = std::collections::HashSet::new();
                icons.insert(pixels(style, dark, None));
                for wired in [false, true] {
                    for level in 0..=100 {
                        let data = pixels(style, dark, Some((level, wired)));
                        assert_eq!(data.len(), 4096);
                        assert_eq!(data[3], 0);
                        assert!(icons.insert(data));
                    }
                }
            }
        }
    }

    #[test]
    fn flat_body_tracks_thresholds_and_wired_override() {
        let body = |level, wired| {
            let data = pixels(TrayStyle::Flat, true, Some((level, wired)));
            data[4 * (32 * 9 + 9)..][..4].to_vec()
        };
        assert_eq!(body(0, false), body(20, false));
        assert_ne!(body(20, false), body(21, false));
        assert_eq!(body(21, false), body(40, false));
        assert_ne!(body(40, false), body(41, false));
        assert_eq!(body(41, false), body(100, false));
        assert_eq!(body(0, true), body(100, true));
        assert_ne!(body(0, true), body(0, false));
    }
}
