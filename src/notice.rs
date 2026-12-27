//! 启动提示：在屏幕右下角弹一个自绘小窗，几秒后自动消失。
//!
//! 不用 `Shell_NotifyIcon`：托盘气泡要求普通窗口句柄，message-only 窗口只会在
//! 托盘区留下一个空白图标，气泡却不出现（实测踩过）。自绘 `WS_POPUP` 窗口反而
//! 更可控，也不受通知中心 / 勿扰模式影响。
//!
//! 窗口创建后**不自带消息循环**：由调用方（托盘线程）的 `GetMessage` 分发，
//! 定时器到点发 `WM_TIMER`，在窗口过程里销毁自己。

use std::sync::Once;
use std::time::Instant;

use crate::config::TrayStyle;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, DrawTextW,
    EndPaint, FillRgn, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    HDC, HGDIOBJ, OUT_TT_PRECIS, PAINTSTRUCT, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowLongPtrW, KillTimer, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, ShowWindow, SystemParametersInfoW,
    GWLP_USERDATA, LWA_ALPHA, SPI_GETCLIENTAREAANIMATION, SPI_GETWORKAREA, SW_SHOWNOACTIVATE,
    WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const WIDTH: i32 = 336;
const HEIGHT: i32 = 84;
const DURATION: u128 = 4000;
static REGISTER: Once = Once::new();

struct Notice {
    style: TrayStyle,
    dark: bool,
    battery: Option<(u8, bool)>,
    url: String,
    start: Instant,
    animate: bool,
}

fn opacity(ms: u128) -> u8 {
    let fade = ms.min(DURATION.saturating_sub(ms)).min(200);
    (255 * fade / 200) as u8
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Notice;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint(hdc, &*ptr);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if w.0 == 1 => {
            let ms = (*ptr).start.elapsed().as_millis();
            if !(*ptr).animate || ms >= DURATION {
                let _ = KillTimer(hwnd, 1);
                let _ = DestroyWindow(hwnd);
            } else {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), opacity(ms), LWA_ALPHA);
                // 中间静止时不逐帧唤醒。
                let delay = if (200..DURATION - 200).contains(&ms) {
                    (DURATION - 200 - ms) as u32
                } else { 16 };
                if SetTimer(hwnd, 1, delay, None) == 0 {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            DefWindowProcW(hwnd, msg, w, l)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

// 画板使用通常的 RRGGBB，只有传给 GDI 时转换为 COLORREF。
fn color(rgb: u32) -> COLORREF {
    COLORREF(rgb.swap_bytes() >> 8)
}

unsafe fn rounded(dc: HDC, [x,y,w,h]: [i32;4], radius: i32, rgb: u32) {
    let region = CreateRoundRectRgn(x, y, x+w+1, y+h+1, radius*2, radius*2);
    let brush = CreateSolidBrush(color(rgb));
    let _ = FillRgn(dc, region, brush);
    let _ = DeleteObject(HGDIOBJ(brush.0));
    let _ = DeleteObject(HGDIOBJ(region.0));
}

unsafe fn label(dc: HDC, text: &str, [left,top,right,bottom]: [i32;4], rgb: u32, size: i32, center: bool) {
    let font = CreateFontW(
        -size, 0, 0, 0, if size >= 16 { 600 } else { 400 }, 0, 0, 0,
        DEFAULT_CHARSET.0 as u32, OUT_TT_PRECIS.0 as u32, CLIP_DEFAULT_PRECIS.0 as u32,
        CLEARTYPE_QUALITY.0 as u32, 0, w!("Microsoft YaHei UI"),
    );
    let old = SelectObject(dc, HGDIOBJ(font.0));
    let _ = SetTextColor(dc, color(rgb));
    let mut rect = RECT { left, top, right, bottom };
    let align = if center { DT_CENTER } else { DT_LEFT };
    let mut chars: Vec<_> = text.encode_utf16().collect();
    DrawTextW(dc, &mut chars, &mut rect, align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
    let _ = SelectObject(dc, old);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    }
}

unsafe fn paint(dc: HDC, n: &Notice) {
    let flat = n.style == TrayStyle::Flat;
    let (base, border, tile, text, sub) = match (flat, n.dark) {
        (false, false) => (0xffffff, 0xabbdd0, 0xffffff, 0x19273c, 0x50637b),
        (false, true) => (0x151e2b, 0x52657d, 0x151e2b, 0xf0f5fc, 0xb3c3d7),
        (true, false) => (0xf1f6fc, 0xd7e2ef, 0xffffff, 0x172b43, 0x4e6480),
        (true, true) => (0x1b293c, 0x34465c, 0x101c2b, 0xf1f6fc, 0xb3c7dd),
    };
    rounded(dc, [0,0,WIDTH,HEIGHT], 14, border);
    rounded(dc, [1,1,WIDTH-2,HEIGHT-2], 13, base);
    if flat {
        rounded(dc, [14,16,52,52], 14, tile);
    }

    // 复用托盘同一份像素，先合成透明边缘再以 BGRA 写入设备。
    let mut icon = crate::tray::pixels(n.style, n.dark, n.battery);
    for px in icon.chunks_exact_mut(4) {
        let a = px[3] as u32;
        for (v, bg) in px[..3].iter_mut().zip(&tile.to_be_bytes()[1..]) {
            *v = ((*v as u32 * a + *bg as u32 * (255-a)) / 255) as u8;
        }
        px.swap(0, 2);
    }
    StretchDIBits(dc, 24, 26, 32, 32, 0, 0, 32, 32, Some(icon.as_ptr().cast()),
        &bitmap_info(32,32), DIB_RGB_COLORS, SRCCOPY);

    let _ = SetBkMode(dc, TRANSPARENT);
    let status = match n.battery {
        Some((_, true)) => "有线",
        Some((_, false)) => "无线",
        None => "暂无读数",
    };
    label(dc, "hidread 已启动", [80,14,243,41], text, 16, false);
    if flat {
        rounded(dc, [250,16,68,24], 12, tile);
    } else {
        rounded(dc, [250,16,68,24], 12, border);
        rounded(dc, [251,17,66,22], 11, base);
    }
    label(dc, status, [250,16,318,40], sub, 12, true);
    label(dc, &format!("设置页  {}", n.url), [80,43,321,68], sub, 13, false);
}

/// 在托盘线程创建，不抢焦点。系统关闭动画时只设置一次关闭定时器。
pub fn toast(url: &str, style: TrayStyle, dark: bool, battery: Option<(u8, bool)>) {
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else { return };
        let class = w!("hidread-toast");
        REGISTER.call_once(|| {
            let wc = WNDCLASSW {
                hInstance: HINSTANCE(hinst.0),
                lpszClassName: class,
                lpfnWndProc: Some(wndproc),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        });
        let mut work = RECT::default();
        if SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&mut work as *mut RECT).cast()), Default::default()).is_err() {
            return;
        }
        let mut effects = 0i32;
        let _ = SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0,
            Some((&mut effects as *mut i32).cast()), Default::default());
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class, w!("hidread 已启动"), WS_POPUP,
            work.right - WIDTH - 16, work.bottom - HEIGHT - 16, WIDTH, HEIGHT,
            None, None, HINSTANCE(hinst.0), None,
        ) else { return };
        let region = CreateRoundRectRgn(0, 0, WIDTH+1, HEIGHT+1, 28, 28);
        // 成功后区域由系统持有。
        if SetWindowRgn(hwnd, region, false) == 0 {
            let _ = DeleteObject(HGDIOBJ(region.0));
        }
        let animate = effects != 0;
        let notice = Box::new(Notice {
            style, dark, battery, url: url.to_owned(), start: Instant::now(), animate,
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(notice) as isize);
        let first = if animate { 16 } else { DURATION as u32 };
        if SetLayeredWindowAttributes(hwnd, COLORREF(0), if animate { 0 } else { 255 }, LWA_ALPHA).is_err()
            || SetTimer(hwnd, 1, first, None) == 0 {
            let _ = DestroyWindow(hwnd);
            return;
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_stays_opaque_between_short_transitions() {
        assert_eq!(opacity(0), 0);
        assert_eq!(opacity(100), opacity(DURATION - 100));
        assert_eq!(opacity(200), 255);
        assert_eq!(opacity(DURATION - 200), 255);
        assert_eq!(opacity(DURATION + 50), 0);
    }

    #[test]
    fn draws_both_styles_offscreen() {
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, GdiFlush};
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bitmap_info(WIDTH, HEIGHT), DIB_RGB_COLORS,
                &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, HGDIOBJ(bmp.0));
            for (dark, battery) in [(false, Some((50,false))), (true, Some((100,true))), (true, None)] {
                for style in [TrayStyle::Outline, TrayStyle::Flat] {
                    let n = Notice {
                        style, dark, battery, url: "http://127.0.0.1:8731".into(),
                        start: Instant::now(), animate: false,
                    };
                    paint(dc, &n);
                    let _ = GdiFlush();
                    let data = std::slice::from_raw_parts(bits.cast::<u32>(), (WIDTH * HEIGHT) as usize);
                    let bg = data[26 * WIDTH as usize + 24];
                    assert!(data.chunks_exact(WIDTH as usize).skip(26).take(32)
                        .any(|row| row[24..56].iter().any(|&p| p != bg)));
                }
            }
            let _ = SelectObject(dc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteDC(dc);
        }
    }
}
