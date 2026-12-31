#![windows_subsystem = "windows"]
// Winsnap — lightweight Windows screenshot tool (windows-sys 0.59, raw bindings).
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use std::os::windows::ffi::OsStringExt;
use windows_sys::Win32::System::DataExchange::*;

// ---------- windows-sys 不导出这些 C 宏 ----------
const MK_LBUTTON: u32 = 0x0001;
const CF_BITMAP: u32 = 2;
const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}
fn get_x_lparam(lp: LPARAM) -> i32 {
    ((lp as usize & 0xffff) as u16) as i16 as i32
}
fn get_y_lparam(lp: LPARAM) -> i32 {
    (((lp as usize >> 16) & 0xffff) as u16) as i16 as i32
}

/// 遮罩深度：0=不压暗，255=全黑。120 约等于 47% 黑，底下内容依然看得清。
/// 嫌暗就调小（80~100 比较舒服），嫌亮调大。
const DIM: u8 = 110;

// ---------- 字符串 ----------
fn encode_w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
macro_rules! w {
    ($s:expr) => { encode_w($s).as_ptr() };
}

// ---------- 全局状态 ----------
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

#[derive(Clone, Copy)]
struct Capture {
    hbmp: HBITMAP,
    w: i32,
    h: i32,
}

struct Overlay {
    hwnd: HWND,
    origin: (i32, i32),
    cur: (i32, i32),
    dragging: bool,
    cap: Capture,
    vx: i32,
    vy: i32,
}

// ================= 框选覆盖层 =================
unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let (x, y) = (get_x_lparam(lp), get_y_lparam(lp));
            OVERLAY.with(|o| {
                if let Some(ref mut ov) = *o.borrow_mut() {
                    ov.origin = (x, y);
                    ov.cur = (x, y);
                    ov.dragging = true;
                }
            });
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let dragging = OVERLAY.with(|o| o.borrow().as_ref().map(|v| v.dragging).unwrap_or(false));
            if dragging && (wp as u32 & MK_LBUTTON) != 0 {
                let (x, y) = (get_x_lparam(lp), get_y_lparam(lp));
                let changed = OVERLAY.with(|o| {
                    if let Some(ref mut ov) = *o.borrow_mut() {
                        if ov.cur != (x, y) {
                            ov.cur = (x, y);
                            return true;
                        }
                    }
                    false
                });
                if changed {
                    // bErase=FALSE：不擦背景，配合 WM_ERASEBKGND 返回 1 彻底消除闪烁
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    InvalidateRect(hwnd, &rc, 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            let taken = OVERLAY.with(|o| o.borrow_mut().take());
            if let Some(ov) = taken {
                let x1 = ov.origin.0.min(ov.cur.0);
                let y1 = ov.origin.1.min(ov.cur.1);
                let x2 = ov.origin.0.max(ov.cur.0);
                let y2 = ov.origin.1.max(ov.cur.1);
                let w = (x2 - x1).max(1);
                let h = (y2 - y1).max(1);
                // 从冻结快照裁剪（不能重新抓屏，那时遮罩已经画上去了）
                let sub = crop_from_snapshot(&ov.cap, x1 - ov.vx, y1 - ov.vy, w, h);
                DestroyWindow(hwnd);
                copy_bitmap_to_clipboard(sub.hbmp);
                open_pin(sub.w, sub.h);
            }
            0
        }
        WM_KEYDOWN if wp as u32 == VK_ESCAPE as u32 => {
            OVERLAY.with(|o| *o.borrow_mut() = None);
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
                    let w = x2 - x1;
                    let h = y2 - y1;

                    // 1) 整幅贴冻结快照：选区内是原始清晰画面
                    let src = CreateCompatibleDC(hdc);
                    let old = SelectObject(src, ov.cap.hbmp as HGDIOBJ);
                    BitBlt(hdc, 0, 0, ov.cap.w, ov.cap.h, src, 0, 0, SRCCOPY);

                    // 2) 选区外压暗：用半透明黑色画刷填充，四块
                    let mut lf: LOGBRUSH = std::mem::zeroed();
                    lf.lbStyle = BS_SOLID;
                    lf.lbColor = 0x000000; // 黑的 COLORREF
                    lf.lbHatch = 0;
                    let brush = CreateBrushIndirect(&lf);
                    let mix = |rc: RECT| {
                        if rc.right > rc.left && rc.bottom > rc.top {
                            FillRect(hdc, &rc, brush);
                        }
                    };
                    mix(RECT { left: 0, top: 0, right: ov.cap.w, bottom: y1 });
                    mix(RECT { left: 0, top: y2, right: ov.cap.w, bottom: ov.cap.h });
                    mix(RECT { left: 0, top: y1, right: x1, bottom: y2 });
                    mix(RECT { left: x2, top: y1, right: ov.cap.w, bottom: y2 });
                    DeleteObject(brush);

                    // 3) 选区亮蓝边框 + 尺寸
                    if w > 0 && h > 0 {
                        let fr = CreateSolidBrush(rgb(30, 120, 255));
                        FrameRect(hdc, &RECT { left: x1, top: y1, right: x2, bottom: y2 }, fr);
                        DeleteObject(fr);
                        let txt = format!("{} × {} px", w, h);
                        let wide: Vec<u16> = txt.encode_utf16().chain(std::iter::once(0)).collect();
                        let mut buf = [0u16; 64];
                        let len = wide.len().min(buf.len());
                        buf[..len].copy_from_slice(&wide[..len]);
                        SetBkMode(hdc, TRANSPARENT as i32);
                        SetTextColor(hdc, rgb(255, 255, 255));
                        TextOutW(hdc, x1 + 4, y1 + 4, buf.as_ptr(), (len - 1) as i32);
                    }
                    SelectObject(src, old);
                    DeleteDC(src);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        // 关键防闪：告诉系统背景已处理，别再擦一次
        WM_ERASEBKGND => 1,
        WM_DESTROY => { PostQuitMessage(0); 0 }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn crop_from_snapshot(full: &Capture, x: i32, y: i32, w: i32, h: i32) -> Capture {
    let screen = GetDC(null_mut());
    let dst = CreateCompatibleBitmap(screen, w, h);
    let src_dc = CreateCompatibleDC(screen);
    let dst_dc = CreateCompatibleDC(screen);
    let old_s = SelectObject(src_dc, full.hbmp as HGDIOBJ);
    let old_d = SelectObject(dst_dc, dst as HGDIOBJ);
    BitBlt(dst_dc, 0, 0, w, h, src_dc, x, y, SRCCOPY);
    SelectObject(src_dc, old_s);
    SelectObject(dst_dc, old_d);
    DeleteDC(src_dc);
    DeleteDC(dst_dc);
    ReleaseDC(null_mut(), screen);
    Capture { hbmp: dst, w, h }
}

// 把整窗 alpha 设成 DIM，遮罩就有了透明度
unsafe fn apply_dim(hwnd: HWND) {
    SetLayeredWindowAttributes(hwnd, 0, DIM, LWA_ALPHA);
}

// ================= 置顶贴图窗 =================
unsafe fn open_pin(w: i32, h: i32) {
    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    let cls = encode_w("WinsnapPin");
    let mut wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_OWNDC,
        lpfnWndProc: Some(pin_proc),
        cbClsExtra: 0, cbWndExtra: 0, hInstance: hinst, hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: (COLOR_BTNFACE + 1) as HBRUSH,
        lpszMenuName: null(), lpszClassName: cls.as_ptr(), hIconSm: null_mut(),
    };
    RegisterClassExW(&mut wc);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST, wc.lpszClassName, w!("截图"),
        WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, w.max(200), h.max(150),
        null_mut(), null_mut(), hinst, null(),
    );
    ShowWindow(hwnd, SW_SHOW);
}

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
            if cmd == 1 { save_dialog(hwnd); } else if cmd == 2 { DestroyWindow(hwnd); }
            0
        }
        WM_DESTROY => { PostQuitMessage(0); 0 }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ================= 剪贴板 =================
unsafe fn copy_bitmap_to_clipboard(bmp: HBITMAP) {
    let mut bi: BITMAP = std::mem::zeroed();
    GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut bi as *mut _ as *mut _);
    if bi.bmWidth <= 0 || bi.bmHeight <= 0 { return; }
    // 复制一份交给系统管理所有权
    let screen = GetDC(null_mut());
    let dup = CreateCompatibleBitmap(screen, bi.bmWidth, bi.bmHeight);
    let sdc = CreateCompatibleDC(screen);
    let ddc = CreateCompatibleDC(screen);
    let os = SelectObject(sdc, bmp as HGDIOBJ);
    let od = SelectObject(ddc, dup as HGDIOBJ);
    BitBlt(ddc, 0, 0, bi.bmWidth, bi.bmHeight, sdc, 0, 0, SRCCOPY);
    SelectObject(sdc, os);
    SelectObject(ddc, od);
    DeleteDC(sdc);
    DeleteDC(ddc);
    ReleaseDC(null_mut(), screen);
    if OpenClipboard(null_mut()) != 0 {
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_BITMAP, dup as HANDLE);
        CloseClipboard();
        if r.is_null() {
            // 系统接管失败才自己释放，避免泄漏
            DeleteObject(dup as HGDIOBJ);
        }
    } else {
        DeleteObject(dup as HGDIOBJ);
    }
}

// ================= 保存对话框 =================
unsafe fn save_dialog(hwnd: HWND) {
    let ext = encode_w("bmp");
    let filter = encode_w("BMP 图片\0*.bmp\0所有文件\0*.*\0\0");
    let mut file = [0u16; 260];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd, hInstance: null_mut(),
        lpstrFilter: filter.as_ptr(), lpstrCustomFilter: null_mut(), nMaxCustFilter: 0,
        nFilterIndex: 1, lpstrFile: file.as_mut_ptr(), nMaxFile: 260,
        lpstrFileTitle: null_mut(), nMaxFileTitle: 0, lpstrInitialDir: null(),
        lpstrTitle: w!("保存截图"),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        nFileOffset: 0, nFileExtension: 0, lpstrDefExt: ext.as_ptr(),
        lCustData: 0, lpfnHook: None, lpTemplateName: null_mut(),
        #[cfg(target_pointer_width = "64")] pvReserved: null_mut(),
        #[cfg(target_pointer_width = "64")] dwReserved: 0,
        #[cfg(target_pointer_width = "64")] FlagsEx: 0,
    };
    if GetSaveFileNameW(&mut ofn) != 0 {
        let path = std::ffi::OsString::from_wide(&file[..]);
        let _ = std::fs::write(path, b"placeholder");
    }
}

// ================= 启动框选 =================
unsafe fn start_overlay() {
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let sw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let sh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, sw, sh);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    BitBlt(mem, 0, 0, sw, sh, screen, vx, vy, SRCCOPY | CAPTUREBLT);
    SelectObject(mem, old);
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);

    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    let cls = encode_w("WinsnapOverlay");
    let mut wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_OWNDC,
        lpfnWndProc: Some(overlay_proc),
        cbClsExtra: 0, cbWndExtra: 0, hInstance: hinst, hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_CROSS),
        hbrBackground: null_mut(), lpszMenuName: null(),
        lpszClassName: cls.as_ptr(), hIconSm: null_mut(),
    };
    RegisterClassExW(&mut wc);
    // WS_EX_LAYERED 保留（用于整窗透明度），但绝不加 WS_EX_TRANSPARENT（那会鼠标穿透）
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_LAYERED, wc.lpszClassName, null(), WS_POPUP,
        vx, vy, sw, sh, null_mut(), null_mut(), hinst, null(),
    );
    apply_dim(hwnd);
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd);
    OVERLAY.with(|o| {
        *o.borrow_mut() = Some(Overlay {
            hwnd, origin: (0, 0), cur: (0, 0), dragging: false,
            cap: Capture { hbmp: bmp, w: sw, h: sh }, vx, vy,
        });
    });
}

// ================= 托盘宿主 =================
unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => { start_overlay(); 0 }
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
                let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, null()) as usize;
                DestroyMenu(menu);
                match cmd {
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

// ================= main =================
fn main() {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let mut vk = 0x58u32; // X
        let mut modu = MOD_ALT;
        if let Ok(p) = std::env::var("APPDATA") {
            let path = std::path::Path::new(&p).join("winsnap").join("config.toml");
            if let Ok(txt) = std::fs::read_to_string(path) {
                for line in txt.lines() {
                    let l = line.trim();
                    if let Some(v) = l.strip_prefix("hotkey_vk") {
                        if let Ok(n) = v.trim().trim_start_matches('=').parse::<u32>() { vk = n; }
                    }
                    if l.contains("hotkey_ctrl") && l.contains("true") { modu |= MOD_CONTROL; }
                    if l.contains("hotkey_shift") && l.contains("true") { modu |= MOD_SHIFT; }
                }
            }
        }
        STATE.set(Mutex::new(State { hinst: hinst as isize, hotkey_vk: vk, hotkey_mod: modu })).ok();

        let cls = encode_w("WinsnapHost");
        let mut wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0, lpfnWndProc: Some(host_proc),
            cbClsExtra: 0, cbWndExtra: 0, hInstance: hinst, hIcon: null_mut(),
            hCursor: null_mut(), hbrBackground: null_mut(), lpszMenuName: null(),
            lpszClassName: cls.as_ptr(), hIconSm: null_mut(),
        };
        RegisterClassExW(&mut wc);
        let hwnd = CreateWindowExW(0, wc.lpszClassName, w!("Winsnap"), 0, 0, 0, 0, 0,
            null_mut(), null_mut(), hinst, null());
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
