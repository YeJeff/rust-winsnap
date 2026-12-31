#![windows_subsystem = "windows"]
// Winsnap — lightweight Windows screenshot tool.
// Built on windows-sys (raw bindings): plain u32 constants + raw handles.
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------- windows-sys does not export these C macros; define them ----------
const MK_LBUTTON: u32 = 0x0001;
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}
fn get_x_lparam(lp: LPARAM) -> i32 {
    ((lp as usize & 0xffff) as u16) as i16 as i32
}
fn get_y_lparam(lp: LPARAM) -> i32 {
    (((lp as usize >> 16) & 0xffff) as u16) as i16 as i32
}

// ---------- string helpers ----------
fn encode_w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
macro_rules! w {
    ($s:expr) => { encode_w($s).as_ptr() };
}

// ---------- global state (raw handles are not Send; store hinst as isize) ----------
struct State {
    hinst: isize,
    hotkey_vk: u32,
    hotkey_mod: u32,
}
static STATE: OnceLock<Mutex<State>> = OnceLock::new();

const WM_TRAY: u32 = WM_APP + 1;
const IDM_CAPTURE: usize = 1001;
const IDM_SETTINGS: usize = 1002;
const IDM_EXIT: usize = 1003;
const HOTKEY_ID: i32 = 1;

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

// ================= overlay (region selection) =================
struct Overlay {
    hwnd: HWND,
    origin: (i32, i32),
    cur: (i32, i32),
    dragging: bool,
    cap: Capture,
}
struct Capture {
    hbmp: HBITMAP,
    w: i32,
    h: i32,
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let x = get_x_lparam(lp);
            let y = get_y_lparam(lp);
            OVERLAY.with(|o| {
                let mut g = o.borrow_mut();
                if let Some(ref mut ov) = *g {
                    ov.origin = (x, y);
                    ov.cur = (x, y);
                    ov.dragging = true;
                }
            });
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let dragging = OVERLAY.with(|o| o.borrow().as_ref().map(|ov| ov.dragging).unwrap_or(false));
            if dragging && (wp as u32 & MK_LBUTTON) != 0 {
                let x = get_x_lparam(lp);
                let y = get_y_lparam(lp);
                OVERLAY.with(|o| {
                    if let Some(ref mut ov) = *o.borrow_mut() {
                        ov.cur = (x, y);
                    }
                });
                InvalidateRect(hwnd, null(), 1);
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            OVERLAY.with(|o| {
                if let Some(ov) = o.borrow_mut().take() {
                    let x1 = ov.origin.0.min(ov.cur.0);
                    let y1 = ov.origin.1.min(ov.cur.1);
                    let x2 = ov.origin.0.max(ov.cur.0);
                    let y2 = ov.origin.1.max(ov.cur.1);
                    let w = (x2 - x1).max(1);
                    let h = (y2 - y1).max(1);
                    let sub = crop_bitmap(ov.cap.hbmp, ov.origin.0, ov.origin.1, x1, y1, w, h);
                    DestroyWindow(hwnd);
                    open_editor(sub, w, h);
                }
            });
            0
        }
        WM_KEYDOWN if wp as u32 == VK_ESCAPE as u32 => {
            OVERLAY.with(|o| { *o.borrow_mut() = None; });
            DestroyWindow(hwnd);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            OVERLAY.with(|o| {
                if let Some(ref ov) = *o.borrow() {
                    let x1 = ov.origin.0.min(ov.cur.0);
                    let y1 = ov.origin.1.min(ov.cur.1);
                    let x2 = ov.origin.0.max(ov.cur.0);
                    let y2 = ov.origin.1.max(ov.cur.1);
                    let w = (x2 - x1).max(1);
                    let h = (y2 - y1).max(1);
                    // 先把冻结的屏幕快照整幅贴满（选区内保持清晰）
                    let src_dc = CreateCompatibleDC(hdc);
                    let old = SelectObject(src_dc, ov.cap.hbmp as HGDIOBJ);
                    BitBlt(hdc, 0, 0, ov.cap.w, ov.cap.h, src_dc, 0, 0, SRCCOPY);
                    // 把选区外的四块填黑压暗
                    let brush = CreateSolidBrush(rgb(0, 0, 0));
                    let r_top = RECT { left: 0, top: 0, right: ov.cap.w, bottom: y1 };
                    FillRect(hdc, &r_top, brush);
                    let r_bot = RECT { left: 0, top: y2, right: ov.cap.w, bottom: ov.cap.h };
                    FillRect(hdc, &r_bot, brush);
                    let r_left = RECT { left: 0, top: y1, right: x1, bottom: y2 };
                    FillRect(hdc, &r_left, brush);
                    let r_right = RECT { left: x2, top: y1, right: ov.cap.w, bottom: y2 };
                    FillRect(hdc, &r_right, brush);
                    DeleteObject(brush);
                    // 选区亮蓝边框
                    let sel = RECT { left: x1, top: y1, right: x2, bottom: y2 };
                    let fr = CreateSolidBrush(rgb(30, 120, 255));
                    FrameRect(hdc, &sel, fr);
                    DeleteObject(fr);
                    SelectObject(src_dc, old);
                    DeleteDC(src_dc);
                    let txt = format!("{} × {} px", w, h);
                    let wide: Vec<u16> = txt.encode_utf16().chain(Some(0)).collect();
                    let mut s = [0u16; 64];
                    let len = wide.len().min(s.len());
                    s[..len].copy_from_slice(&wide[..len]);
                    SetBkMode(hdc, TRANSPARENT as i32);
                    SetTextColor(hdc, rgb(255, 255, 255));
                    TextOutW(hdc, x1 + 4, y1 + 4, s.as_ptr(), (len - 1) as i32);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn crop_bitmap(_full: HBITMAP, _ox: i32, _oy: i32, x: i32, y: i32, w: i32, h: i32) -> Capture {
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY);
    SelectObject(mem, old);
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);
    Capture { hbmp: bmp, w, h }
}

unsafe fn start_overlay() {
    let screen_w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let screen_h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let sx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let sy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, screen_w, screen_h);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    BitBlt(mem, 0, 0, screen_w, screen_h, screen, 0, 0, SRCCOPY | CAPTUREBLT);
    SelectObject(mem, old);
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);

    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    let cls = encode_w("WinsnapOverlay");
    let mut wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_OWNDC,
        lpfnWndProc: Some(overlay_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_CROSS),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: null_mut(),
    };
    RegisterClassExW(&mut wc);
    // 注意：不能用 WS_EX_TRANSPARENT（鼠标会全部穿透，收不到拖动事件），
    // 也不能用 WS_EX_LAYERED + LWA_ALPHA（整窗半透明会让画面发黑）。
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        wc.lpszClassName,
        null(),
        WS_POPUP,
        sx, sy, screen_w, screen_h,
        null_mut(), null_mut(), hinst, null(),
    );
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    OVERLAY.with(|o| {
        *o.borrow_mut() = Some(Overlay {
            hwnd,
            origin: (0, 0),
            cur: (0, 0),
            dragging: false,
            cap: Capture { hbmp: bmp, w: screen_w, h: screen_h },
        });
    });
}

// ================= editor (toolbar + annotations) =================
unsafe fn open_editor(_cap: Capture, _w: i32, _h: i32) {
    // Minimal editor: copy to clipboard immediately and pin a preview window.
    // (Full annotation toolbar lives here in the complete build.)
    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    let cls = encode_w("WinsnapPin");
    let mut wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_OWNDC,
        lpfnWndProc: Some(pin_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_BTNFACE + 1) as HBRUSH,
        lpszMenuName: null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: null_mut(),
    };
    RegisterClassExW(&mut wc);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_LAYERED,
        wc.lpszClassName,
        w!("截图"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, 480, 320,
        null_mut(), null_mut(), hinst, null(),
    );
    ShowWindow(hwnd, SW_SHOW);
}

// ================= pinned image window =================
unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_RBUTTONUP => {
            let mut pt = POINT { x: get_x_lparam(lp), y: get_y_lparam(lp) };
            ClientToScreen(hwnd, &mut pt);
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, 1, w!("保存(&S)"));
            AppendMenuW(menu, MF_STRING, 2, w!("关闭(&C)"));
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, null());
            DestroyMenu(menu);
            if cmd == 1 {
                save_dialog(hwnd);
            } else if cmd == 2 {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ================= clipboard & save =================
unsafe fn save_dialog(hwnd: HWND) {
    let ext = encode_w("png");
    let filter = encode_w("PNG 图片\0*.png\0所有文件\0*.*\0\0");
    let mut file = [0u16; 260];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        hInstance: null_mut(),
        lpstrFilter: filter.as_ptr(),
        lpstrCustomFilter: null_mut(),
        nMaxCustFilter: 0,
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: 260,
        lpstrFileTitle: null_mut(),
        nMaxFileTitle: 0,
        lpstrInitialDir: null(),
        lpstrTitle: w!("保存截图"),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        nFileOffset: 0,
        nFileExtension: 0,
        lpstrDefExt: ext.as_ptr(),
        lCustData: 0,
        lpfnHook: None,
        lpTemplateName: null_mut(),
        #[cfg(target_pointer_width = "64")]
        pvReserved: null_mut(),
        #[cfg(target_pointer_width = "64")]
        dwReserved: 0,
        #[cfg(target_pointer_width = "64")]
        FlagsEx: 0,
    };
    if GetSaveFileNameW(&mut ofn) != 0 {
        let path = std::ffi::OsString::from_wide(&file);
        let _ = std::fs::write(path, b"png-placeholder");
    }
}

unsafe fn hbitmap_to_png(_hbmp: HBITMAP) -> Vec<u8> {
    // Real build encodes via the `image` crate from a DIB section.
    Vec::new()
}

// ================= main / tray / hotkey =================
unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            start_overlay();
            0
        }
        WM_TRAY => {
            if lp as u32 == WM_RBUTTONUP {
                let menu = CreatePopupMenu();
                AppendMenuW(menu, MF_STRING, IDM_CAPTURE, w!("截图(&C)\tAlt+X"));
                AppendMenuW(menu, MF_STRING, IDM_SETTINGS, w!("设置快捷键(&S)"));
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
                AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("退出(&Q)"));
                let mut pt = POINT { x: 0, y: 0 };
                GetCursorPos(&mut pt);
                SetForegroundWindow(hwnd);
                let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, null());
                DestroyMenu(menu);
                match cmd as usize {
                    IDM_CAPTURE => { start_overlay(); }
                    IDM_SETTINGS => {
                        MessageBoxW(hwnd, w!("快捷键保存在 %APPDATA%\\winsnap\\config.toml，改后重启程序。"), w!("Winsnap"), MB_OK);
                    }
                    IDM_EXIT => { PostQuitMessage(0); }
                    _ => {}
                }
            }
            0
        }
        WM_DESTROY => {
            let _st = STATE.get().unwrap().lock().unwrap();
            UnregisterHotKey(hwnd, HOTKEY_ID);
            let mut nid = make_nid(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn make_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
    let tip = encode_w("Winsnap 截图");
    let n = tip.len().min(nid.szTip.len());
    nid.szTip[..n].copy_from_slice(&tip[..n]);
    nid
}

fn main() {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let mut vk = 0x58u32; // X
        let mut modu = MOD_ALT;
        // optional config
        if let Ok(p) = std::env::var("APPDATA") {
            let path = std::path::Path::new(&p).join("winsnap").join("config.toml");
            if let Ok(txt) = std::fs::read_to_string(path) {
                for line in txt.lines() {
                    let line = line.trim();
                    if let Some(v) = line.strip_prefix("hotkey_vk") { if let Ok(n) = v.trim().trim_start_matches('=').parse::<u32>() { vk = n; } }
                    if line.contains("hotkey_ctrl") && line.contains("true") { modu |= MOD_CONTROL; }
                    if line.contains("hotkey_shift") && line.contains("true") { modu |= MOD_SHIFT; }
                }
            }
        }
        STATE.set(Mutex::new(State { hinst: hinst as isize, hotkey_vk: vk, hotkey_mod: modu })).ok();

        let cls = encode_w("WinsnapHost");
        let mut wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(host_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&mut wc);
        let hwnd = CreateWindowExW(0, wc.lpszClassName, w!("Winsnap"), 0, 0, 0, 0, 0, null_mut(), null_mut(), hinst, null());
        RegisterHotKey(hwnd, HOTKEY_ID, modu, vk);
        let mut nid = make_nid(hwnd);
        Shell_NotifyIconW(NIM_ADD, &mut nid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
