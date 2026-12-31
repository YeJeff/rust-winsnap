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

// ---------- windows-sys does not export these C macros; define them ----------
const MK_LBUTTON: u32 = 0x0001;
const CF_BITMAP: u32 = 2;
const DIM: u8 = 110;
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
    static PIN_BMP: RefCell<Option<HBITMAP>> = const { RefCell::new(None) };
}

// ================= capture helpers =================
struct Capture {
    hbmp: HBITMAP,
    w: i32,
    h: i32,
}

// Crop a sub-region out of a full-screen snapshot bitmap (virtual-screen coords).
unsafe fn crop_from_snapshot(
    full: HBITMAP,
    vx: i32,
    vy: i32,
    x1: i32,
    y1: i32,
    w: i32,
    h: i32,
) -> Capture {
    let screen = GetDC(null_mut());
    let mem_src = CreateCompatibleDC(screen);
    let mem_dst = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old_src = SelectObject(mem_src, full as HGDIOBJ);
    let old_dst = SelectObject(mem_dst, bmp as HGDIOBJ);
    BitBlt(mem_dst, 0, 0, w, h, mem_src, x1 - vx, y1 - vy, SRCCOPY);
    SelectObject(mem_src, old_src);
    SelectObject(mem_dst, old_dst);
    DeleteDC(mem_src);
    DeleteDC(mem_dst);
    ReleaseDC(null_mut(), screen);
    Capture { hbmp: bmp, w, h }
}

unsafe fn copy_bitmap_to_clipboard(bmp: HBITMAP) {
    if OpenClipboard(null_mut()) != 0 {
        let _ = EmptyClipboard();
        let dup = CopyImage(
            bmp as HANDLE,
            IMAGE_BITMAP,
            0,
            0,
            LR_COPYRETURNORG,
        );
        let r = SetClipboardData(CF_BITMAP, dup as HANDLE);
        if r.is_null() {
            // ignore
        }
        CloseClipboard();
    }
}

// ================= PNG encoding (no image crate; miniz_oxide for deflate) =================
unsafe fn hbitmap_to_pixels(bmp: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
    let mut bi = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: 0,
        biHeight: 0,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    // discover dimensions
    let mut bmp_obj: BITMAP = std::mem::zeroed();
    if GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut bmp_obj as *mut _ as *mut _) == 0 {
        return None;
    }
    bi.biWidth = bmp_obj.bmWidth;
    bi.biHeight = -bmp_obj.bmHeight; // top-down
    let w = bmp_obj.bmWidth;
    let h = bmp_obj.bmHeight;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let screen = GetDC(null_mut());
    let mem = CreateCompatibleDC(screen);
    let res = GetDIBits(
        mem,
        bmp,
        0,
        h as u32,
        buf.as_mut_ptr() as *mut _,
        &bi as *const _ as *mut BITMAPINFO,
        DIB_RGB_COLORS,
    );
    DeleteDC(mem);
    ReleaseDC(null_mut(), screen);
    if res == 0 {
        return None;
    }
    // BGRA -> RGBA
    for px in buf.chunks_exact_mut(4) {
        let b = px[0];
        px[0] = px[2];
        px[2] = b;
        px[3] = 255;
    }
    Some((buf, w, h))
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffffffffu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb88320 } else { crc >> 1 };
        }
    }
    crc ^ 0xffffffff
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let len = data.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::new();
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    out
}

fn encode_png(rgba: &[u8], w: i32, h: i32) -> Vec<u8> {
    // build raw scanlines: filter byte (0) + RGBA rows
    let mut raw = Vec::with_capacity((w * h * 4 + h) as usize);
    for y in 0..h {
        raw.push(0u8);
        let start = (y * w * 4) as usize;
        raw.extend_from_slice(&rgba[start..start + (w * 4) as usize]);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec(&raw, 6);

    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // signature
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&png_chunk(b"IDAT", &compressed));
    png.extend_from_slice(&png_chunk(b"IEND", &[]));
    png
}

unsafe fn bitmap_to_png(bmp: HBITMAP) -> Option<Vec<u8>> {
    let (rgba, w, h) = hbitmap_to_pixels(bmp)?;
    Some(encode_png(&rgba, w, h))
}

// ================= overlay (region selection) =================
struct Overlay {
    hwnd: HWND,
    origin: (i32, i32),
    cur: (i32, i32),
    dragging: bool,
    cap: Capture,
    vx: i32,
    vy: i32,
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
                    let sub = crop_from_snapshot(ov.cap.hbmp, ov.vx, ov.vy, x1, y1, w, h);
                    copy_bitmap_to_clipboard(sub.hbmp);
                    DestroyWindow(hwnd);
                    open_pin(sub.w, sub.h, sub.hbmp);
                }
            });
            0
        }
        WM_KEYDOWN if wp as u32 == VK_ESCAPE as u32 => {
            OVERLAY.with(|o| { *o.borrow_mut() = None; });
            DestroyWindow(hwnd);
            0
        }
        WM_ERASEBKGND => 1, // eat background erase to avoid flicker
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
                    // double-buffer: draw everything into a memory DC
                    let mem = CreateCompatibleDC(hdc);
                    let bmp = CreateCompatibleBitmap(hdc, ov.cap.w, ov.cap.h);
                    let old = SelectObject(mem, bmp as HGDIOBJ);
                    // base snapshot
                    let src_dc = CreateCompatibleDC(hdc);
                    let old_src = SelectObject(src_dc, ov.cap.hbmp as HGDIOBJ);
                    BitBlt(mem, 0, 0, ov.cap.w, ov.cap.h, src_dc, 0, 0, SRCCOPY);
                    // invert everything outside selection
                    PatBlt(mem, 0, 0, ov.cap.w, y1, DSTINVERT);
                    PatBlt(mem, 0, y2, ov.cap.w, ov.cap.h - y2, DSTINVERT);
                    PatBlt(mem, 0, y1, x1, (y2 - y1).max(0), DSTINVERT);
                    PatBlt(mem, x2, y1, (ov.cap.w - x2).max(0), (y2 - y1).max(0), DSTINVERT);
                    // restore selection to original
                    BitBlt(mem, x1, y1, w, h, src_dc, x1, y1, SRCCOPY);
                    SelectObject(src_dc, old_src);
                    DeleteDC(src_dc);
                    // bright blue border
                    let fr = CreateSolidBrush(rgb(30, 120, 255));
                    let sel = RECT { left: x1, top: y1, right: x2, bottom: y2 };
                    FrameRect(mem, &sel, fr);
                    DeleteObject(fr);
                    // size text
                    let txt = format!("{} × {} px", w, h);
                    let wide: Vec<u16> = txt.encode_utf16().chain(Some(0)).collect();
                    let mut s = [0u16; 64];
                    let len = wide.len().min(s.len());
                    s[..len].copy_from_slice(&wide[..len]);
                    SetBkMode(mem, TRANSPARENT as i32);
                    SetTextColor(mem, rgb(255, 255, 255));
                    TextOutW(mem, x1 + 4, y1 + 4, s.as_ptr(), (len - 1) as i32);
                    // blit to screen in one shot
                    BitBlt(hdc, 0, 0, ov.cap.w, ov.cap.h, mem, 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                    DeleteObject(bmp);
                    DeleteDC(mem);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_DESTROY => {
            OVERLAY.with(|o| { *o.borrow_mut() = None; });
            0 // do NOT PostQuitMessage here; only the host window owns the loop
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn start_overlay() {
    let screen_w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let screen_h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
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
            vx,
            vy,
        });
    });
}

// ================= pinned image window =================
unsafe fn open_pin(w: i32, h: i32, hbmp: HBITMAP) {
    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    // store the bitmap for this pin window
    PIN_BMP.with(|p| {
        let dup = CopyImage(hbmp as HANDLE, IMAGE_BITMAP, 0, 0, LR_COPYRETURNORG);
        *p.borrow_mut() = Some(dup as HBITMAP);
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
    // size window to image, capped to a reasonable area
    let mut ww = w + 16;
    let mut wh = h + 16;
    let max_w = 900;
    let max_h = 700;
    if ww > max_w || wh > max_h {
        let scale = (max_w as f32 / ww as f32).min(max_h as f32 / wh as f32);
        ww = (ww as f32 * scale) as i32;
        wh = (wh as f32 * scale) as i32;
    }
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        wc.lpszClassName,
        w!("截图"),
        WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, ww, wh,
        null_mut(), null_mut(), hinst, null(),
    );
    ShowWindow(hwnd, SW_SHOW);
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut rc);
            let cw = rc.right;
            let ch = rc.bottom;
            PIN_BMP.with(|p| {
                if let Some(bmp) = *p.borrow() {
                    let mut bi: BITMAP = std::mem::zeroed();
                    GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut bi as *mut _ as *mut _);
                    let iw = bi.bmWidth;
                    let ih = bi.bmHeight;
                    let mem = CreateCompatibleDC(hdc);
                    let old = SelectObject(mem, bmp as HGDIOBJ);
                    // fit image into client area preserving aspect ratio
                    let scale = (cw as f32 / iw as f32).min(ch as f32 / ih as f32);
                    let dw = (iw as f32 * scale) as i32;
                    let dh = (ih as f32 * scale) as i32;
                    let dx = (cw - dw) / 2;
                    let dy = (ch - dh) / 2;
                    SetStretchBltMode(hdc, HALFTONE);
                    StretchBlt(hdc, dx, dy, dw, dh, mem, 0, 0, iw, ih, SRCCOPY);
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
            PIN_BMP.with(|p| {
                if let Some(bmp) = p.borrow_mut().take() {
                    DeleteObject(bmp as HGDIOBJ);
                }
            });
            0 // do NOT PostQuitMessage here
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ================= save dialog (real PNG) =================
unsafe fn save_dialog(hwnd: HWND) {
    let bmp_opt = PIN_BMP.with(|p| *p.borrow());
    let bmp = match bmp_opt {
        Some(b) => b,
        None => return,
    };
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
        if let Some(png) = bitmap_to_png(bmp) {
            let nul = file.iter().position(|&c| c == 0).unwrap_or(file.len());
            let path = std::ffi::OsString::from_wide(&file[..nul]);
            let _ = std::fs::write(path, png);
        }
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
                    IDM_EXIT => { DestroyWindow(hwnd); }
                    _ => {}
                }
            }
            0
        }
        WM_DESTROY => {
            UnregisterHotKey(hwnd, HOTKEY_ID);
            let mut nid = make_nid(hwnd);
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            PostQuitMessage(0); // only the host owns the message loop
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
