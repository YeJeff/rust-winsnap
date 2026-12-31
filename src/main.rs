#![windows_subsystem = "windows"]
// Winsnap — lightweight Windows screenshot tool (windows-sys 0.59, raw bindings).
#![allow(non_snake_case)]

use std::cell::RefCell;
use std::os::windows::ffi::OsStringExt;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---------- windows-sys 不导出的 C 宏/老常量，自己定义 ----------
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

/// 遮罩深度：0=不压暗，255=全黑。嫌暗调小（80~100），嫌亮调大。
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

// 置顶窗/编辑器控件 ID
const ID_BTN_COPY: i32 = 20;
const ID_BTN_SAVE: i32 = 21;
const ID_BTN_UNDO: i32 = 22;
const ID_TOOL_PEN: i32 = 30;
const ID_TOOL_RECT: i32 = 31;
const ID_TOOL_ARROW: i32 = 32;
const ID_TOOL_TEXT: i32 = 33;

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
    static PINS: RefCell<Vec<PinDoc>> = const { RefCell::new(Vec::new()) };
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

// 一个置顶窗的文档状态：底图 + 标注图层 + 工具
struct PinDoc {
    hwnd: HWND,
    base: Capture,                 // 原始截图
    strokes: Vec<Stroke>,          // 标注笔画
    tool: i32,                     // 当前工具 ID
    color: u32,                    // 当前颜色 COLORREF
    drawing: bool,
    cur: (i32, i32),
    tmp: Option<Stroke>,            // 正在画的笔画
}

enum Stroke {
    Pen(u32, Vec<(i32, i32)>),
    Rect(u32, i32, i32, i32, i32),
    Arrow(u32, i32, i32, i32, i32),
    Text(u32, i32, i32, String),
}

// ================= DIB 位提取（PNG 保存 + 显示的基础）=================
/// 把 HBITMAP 取成 32bpp 自底向上的 BGRA 像素缓冲。
unsafe fn hbitmap_to_pixels(bmp: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
    let mut bi: BITMAP = std::mem::zeroed();
    if GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut bi as *mut _ as *mut _) == 0 {
        return None;
    }
    let (w, h) = (bi.bmWidth, bi.bmHeight);
    let screen = GetDC(null_mut());
    let dc = CreateCompatibleDC(screen);
    let old = SelectObject(dc, bmp as HGDIOBJ);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 负高度 = 自顶向下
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
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let ok = GetDIBits(dc, bmp, 0, h as u32, buf.as_mut_ptr() as *mut _, &mut bmi, DIB_RGB_COLORS);
    SelectObject(dc, old);
    DeleteDC(dc);
    ReleaseDC(null_mut(), screen);
    if ok == 0 { return None; }
    Some((buf, w, h))
}

/// 按 PNG 规范编码（真彩色 8bit + 逐行 filter 0 + crc32），无第三方依赖。
fn encode_png(w: i32, h: i32, bgra: &[u8]) -> Vec<u8> {
    fn chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend_from_slice(&(data.len() as u32).to_be_bytes());
        c.extend_from_slice(typ);
        c.extend_from_slice(data);
        let crc_in = [typ, data].concat();
        c.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        c
    }
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffffffffu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb88320 } else { crc >> 1 };
            }
        }
        !crc
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    out.extend_from_slice(&chunk(b"IHDR", &{
        let mut ih = Vec::new();
        ih.extend_from_slice(&(w as u32).to_be_bytes());
        ih.extend_from_slice(&(h as u32).to_be_bytes());
        ih.extend_from_slice(&[8, 2, 0, 0, 0]); // 8bit, truecolor, none, none, interlace
        ih
    }));
    let mut raw = Vec::with_capacity((h * (1 + w * 3)) as usize);
    for y in 0..h as usize {
        raw.push(0u8); // filter type 0
        for x in 0..w as usize {
            let i = (y * w as usize + x) * 4;
            raw.push(bgra[i + 2]); // R
            raw.push(bgra[i + 1]); // G
            raw.push(bgra[i]);     // B
        }
    }
    out.extend_from_slice(&chunk(b"IDAT", &miniz_oxide::deflate::compress_to_vec(&raw, 6)));
    out.extend_from_slice(&chunk(b"IEND", &[]));
    out
}

/// HBITMAP → PNG 字节（保存用）
unsafe fn bitmap_to_png(bmp: HBITMAP) -> Option<Vec<u8>> {
    let (px, w, h) = hbitmap_to_pixels(bmp)?;
    Some(encode_png(w, h, &px))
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
                        if ov.cur != (x, y) { ov.cur = (x, y); return true; }
                    }
                    false
                });
                if changed {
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
                let sub = crop_from_snapshot(&ov.cap, x1 - ov.vx, y1 - ov.vy, w, h);
                DestroyWindow(hwnd);
                copy_bitmap_to_clipboard(sub.hbmp);
                open_pin(sub);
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
            // 双缓冲：全画到内存 DC，最后一次性上屏
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut rc);
            let mem = CreateCompatibleDC(hdc);
            let msk = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
            let old = SelectObject(mem, msk as HGDIOBJ);
            OVERLAY.with(|o| {
                if let Some(ref ov) = *o.borrow() {
                    let x1 = ov.origin.0.min(ov.cur.0);
                    let y1 = ov.origin.1.min(ov.cur.1);
                    let x2 = ov.origin.0.max(ov.cur.0);
                    let y2 = ov.origin.1.max(ov.cur.1);
                    let w = x2 - x1;
                    let h = y2 - y1;
                    let src = CreateCompatibleDC(mem);
                    let os = SelectObject(src, ov.cap.hbmp as HGDIOBJ);
                    BitBlt(mem, 0, 0, ov.cap.w, ov.cap.h, src, 0, 0, SRCCOPY);
                    let brush = CreateSolidBrush(0x000000);
                    let mix = |r: RECT| {
                        if r.right > r.left && r.bottom > r.top { FillRect(mem, &r, brush); }
                    };
                    mix(RECT { left: 0, top: 0, right: ov.cap.w, bottom: y1 });
                    mix(RECT { left: 0, top: y2, right: ov.cap.w, bottom: ov.cap.h });
                    mix(RECT { left: 0, top: y1, right: x1, bottom: y2 });
                    mix(RECT { left: x2, top: y1, right: ov.cap.w, bottom: y2 });
                    DeleteObject(brush);
                    if w > 0 && h > 0 {
                        let fr = CreateSolidBrush(rgb(30, 120, 255));
                        FrameRect(mem, &RECT { left: x1, top: y1, right: x2, bottom: y2 }, fr);
                        DeleteObject(fr);
                        let txt = format!("{} × {} px", w, h);
                        let wide: Vec<u16> = txt.encode_utf16().chain(std::iter::once(0)).collect();
                        let mut buf = [0u16; 64];
                        let len = wide.len().min(buf.len());
                        buf[..len].copy_from_slice(&wide[..len]);
                        SetBkMode(mem, TRANSPARENT as i32);
                        SetTextColor(mem, rgb(255, 255, 255));
                        TextOutW(mem, x1 + 4, y1 + 4, buf.as_ptr(), (len - 1) as i32);
                    }
                    SelectObject(src, os);
                    DeleteDC(src);
                }
            });
            BitBlt(hdc, 0, 0, rc.right, rc.bottom, mem, 0, 0, SRCCOPY);
            SelectObject(mem, old);
            DeleteObject(msk);
            DeleteDC(mem);
            EndPaint(hwnd, &ps);
            0
        }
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

unsafe fn apply_dim(hwnd: HWND) {
    SetLayeredWindowAttributes(hwnd, 0, DIM, LWA_ALPHA);
}

// ================= 置顶贴图窗（含标注工具栏）=================
unsafe fn open_pin(cap: Capture) {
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

    // 窗高 = 图高 + 工具栏 40
    let cw = cap.w.max(200);
    let ch = cap.h + 40;
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST, wc.lpszClassName, w!("截图"),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME,
        CW_USEDEFAULT, CW_USEDEFAULT, cw, ch,
        null_mut(), null_mut(), hinst, null(),
    );
    // 工具栏按钮
    let mk = |id: i32, label: &str, x: i32| {
        CreateWindowExW(0, w!("BUTTON"), encode_w(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
            x, 4, 44, 28, hwnd, id as HMENU, hinst, null());
    };
    mk(ID_TOOL_PEN, "画笔", 6);
    mk(ID_TOOL_RECT, "矩形", 54);
    mk(ID_TOOL_ARROW, "箭头", 102);
    mk(ID_TOOL_TEXT, "文字", 150);
    mk(ID_BTN_UNDO, "撤销", 198);
    mk(ID_BTN_COPY, "复制", 250);
    mk(ID_BTN_SAVE, "保存", 298);

    PINS.with(|ps| ps.borrow_mut().push(PinDoc {
        hwnd, base: cap, strokes: Vec::new(), tool: ID_TOOL_PEN,
        color: rgb(230, 50, 50), drawing: false, cur: (0, 0), tmp: None,
    }));
    ShowWindow(hwnd, SW_SHOW);
}

/// 把底图 + 标注笔画合成画到 dc 的 (0,40) 起
unsafe fn render_pin(doc: &PinDoc, dc: HDC) {
    let src = CreateCompatibleDC(dc);
    let os = SelectObject(src, doc.base.hbmp as HGDIOBJ);
    BitBlt(dc, 0, 40, doc.base.w, doc.base.h, src, 0, 0, SRCCOPY);
    SelectObject(src, os);
    DeleteDC(src);

    let mut all = doc.strokes.clone();
    if let Some(ref t) = doc.tmp { all.push(t.clone()); }
    let draw_stroke = |dc: HDC, s: &Stroke| {
        match s {
            Stroke::Pen(c, pts) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c);
                let op = SelectObject(dc, pen as HGDIOBJ);
                for (i, &(px, py)) in pts.iter().enumerate() {
                    if i == 0 { MoveToEx(dc, px, py, null_mut()); }
                    else { LineTo(dc, px, py); }
                }
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Rect(c, x1, y1, x2, y2) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c);
                let op = SelectObject(dc, pen as HGDIOBJ);
                SetBkMode(dc, TRANSPARENT as i32);
                Rectangle(dc, *x1, *y1, *x2, *y2);
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Arrow(c, x1, y1, x2, y2) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c);
                let op = SelectObject(dc, pen as HGDIOBJ);
                MoveToEx(dc, *x1, *y1, null_mut()); LineTo(dc, *x2, *y2);
                // 箭头两撇
                let dx = (*x2 - *x1) as f32; let dy = (*y2 - *y1) as f32;
                let len = (dx * dx + dy * dy).sqrt();
                if len > 1.0 {
                    let ux = dx / len; let uy = dy / len;
                    let bl = (len * 0.25).max(8.0);
                    let bx = *x2 - ux * bl; let by = *y2 - uy * bl;
                    MoveToEx(dc, *x2, *y2, null_mut());
                    LineTo(dc, (bx - uy * bl * 0.6) as i32, (by + ux * bl * 0.6) as i32);
                    MoveToEx(dc, *x2, *y2, null_mut());
                    LineTo(dc, (bx + uy * bl * 0.6) as i32, (by - ux * bl * 0.6) as i32);
                }
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Text(c, x, y, t) => {
                let wide: Vec<u16> = t.encode_utf16().chain(std::iter::once(0)).collect();
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, *c);
                TextOutW(dc, *x, *y, wide.as_ptr(), (wide.len() - 1) as i32);
            }
        }
    };
    // 文字用默认字体
    let font = CreateFontW(20, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 0, 0, encode_w("Microsoft YaHei").as_ptr());
    let of = SelectObject(dc, font as HGDIOBJ);
    for s in &all { draw_stroke(dc, s); }
    SelectObject(dc, of); DeleteObject(font);
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let idx = PINS.with(|ps| ps.borrow().iter().position(|d| d.hwnd == hwnd));
    match msg {
        WM_COMMAND => {
            let id = (wp as i32) & 0xffff;
            PINS.with(|ps| {
                if let Some(i) = idx {
                    let d = &mut ps.borrow_mut()[i];
                    match id {
                        ID_TOOL_PEN | ID_TOOL_RECT | ID_TOOL_ARROW | ID_TOOL_TEXT => d.tool = id,
                        ID_BTN_UNDO => { d.strokes.pop(); }
                        ID_BTN_COPY => { copy_bitmap_to_clipboard(snapshot_pin(d)); }
                        ID_BTN_SAVE => { save_png_dialog(hwnd, snapshot_pin(d)); }
                        _ => {}
                    }
                }
            });
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDOWN => {
            let (mut x, mut y) = (get_x_lparam(lp), get_y_lparam(lp));
            if y < 40 { return DefWindowProcW(hwnd, msg, wp, lp); } // 工具栏区域交给按钮
            y -= 40;
            PINS.with(|ps| {
                if let Some(i) = idx {
                    let d = &mut ps.borrow_mut()[i];
                    d.drawing = true;
                    d.cur = (x, y);
                    d.tmp = match d.tool {
                        ID_TOOL_RECT => Some(Stroke::Rect(d.color, x, y, x, y)),
                        ID_TOOL_ARROW => Some(Stroke::Arrow(d.color, x, y, x, y)),
                        ID_TOOL_TEXT => {
                            let mut buf = [0u16; 256];
                            // 简易文本输入：弹输入框
                            let t = input_text(hwnd, "输入文字");
                            let _ = &mut buf;
                            d.drawing = false;
                            if !t.is_empty() {
                                d.strokes.push(Stroke::Text(d.color, x, y, t));
                            }
                            None
                        }
                        _ => Some(Stroke::Pen(d.color, vec![(x, y)])),
                    };
                }
            });
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let (mut x, mut y) = (get_x_lparam(lp), get_y_lparam(lp));
            y -= 40;
            let drawing = PINS.with(|ps| idx.and_then(|i| ps.borrow().get(i).map(|d| d.drawing)).unwrap_or(false));
            if drawing && (wp as u32 & MK_LBUTTON) != 0 {
                PINS.with(|ps| {
                    if let Some(i) = idx {
                        let d = &mut ps.borrow_mut()[i];
                        d.cur = (x, y);
                        match d.tmp.as_mut() {
                            Some(Stroke::Pen(_, pts)) => pts.push((x, y)),
                            Some(Stroke::Rect(_, _, _, x2, y2)) => { *x2 = x; *y2 = y; }
                            Some(Stroke::Arrow(_, _, _, x2, y2)) => { *x2 = x; *y2 = y; }
                            _ => {}
                        }
                    }
                });
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            ReleaseCapture();
            PINS.with(|ps| {
                if let Some(i) = idx {
                    let d = &mut ps.borrow_mut()[i];
                    if d.drawing { d.drawing = false; if let Some(t) = d.tmp.take() { d.strokes.push(t); } }
                }
            });
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(i) = idx {
                if let Some(d) = PINS.with(|p| p.borrow().get(i).cloned_base()) {
                    let _ = &d;
                }
            }
            PINS.with(|p| {
                if let Some(i) = idx {
                    let d = &p.borrow()[i];
                    render_pin(d, hdc);
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_RBUTTONUP => {
            let mut pt = POINT { x: get_x_lparam(lp), y: get_y_lparam(lp) };
            ClientToScreen(hwnd, &mut pt);
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, 1, w!("保存(&S)"));
            AppendMenuW(menu, MF_STRING, 2, w!("关闭(&C)"));
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, pt.x, pt.y, 0, hwnd, null());
            DestroyMenu(menu);
            if cmd == 1 {
                if let Some(i) = idx {
                    let bmp = PINS.with(|p| snapshot_pin(&p.borrow()[i]));
                    save_png_dialog(hwnd, bmp);
                }
            } else if cmd == 2 {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => { PINS.with(|p| p.borrow_mut().retain(|d| d.hwnd != hwnd)); 0 }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// 辅助：把某个 PinDoc 合成一张位图（复制/保存用）
unsafe fn snapshot_pin(d: &PinDoc) -> HBITMAP {
    let screen = GetDC(null_mut());
    let bmp = CreateCompatibleBitmap(screen, d.base.w, d.base.h);
    let dc = CreateCompatibleDC(screen);
    let old = SelectObject(dc, bmp as HGDIOBJ);
    // render_pin 假定从 y=40 画，这里偏移一下让它从 0 画
    let src = CreateCompatibleDC(dc);
    let os = SelectObject(src, d.base.hbmp as HGDIOBJ);
    BitBlt(dc, 0, 0, d.base.w, d.base.h, src, 0, 0, SRCCOPY);
    SelectObject(src, os); DeleteDC(src);
    // 标注笔画重画（底图已贴，y 偏移抵消）
    let mut all = d.strokes.clone();
    let draw = |dc: HDC, s: &Stroke| {
        match s {
            Stroke::Pen(c, pts) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c); let op = SelectObject(dc, pen as HGDIOBJ);
                for (i, &(px, py)) in pts.iter().enumerate() { if i == 0 { MoveToEx(dc, px, py, null_mut()); } else { LineTo(dc, px, py); } }
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Rect(c, x1, y1, x2, y2) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c); let op = SelectObject(dc, pen as HGDIOBJ);
                SetBkMode(dc, TRANSPARENT as i32); Rectangle(dc, *x1, *y1, *x2, *y2);
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Arrow(c, x1, y1, x2, y2) => {
                let pen = CreatePen(PS_SOLID as i32, 3, *c); let op = SelectObject(dc, pen as HGDIOBJ);
                MoveToEx(dc, *x1, *y1, null_mut()); LineTo(dc, *x2, *y2);
                SelectObject(dc, op); DeleteObject(pen);
            }
            Stroke::Text(c, x, y, t) => {
                let wide: Vec<u16> = t.encode_utf16().chain(std::iter::once(0)).collect();
                SetBkMode(dc, TRANSPARENT as i32); SetTextColor(dc, *c);
                TextOutW(dc, *x, *y, wide.as_ptr(), (wide.len() - 1) as i32);
            }
        }
    };
    let font = CreateFontW(20, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 0, 0, encode_w("Microsoft YaHei").as_ptr());
    let of = SelectObject(dc, font as HGDIOBJ);
    for s in &mut all { draw(dc, s); }
    SelectObject(dc, of); DeleteObject(font);
    SelectObject(dc, old); DeleteDC(dc); ReleaseDC(null_mut(), screen);
    bmp
}

unsafe fn input_text(hwnd: HWND, title: &str) -> String {
    // 用 GetWindowText 的简易做法：一个单行编辑框模态
    let hinst = STATE.get().unwrap().lock().unwrap().hinst as HINSTANCE;
    const ID_EDIT: i32 = 501; const ID_OK: i32 = 502;
    let dlg = CreateWindowExW(WS_EX_TOPMOST | WS_EX_DLGMODALFRAME, w!("WinsnapTextInput"),
        encode_w(title).as_ptr(), WS_CAPTION | WS_SYSMENU | WS_POPUP,
        CW_USEDEFAULT, CW_USEDEFAULT, 260, 130, hwnd, null_mut(), hinst, null());
    CreateWindowExW(0, w!("EDIT"), null(), WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32,
        12, 16, 232, 26, dlg, ID_EDIT as HMENU, hinst, null());
    CreateWindowExW(0, w!("BUTTON"), w!("确定"), WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
        90, 56, 80, 30, dlg, ID_OK as HMENU, hinst, null());
    ShowWindow(dlg, SW_SHOW);
    let mut got = String::new();
    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) != 0 {
        if msg.message == WM_COMMAND && (msg.wParam as i32 & 0xffff) == ID_OK {
            let mut b = [0u16; 256];
            let ed = GetDlgItem(dlg, ID_EDIT);
            let n = GetWindowTextW(ed, b.as_mut_ptr(), 256);
            got = String::from_utf16_lossy(&b[..n as usize]);
            DestroyWindow(dlg);
            break;
        }
        if msg.message == WM_DESTROY { break; }
        TranslateMessage(&msg); DispatchMessageW(&msg);
    }
    got
}

// ================= 剪贴板 =================
unsafe fn copy_bitmap_to_clipboard(bmp: HBITMAP) {
    let mut bi: BITMAP = std::mem::zeroed();
    GetObjectW(bmp as HGDIOBJ, std::mem::size_of::<BITMAP>() as i32, &mut bi as *mut _ as *mut _);
    if bi.bmWidth <= 0 || bi.bmHeight <= 0 { return; }
    let screen = GetDC(null_mut());
    let dup = CreateCompatibleBitmap(screen, bi.bmWidth, bi.bmHeight);
    let sdc = CreateCompatibleDC(screen);
    let ddc = CreateCompatibleDC(screen);
    let os = SelectObject(sdc, bmp as HGDIOBJ);
    let od = SelectObject(ddc, dup as HGDIOBJ);
    BitBlt(ddc, 0, 0, bi.bmWidth, bi.bmHeight, sdc, 0, 0, SRCCOPY);
    SelectObject(sdc, os); SelectObject(ddc, od);
    DeleteDC(sdc); DeleteDC(ddc); ReleaseDC(null_mut(), screen);
    if OpenClipboard(null_mut()) != 0 {
        let _ = EmptyClipboard();
        let r = SetClipboardData(CF_BITMAP, dup as HANDLE);
        CloseClipboard();
        if r.is_null() { DeleteObject(dup as HGDIOBJ); }
    } else {
        DeleteObject(dup as HGDIOBJ);
    }
}

// ================= PNG 保存 =================
unsafe fn save_png_dialog(hwnd: HWND, bmp: HBITMAP) {
    let png = match bitmap_to_png(bmp) { Some(p) => p, None => return };
    let ext = encode_w("png");
    let filter = encode_w("PNG 图片\0*.png\0所有文件\0*.*\0\0");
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
        let n = file.iter().position(|&c| c == 0).unwrap_or(file.len());
        let path = std::ffi::OsString::from_wide(&file[..n]);
        let _ = std::fs::write(path, &png);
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

// PinDoc 需要一个 clone 底图的小工具（给 WM_PAINT 用）
trait CloneBase { fn cloned_base(&self) -> PinDoc; }
impl CloneBase for PinDoc {
    fn cloned_base(&self) -> PinDoc {
        PinDoc {
            hwnd: self.hwnd, base: self.base, strokes: Vec::new(), tool: self.tool,
            color: self.color, drawing: false, cur: self.cur, tmp: None,
        }
    }
}
impl Clone for Stroke {
    fn clone(&self) -> Self {
        match self {
            Stroke::Pen(c, v) => Stroke::Pen(*c, v.clone()),
            Stroke::Rect(c, a, b, d, e) => Stroke::Rect(*c, *a, *b, *d, *e),
            Stroke::Arrow(c, a, b, d, e) => Stroke::Arrow(*c, *a, *b, *d, *e),
            Stroke::Text(c, x, y, t) => Stroke::Text(*c, *x, *y, t.clone()),
        }
    }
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

        // 注册输入框用的编辑框类（供 input_text）
        let cls_edit = encode_w("WinsnapTextInput");
        let mut wc2 = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, style: 0,
            lpfnWndProc: Some(DefWindowProcW), cbClsExtra: 0, cbWndExtra: 0,
            hInstance: hinst, hIcon: null_mut(), hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as HBRUSH, lpszMenuName: null(),
            lpszClassName: cls_edit.as_ptr(), hIconSm: null_mut(),
        };
        RegisterClassExW(&mut wc2);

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
