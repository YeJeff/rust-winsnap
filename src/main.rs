// Winsnap — lightweight Windows screenshot tool.
// Built on windows-sys (raw bindings): plain u32 constants + raw handles.
#![windows_subsystem = "windows"]
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------- windows-sys does not export these C macros/constants; define them ----------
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
    static PIN_BMP: RefCell<Option<(HBITMAP, i32, i32)>> = const { RefCell::new(None) };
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
                InvalidateRect(hwnd, null(), 0);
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
                    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                    let sub = crop_from_snapshot(&ov.cap, x1 + vx, y1 + vy, w, h);
                    copy_bitmap_to_clipboard(sub.hbmp);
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
        WM_ERASEBKGND => 1,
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
                    // double buffer: draw everything into a memory DC, then blit once
                    let mem = CreateCompatibleDC(hdc);
                    let canvas = CreateCompatibleBitmap(hdc, ov.cap.w, ov.cap.h);
                    let old = SelectObject(mem, canvas as HGDIOBJ);
                    let src_dc = CreateCompatibleDC(hdc);
                    let old_src = SelectObject(src_dc, ov.cap.hbmp as HGDIOBJ);
                    BitBlt(mem, 0, 0, ov.cap.w, ov.cap.h, src_dc, 0, 0, SRCCOPY);
                    // invert everything outside the selection
                    PatBlt(mem, 0, 0, ov.cap.w, y1, DSTINVERT);
                    PatBlt(mem, 0, y2, ov.cap.w, ov.cap.h - y2, DSTINVERT);
                    PatBlt(mem, 0, y1, x1, y2 - y1, DSTINVERT);
                    PatBlt(mem, x2, y1, ov.cap.w - x2, y2 - y1, DSTINVERT);
                    // restore the selection to its original pixels
                    BitBlt(mem, x1, y1, w, h, src_dc, x1, y1, SRCCOPY);
                    // blue frame
                    let fr = CreateSolidBrush(rgb(30, 120, 255));
                    let rc = RECT { left: x1, top: y1, right: x2, bottom: y2 };
                    FrameRect(mem, &rc, fr);
                    DeleteObject(fr);
                    SelectObject(src_dc, old_src);
                    DeleteDC(src_dc);
                    // size label
                    let txt = format!("{} x {} px", w, h);
                    let wide: Vec<u16> = txt.encode_utf16().chain(Some(0)).collect();
                    let mut s = [0u16; 64];
                    let len = wide.len().min(s.len());
                    s[..len].copy_from_slice(&wide[..len]);
                    SetBkMode(mem, TRANSPARENT as i32);
                    SetTextColor(mem, rgb(255, 255, 255));
                    TextOutW(mem, x1 + 4, y1 + 4, s.as_ptr(), (len - 1) as i32);
                    // present
                    BitBlt(hdc, 0, 0, ov.cap.w, ov.cap.h, mem, 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                    DeleteObject(canvas);
                    DeleteDC(mem);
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

unsafe fn crop_from_snapshot(full: &Capture, x: i32, y: i32, w: i32, h: i32) -> Capture {
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    let src_dc = CreateCompatibleDC(screen);
    let old_src = SelectObject(src_dc, full.hbmp as HGDIOBJ);
    BitBlt(mem, 0, 0, w, h, src_dc, x, y, SRCCOPY);
    SelectObject(src_dc, old_src);
    DeleteDC(src_dc);
    SelectObject(mem, old);
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);
    Capture { hbmp: bmp, w, h }
}

unsafe fn copy_bitmap_to_clipboard(bmp: HBITMAP) {
    let dup = CopyImage(bmp as HANDLE, IMAGE_BITMAP, 0, 0, LR_COPYRETURNORG);
    if OpenClipboard(null_mut()) != 0 {
        let _ = EmptyClipboard();
        let _ = SetClipboardData(CF_BITMAP, dup as HANDLE);
        CloseClipboard();
    }
}

unsafe fn start_overlay() {
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let screen_w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let screen_h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, screen_w, screen_h);
    let old = SelectObject(mem, bmp as HGDIOBJ);
    BitBlt(mem, 0, 0, screen_w, screen_h, screen, vx, vy, SRCCOPY | CAPTUREBLT);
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
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        wc.lpszClassName,
        null(),
        WS_POPUP,
        vx, vy, screen_w, screen_h,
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

// ================= editor (pin window showing the captured image) =================
unsafe fn open_editor(cap: Capture, _w: i32, _h: i32) {
    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    // stash the bitmap so the pin window can paint it
    PIN_BMP.with(|p| {
        *p.borrow_mut() = Some((cap.hbmp, cap.w, cap.h));
    });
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
    // size window to image, capped
    let (iw, ih) = (cap.w, cap.h);
    let maxdim = 900;
    let (mut ww, mut wh) = (iw, ih);
    if ww > maxdim { wh = (wh as f32 * maxdim as f32 / ww as f32) as i32; ww = maxdim; }
    if wh > maxdim { ww = (ww as f32 * maxdim as f32 / wh as f32) as i32; wh = maxdim; }
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_LAYERED,
        wc.lpszClassName,
        w!("截图"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, ww + 16, wh + 39,
        null_mut(), null_mut(), hinst, null(),
    );
    ShowWindow(hwnd, SW_SHOW);
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            PIN_BMP.with(|p| {
                if let Some((bmp, w, h)) = *p.borrow() {
                    let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    GetClientRect(hwnd, &mut rc);
                    let cw = rc.right;
                    let ch = rc.bottom;
                    // centered, aspect-preserved
                    let scale = (cw as f32 / w as f32).min(ch as f32 / h as f32);
                    let dw = (w as f32 * scale) as i32;
                    let dh = (h as f32 * scale) as i32;
                    let dx = (cw - dw) / 2;
                    let dy = (ch - dh) / 2;
                    let mem = CreateCompatibleDC(hdc);
                    let old = SelectObject(mem, bmp as HGDIOBJ);
                    SetStretchBltMode(hdc, HALFTONE);
                    StretchBlt(hdc, dx, dy, dw, dh, mem, 0, 0, w, h, SRCCOPY);
                    SelectObject(mem, old);
                    DeleteDC(mem);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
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
            PIN_BMP.with(|p| { *p.borrow_mut() = None; });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ================= PNG encoding =================
// Grab an HBITMAP's pixels as top-down BGRA.
unsafe fn hbitmap_to_bgra(bmp: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
    let mut bi: BITMAPINFOHEADER = std::mem::zeroed();
    bi.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    let dc = CreateCompatibleDC(null_mut());
    // query dimensions via GetObject
    let mut bmp_obj: BITMAP = std::mem::zeroed();
    GetObjectW(bmp as HANDLE, std::mem::size_of::<BITMAP>() as i32, &mut bmp_obj as *mut _ as *mut _);
    let w = bmp_obj.bmWidth;
    let h = bmp_obj.bmHeight;
    if w <= 0 || h <= 0 { DeleteDC(dc); return None; }
    let stride = ((w * 32 + 31) / 32) * 4;
    let mut buf = vec![0u8; (stride * h) as usize];
    // bottom-up DIB section
    bi.biWidth = w;
    bi.biHeight = h; // positive = bottom-up
    bi.biPlanes = 1;
    bi.biBitCount = 32;
    bi.biCompression = BI_RGB;
    let bmi = BITMAPINFO { bmiHeader: bi, bmiColors: [std::mem::zeroed()] };
    let ok = GetDIBits(dc, bmp, 0, h as u32, buf.as_mut_ptr() as *mut _, &bmi as *const _ as *mut _, DIB_RGB_COLORS);
    DeleteDC(dc);
    if ok == 0 { return None; }
    // convert bottom-up BGRA -> top-down RGBA
    let mut out = vec![0u8; (w * h * 4) as usize];
    for row in 0..h {
        let src_row = h - 1 - row;
        let s = (src_row * stride) as usize;
        let d = (row * w * 4) as usize;
        for c in 0..(w as usize) {
            let b = buf[s + c * 4];
            let g = buf[s + c * 4 + 1];
            let r = buf[s + c * 4 + 2];
            out[d + c * 4] = r;
            out[d + c * 4 + 1] = g;
            out[d + c * 4 + 2] = b;
            out[d + c * 4 + 3] = 255;
        }
    }
    Some((out, w, h))
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffffffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb88320 } else { crc >> 1 };
        }
    }
    crc ^ 0xffffffff
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(data);
    let crc = crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    let mut out = Vec::new();
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

fn encode_png(rgba: &[u8], w: i32, h: i32) -> Vec<u8> {
    // build raw image with filter byte 0 per row
    let mut raw = Vec::with_capacity((h * (1 + w * 4)) as usize);
    for y in 0..h {
        raw.push(0u8);
        let start = (y * w * 4) as usize;
        raw.extend_from_slice(&rgba[start..start + (w * 4) as usize]);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec(&raw, 6);
    let mut png = Vec::new();
    png.extend_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // bitdepth 8, color type 6 (RGBA)
    png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&png_chunk(b"IDAT", &compressed));
    png.extend_from_slice(&png_chunk(b"IEND", &[]));
    png
}

unsafe fn bitmap_to_png(bmp: HBITMAP) -> Option<Vec<u8>> {
    let (rgba, w, h) = hbitmap_to_bgra(bmp)?;
    Some(encode_png(&rgba, w, h))
}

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
        let len = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        let path = std::ffi::OsString::from_wide(&file[..len]);
        PIN_BMP.with(|p| {
            if let Some((bmp, _, _)) = *p.borrow() {
                if let Some(png) = bitmap_to_png(bmp) {
                    let _ = std::fs::write(path, png);
                }
            }
        });
    }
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
        if let Ok(p) = std::env::var("APPDATA") {
            let path = std::path::Path::new(&p).join("winsnap").join("config.toml");
            if let Ok(txt) = std::fs::read_to_string(path) {
                for line in txt.lines() {
                    let line = line.trim();
                    if let Some(v) = line.strip_prefix("hotkey_vk") {
                        if let Ok(n) = v.trim().trim_start_matches('=').parse::<u32>() { vk = n; }
                    }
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
