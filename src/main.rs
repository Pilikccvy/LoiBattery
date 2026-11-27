#![windows_subsystem = "windows"]

use hidapi::{HidApi, HidDevice};
use std::cell::RefCell;
use std::ffi::c_void;
use std::mem;
use std::ptr;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    DrawTextW, SelectObject, SetBkMode, SetTextColor, ANTIALIASED_QUALITY, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_BOLD, OUT_DEFAULT_PRECIS, RGBQUAD,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, HICON, HWND_MESSAGE, ICONINFO, MF_STRING, MSG, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_DESTROY, WM_NULL, WM_RBUTTONUP, WM_TIMER, WM_USER, WNDCLASSW,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const TIMER_ID: usize = 1;
const POLL_INTERVAL_MS: u32 = 60_000; // 每 60 秒刷新一次
const MENU_REFRESH: usize = 1001;
const MENU_EXIT: usize = 1002;
const SW_ID: u8 = 0x0A;

#[derive(Clone, Copy)]
struct BatteryState {
    level: u8,
    charging: bool,
    online: bool,
}

struct AppState {
    hicon: HICON,
    last: Option<BatteryState>,
}

thread_local! {
    static STATE: RefCell<AppState> = const {
        RefCell::new(AppState { hicon: 0, last: None })
    };
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------- 罗技 HID++ 2.0 电量读取 ----------------

enum FeatureQuery {
    Found(u8),
    NotSupported,
    NoDevice,
}

fn hidpp_exchange(dev: &HidDevice, dev_idx: u8, feat_idx: u8, func: u8, params: &[u8]) -> Option<[u8; 20]> {
    let mut req = [0u8; 20];
    req[0] = 0x11; // HID++ 2.0 长报文
    req[1] = dev_idx;
    req[2] = feat_idx;
    req[3] = (func << 4) | SW_ID;
    for (i, &b) in params.iter().take(16).enumerate() {
        req[4 + i] = b;
    }

    if dev.write(&req).is_err() {
        return None;
    }

    let mut resp = [0u8; 20];
    for _ in 0..8 {
        match dev.read_timeout(&mut resp, 150) {
            Ok(n) if n >= 7 => {
                if resp[1] != dev_idx {
                    continue;
                }
                // HID++ 2.0 或 1.0 错误报文
                if resp[2] == 0xFF || resp[2] == 0x8F {
                    return None;
                }
                if resp[2] == feat_idx && (resp[3] & 0x0F) == SW_ID {
                    return Some(resp);
                }
            }
            _ => return None,
        }
    }
    None
}

fn get_feature_index(dev: &HidDevice, dev_idx: u8, feature_id: u16) -> FeatureQuery {
    let params = [(feature_id >> 8) as u8, (feature_id & 0xFF) as u8];
    match hidpp_exchange(dev, dev_idx, 0x00, 0x00, &params) {
        Some(resp) => {
            if resp[4] != 0 {
                FeatureQuery::Found(resp[4])
            } else {
                FeatureQuery::NotSupported
            }
        }
        None => FeatureQuery::NoDevice,
    }
}

fn voltage_to_percent(mv: u16) -> u8 {
    const TABLE: [(u16, u8); 11] = [
        (4186, 100), (4067, 90), (3989, 80), (3922, 70), (3859, 60),
        (3811, 50),  (3778, 40), (3751, 30), (3717, 20), (3671, 10),
        (3500, 0),
    ];
    if mv >= TABLE[0].0 {
        return 100;
    }
    for w in TABLE.windows(2) {
        let (v_hi, p_hi) = w[0];
        let (v_lo, p_lo) = w[1];
        if mv >= v_lo {
            let ratio = (mv - v_lo) as u32 * (p_hi - p_lo) as u32 / (v_hi - v_lo) as u32;
            return p_lo + ratio as u8;
        }
    }
    0
}

fn query_device_battery(dev: &HidDevice, dev_idx: u8) -> Option<(u8, bool)> {
    // 1. Unified Battery (0x1004) - 新一代 Lightspeed / Bolt / MX 系列
    match get_feature_index(dev, dev_idx, 0x1004) {
        FeatureQuery::Found(idx) => {
            if let Some(resp) = hidpp_exchange(dev, dev_idx, idx, 0x01, &[]) {
                let level = resp[4].min(100);
                let charging = matches!(resp[6], 1..=4);
                return Some((level, charging));
            }
        }
        FeatureQuery::NoDevice => return None,
        FeatureQuery::NotSupported => {}
    }

    // 2. Battery Status (0x1000) - 经典 G304 / MX Master 2S 等
    match get_feature_index(dev, dev_idx, 0x1000) {
        FeatureQuery::Found(idx) => {
            if let Some(resp) = hidpp_exchange(dev, dev_idx, idx, 0x00, &[]) {
                let level = resp[4].min(100);
                let charging = matches!(resp[6], 1..=3);
                return Some((level, charging));
            }
        }
        FeatureQuery::NoDevice => return None,
        FeatureQuery::NotSupported => {}
    }

    // 3. Battery Voltage (0x1001) - 部分 G Pro / G502 / G703 / G900
    if let FeatureQuery::Found(idx) = get_feature_index(dev, dev_idx, 0x1001) {
        if let Some(resp) = hidpp_exchange(dev, dev_idx, idx, 0x00, &[]) {
            let mv = u16::from_be_bytes([resp[4], resp[5]]);
            let charging = (resp[6] & 0x80) != 0;
            return Some((voltage_to_percent(mv), charging));
        }
    }

    None
}

fn poll_logitech_battery() -> Option<(u8, bool)> {
    let api = HidApi::new().ok()?;
    for info in api.device_list() {
        if info.vendor_id() != 0x046D || info.usage_page() != 0xFF00 {
            continue;
        }
        // 优先使用支持长报文的接口
        if let Ok(dev) = info.open_device(&api) {
            for &idx in &[0xFFu8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06] {
                if let Some(res) = query_device_battery(&dev, idx) {
                    return Some(res);
                }
            }
        }
    }
    None
}

// ---------------- 纯 Win32 GDI 绘制托盘数字图标 ----------------

unsafe fn create_text_icon(text: &str, color_rgb: (u8, u8, u8)) -> HICON {
    let size = 32i32;
    let hdc = CreateCompatibleDC(0);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // 自顶向下
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
    };

    let mut bits: *mut c_void = ptr::null_mut();
    let hbm_color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
    let old_bmp = SelectObject(hdc, hbm_color);

    // 清空背景为全黑
    let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
    pixels.fill(0);

    let font_height = if text.len() >= 3 { -19 } else { -25 };
    let font_name = to_wide("Segoe UI");
    let hfont = CreateFontW(
        font_height,
        0,
        0,
        0,
        FW_BOLD as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        ANTIALIASED_QUALITY,
        DEFAULT_PITCH | FF_SWISS,
        font_name.as_ptr(),
    );
    let old_font = SelectObject(hdc, hfont);

    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, 0x00FF_FFFF); // 先用纯白绘制，把灰度当作 Alpha 透明通道

    let mut rect = RECT { left: 0, top: 0, right: size, bottom: size };
    let wtext: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(hdc, wtext.as_ptr(), wtext.len() as i32, &mut rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

    // 将灰度转为带抗锯齿的彩色透明像素
    let (r, g, b) = color_rgb;
    for p in pixels.iter_mut() {
        let a = *p & 0xFF;
        if a > 0 {
            let pr = (r as u32 * a) / 255;
            let pg = (g as u32 * a) / 255;
            let pb = (b as u32 * a) / 255;
            *p = (a << 24) | (pr << 16) | (pg << 8) | pb;
        } else {
            *p = 0;
        }
    }

    SelectObject(hdc, old_font);
    SelectObject(hdc, old_bmp);
    DeleteObject(hfont);
    DeleteDC(hdc);

    let hbm_mask = CreateBitmap(size, size, 1, 1, ptr::null());
    let ii = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let hicon = CreateIconIndirect(&ii);

    DeleteObject(hbm_color);
    DeleteObject(hbm_mask);
    hicon
}

unsafe fn update_tray(hwnd: HWND, add: bool) {
    let polled = poll_logitech_battery();

    let (text, color, tip) = STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if let Some((level, charging)) = polled {
            st.last = Some(BatteryState { level, charging, online: true });
        } else if let Some(ref mut last) = st.last {
            last.online = false;
        }

        match st.last {
            Some(b) => {
                let txt = b.level.to_string();
                let col = if !b.online {
                    (156, 163, 175) // 灰色：休眠
                } else if b.charging {
                    (56, 189, 248)  // 蓝色：充电中
                } else if b.level <= 15 {
                    (248, 113, 113) // 红色：低电
                } else if b.level <= 30 {
                    (250, 204, 21)  // 黄色：注意
                } else {
                    (74, 222, 128)  // 绿色：充足
                };
                let status = if !b.online {
                    "休眠/未连接"
                } else if b.charging {
                    "充电中"
                } else {
                    "使用中"
                };
                (txt, col, format!("罗技鼠标: {}% ({})", b.level, status))
            }
            None => ("--".to_string(), (156, 163, 175), "罗技鼠标: 未检测到设备".to_string()),
        }
    });

    let new_icon = create_text_icon(&text, color);

    let mut nid: NOTIFYICONDATAW = mem::zeroed();
    nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = new_icon;

    let tip_wide = to_wide(&tip);
    let len = tip_wide.len().min(nid.szTip.len() - 1);
    nid.szTip[..len].copy_from_slice(&tip_wide[..len]);

    Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);

    // 释放旧图标，确保零内存泄漏
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.hicon != 0 {
            DestroyIcon(st.hicon);
        }
        st.hicon = new_icon;
    });
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER if wparam == TIMER_ID => {
            update_tray(hwnd, false);
            0
        }
        WM_TRAYICON if lparam as u32 == WM_RBUTTONUP => {
            let hmenu = CreatePopupMenu();
            let s_ref = to_wide("立即刷新");
            let s_exit = to_wide("退出");
            AppendMenuW(hmenu, MF_STRING, MENU_REFRESH, s_ref.as_ptr());
            AppendMenuW(hmenu, MF_STRING, MENU_EXIT, s_exit.as_ptr());

            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);

            let cmd = TrackPopupMenu(
                hmenu,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            ) as usize;

            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(hmenu);

            if cmd == MENU_REFRESH {
                update_tray(hwnd, false);
            } else if cmd == MENU_EXIT {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            let mut nid: NOTIFYICONDATAW = mem::zeroed();
            nid.cbSize = mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            Shell_NotifyIconW(NIM_DELETE, &nid);

            STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.hicon != 0 {
                    DestroyIcon(st.hicon);
                    st.hicon = 0;
                }
            });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    unsafe {
        let hinst = GetModuleHandleW(ptr::null());
        let class_name = to_wide("LogiBatteryTrayClass");

        let mut wc: WNDCLASSW = mem::zeroed();
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinst;
        wc.lpszClassName = class_name.as_ptr();
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            ptr::null(),
            0,
            0, 0, 0, 0,
            HWND_MESSAGE,
            0,
            hinst,
            ptr::null(),
        );

        update_tray(hwnd, true);
        SetTimer(hwnd, TIMER_ID, POLL_INTERVAL_MS, None);

        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
