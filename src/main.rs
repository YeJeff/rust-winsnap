// Winsnap — lightweight Windows screenshot tool.
// windows-rs 0.58 API. Single-file for consistency.
#![allow(non_snake_case)]

use std::sync::{Mutex, OnceLock};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize, serde::Serialize, Clone)]
struct Config {
    hotkey_vk: u32,
    hotkey_alt: bool,
    hotkey_ctrl: bool,
    hotkey_shift: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey_vk: 0x58, // 'X'
            hotkey_alt: true,
            hotkey_ctrl: false,
            hotkey_shift: false,
        }
    }
}

fn config_path() -> std::path::PathBuf {
    let mut p = std::env::var("APPDATA").map(std::path::PathBuf::from).unwrap_or_default();
    p.push("winsnap");
    let _ = std::fs::create_dir_all(&p);
    p.push("config.toml");
    p
}

fn load_config() -> Config {
    std::fs::read_to_string(config_path())
        .and_then(|s| toml::from_str(&s).map_err(|_| std::io::Error::other("toml")))
        .unwrap_or_else(|_| Config::default())
}

// ---------------------------------------------------------------------------
// Annotations
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    None,
    Pen,
    Rect,
    Arrow,
    Text,
}

#[derive(Clone)]
enum Shape {
    Pen(Vec<(i32, i32)>),
    Rect(i32, i32, i32, i32),
    Arrow(i32, i32, i32, i32),
    Text(i32, i32, String),
}

#[derive(Clone)]
struct Annotation {
    shape: Shape,
    color: u32, // 0x00BBGGR
    width: i32,
}

const COLORS: [u32; 6] = [
    0x0000FF, // red
    0x00FF00, // green
    0xFF0000, // blue
    0x00FFFF, // yellow
    0x000000, // black
    0xFFFFFF, // white
];

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

struct G {
    config: Config,
    editing: Option<EditSession>,
    pin_hwnds: Vec<HWND>,
}
static G: OnceLock<Mutex<G>> = OnceLock::new();

struct EditSession {
    bmp: HBITMAP,
    w: i32,
    h: i32,
    anns: Vec<Annotation>,
    tool: Tool,
    color_idx: usize,
    draft: Option<Annotation>,
    text_buf: String,
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

unsafe fn hbitmap_size(bmp: HBITMAP) -> (i32, i32) {
    let mut bi = BITMAP::default();
    GetObjectW(bmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bi as *mut _ as *mut _));
    (bi.bmWidth, bi.bmHeight)
}

/// Render original bitmap + annotations into `hdc` at offset (ox,oy).
unsafe fn render(hdc: HDC, bmp: HBITMAP, anns: &[Annotation], draft: Option<&Annotation>, ox: i32, oy: i32) {
    let mem = CreateCompatibleDC(hdc);
    let old = SelectObject(mem, bmp.into());
    let (w, h) = hbitmap_size(bmp);
    let _ = BitBlt(hdc, ox, oy, w, h, mem, 0, 0, SRCCOPY);

    let draw_one = |hdc: HDC, a: &Annotation| {
        let pen = CreatePen(PS_SOLID.into(), a.width, COLORREF(a.color));
        let hbr = CreateSolidBrush(COLORREF(a.color));
        let oldpen = SelectObject(hdc, pen.into());
        let oldbr = SelectObject(hdc, hbr.into());
        let _ = SetBkMode(hdc, TRANSPARENT);
        match &a.shape {
            Shape::Pen(pts) => {
                if pts.len() >= 2 {
                    let _ = MoveToEx(hdc, pts[0].0 + ox, pts[0].1 + oy, None);
                    for p in &pts[1..] {
                        let _ = LineTo(hdc, p.0 + ox, p.1 + oy);
                    }
                }
            }
            Shape::Rect(x1, y1, x2, y2) => {
                let _ = Rectangle(hdc, *x1 + ox, *y1 + oy, *x2 + ox, *y2 + oy);
            }
            Shape::Arrow(x1, y1, x2, y2) => {
                let (x1, y1, x2, y2) = (*x1 + ox, *y1 + oy, *x2 + ox, *y2 + oy);
                let _ = MoveToEx(hdc, x1, y1, None);
                let _ = LineTo(hdc, x2, y2);
                // arrow head
                let dx = (x2 - x1) as f32;
                let dy = (y2 - y1) as f32;
                let len = (dx * dx + dy * dy).sqrt();
                if len > 1.0 {
                    let ux = dx / len;
                    let uy = dy / len;
                    let hl = (6 + a.width * 2) as f32;
                    let bx = (x2 as f32 - ux * hl) as i32;
                    let by = (y2 as f32 - uy * hl) as i32;
                    let lx = (-uy * hl * 0.6) as i32;
                    let ly = (ux * hl * 0.6) as i32;
                    let _ = MoveToEx(hdc, x2, y2, None);
                    let _ = LineTo(hdc, bx + lx, by + ly);
                    let _ = MoveToEx(hdc, x2, y2, None);
                    let _ = LineTo(hdc, bx - lx, by - ly);
                }
            }
            Shape::Text(x, y, s) => {
                let lf = LOGFONTW {
                    lfHeight: 20,
                    lfCharSet: DEFAULT_CHARSET,
                    ..Default::default()
                };
                let font = CreateFontIndirectW(&lf);
                let oldf = SelectObject(hdc, font.into());
                let mut wide: Vec<u16> = s.encode_utf16().collect();
                wide.push(0);
                let _ = TextOutW(hdc, *x + ox, *y + oy, &wide);
                SelectObject(hdc, oldf);
                let _ = DeleteObject(font.into());
            }
        }
        SelectObject(hdc, oldpen);
        SelectObject(hdc, oldbr);
        let _ = DeleteObject(pen.into());
        let _ = DeleteObject(hbr.into());
    };

    for a in anns {
        draw_one(hdc, a);
    }
    if let Some(d) = draft {
        draw_one(hdc, d);
    }
    SelectObject(mem, old);
    let _ = DeleteDC(mem);
}

/// Composite original+annotations into a fresh HBITMAP (caller deletes).
unsafe fn composite_bmp(bmp: HBITMAP, anns: &[Annotation]) -> HBITMAP {
    let (w, h) = hbitmap_size(bmp);
    let screen = GetDC(None);
    let out = CreateCompatibleBitmap(screen, w, h);
    let mem = CreateCompatibleDC(screen);
    let old = SelectObject(mem, out.into());
    render(mem, bmp, anns, None, 0, 0);
    SelectObject(mem, old);
    let _ = DeleteDC(mem);
    let _ = ReleaseDC(None, screen);
    out
}

/// BGRA pixels of a bitmap (for PNG encode).
unsafe fn bmp_to_rgba(bmp: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
    let (w, h) = hbitmap_size(bmp);
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let old = SelectObject(mem, bmp.into());
    let mut bi = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h, // top-down
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let res = GetDIBits(
        mem,
        bmp,
        0,
        h as u32,
        Some(buf.as_mut_ptr() as *mut _),
        &mut bi as *mut _ as *mut BITMAPINFO,
        DIB_RGB_COLORS,
    );
    SelectObject(mem, old);
    let _ = DeleteDC(mem);
    let _ = ReleaseDC(None, screen);
    if res == 0 {
        return None;
    }
    // BGRA -> RGBA
    for px in buf.chunks_mut(4) {
        px.swap(0, 2);
    }
    Some((buf, w, h))
}

unsafe fn copy_bitmap_to_clipboard(bmp: HBITMAP) {
    if OpenClipboard(None).is_err() {
        return;
    }
    let _ = EmptyClipboard();
    // Duplicate so the clipboard owns its own handle (avoids double-free).
    let dup = CopyImage(HANDLE(bmp.0), IMAGE_BITMAP, 0, 0, LR_COPYRETURNORG);
    if !dup.is_invalid() {
        let _ = SetClipboardData(CF_BITMAP.0, dup);
    }
    let _ = CloseClipboard();
}

unsafe fn save_png_dialog(bmp: HBITMAP) {
    let (rgba, w, h) = match bmp_to_rgba(bmp) {
        Some(v) => v,
        None => return,
    };
    let img = match image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
        Some(i) => i,
        None => return,
    };
    let mut dlg = rfd::FileDialog::new()
        .add_filter("PNG", &["png"])
        .set_file_name("screenshot.png");
    if let Some(last) = LAST_DIR.get().and_then(|m| m.lock().ok()).and_then(|g| g.clone()) {
        dlg = dlg.set_directory(last);
    }
    if let Some(path) = dlg.save_file() {
        if let Some(dir) = path.parent() {
            if let Some(m) = LAST_DIR.get() {
                if let Ok(mut g) = m.lock() {
                    *g = Some(dir.to_path_buf());
                }
            }
        }
        let _ = img.save(path);
    }
}

static LAST_DIR: OnceLock<Mutex<Option<std::path::PathBuf>>> = OnceLock::new();

// ---------------------------------------------------------------------------
// Overlay (region selection)
// ---------------------------------------------------------------------------

static OVERLAY: OnceLock<Mutex<OverlayState>> = OnceLock::new();
#[derive(Default)]
struct OverlayState {
    dragging: bool,
    start: (i32, i32),
    cur: (i32, i32),
    origin: (i32, i32), // virtual screen origin
    vw: i32,
    vh: i32,
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let mut st = OVERLAY.get().unwrap().lock().unwrap();
            let x = GET_X_LPARAM(lp);
            let y = GET_Y_LPARAM(lp);
            st.dragging = true;
            st.start = (x, y);
            st.cur = (x, y);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = GET_X_LPARAM(lp);
            let y = GET_Y_LPARAM(lp);
            {
                let mut st = OVERLAY.get().unwrap().lock().unwrap();
                if st.dragging {
                    st.cur = (x, y);
                }
            }
            if GET_KEYSTATE_WPARAM(wp) & MK_LBUTTON != 0 {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let st = OVERLAY.get().unwrap().lock().unwrap();
            let (sx, sy) = st.start;
            let (cx, cy) = st.cur;
            let (ox, oy) = st.origin;
            drop(st);
            let x = sx.min(cx);
            let y = sy.min(cy);
            let w = (sx - cx).abs();
            let h = (sy - cy).abs();
            let _ = ShowWindow(hwnd, SW_HIDE);
            if w > 2 && h > 2 {
                capture_region(ox + x, oy + y, w, h);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let st = OVERLAY.get().unwrap().lock().unwrap();
            let (sx, sy) = st.start;
            let (cx, cy) = st.cur;
            let dragging = st.dragging;
            drop(st);
            if dragging {
                let x = sx.min(cx);
                let y = sy.min(cy);
                let w = (sx - cx).abs();
                let h = (sy - cy).abs();
                let bk = SetBkMode(hdc, TRANSPARENT as i32);
                let pen = CreatePen(PS_SOLID.into(), 1, COLORREF(0x00FF00));
                let oldp = SelectObject(hdc, pen.into());
                let _ = Rectangle(hdc, x, y, x + w, y + h);
                let label = format!("{} × {} px", w, h);
                let mut wide: Vec<u16> = label.encode_utf16().collect();
                wide.push(0);
                let _ = SetTextColor(hdc, COLORREF(0x00FF00));
                let _ = TextOutW(hdc, x, if y > 22 { y - 22 } else { y + 4 }, &wide);
                SelectObject(hdc, oldp);
                let _ = SetBkMode(hdc, bk);
                let _ = DeleteObject(pen.into());
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_KEYDOWN => {
            if wp.0 == VK_ESCAPE.0 as usize {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn start_overlay() {
    let screen = GetDC(None);
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
    let _ = ReleaseDC(None, screen);
    {
        let mut st = OVERLAY.get().unwrap().lock().unwrap();
        *st = OverlayState {
            dragging: false,
            start: (0, 0),
            cur: (0, 0),
            origin: (vx, vy),
            vw,
            vh,
        };
    }
    let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
    let cls = w!("WinsnapOverlay");
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: WNDPROC::new(Some(overlay_proc)),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_CROSS).unwrap(),
        lpszClassName: cls,
        hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        cls,
        w!(""),
        WS_POPUP,
        vx,
        vy,
        vw,
        vh,
        None,
        HMENU::default(),
        hinst,
        None,
    )
    .unwrap();
    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 90, LWA_ALPHA);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    let _ = SetCapture(hwnd);
}

unsafe fn capture_region(x: i32, y: i32, w: i32, h: i32) {
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, w, h);
    let old = SelectObject(mem, bmp.into());
    let _ = BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteDC(mem);
    let _ = ReleaseDC(None, screen);
    let dup = CopyImage(HANDLE(bmp.0), IMAGE_BITMAP, 0, 0, LR_COPYRETURNORG);
    let _ = DeleteObject(bmp.into());
    open_editor(HBITMAP(dup.0));
}

// ---------------------------------------------------------------------------
// Editor window
// ---------------------------------------------------------------------------

const ID_COPY: usize = 1;
const ID_SAVE: usize = 2;
const ID_PIN: usize = 3;
const ID_PEN: usize = 4;
const ID_RECT: usize = 5;
const ID_ARROW: usize = 6;
const ID_TEXT: usize = 7;
const ID_COLOR: usize = 8;
const ID_UNDO: usize = 9;
const ID_TEXTBOX: usize = 10;

unsafe fn open_editor(bmp: HBITMAP) {
    let (w, h) = hbitmap_size(bmp);
    let sess = EditSession {
        bmp,
        w,
        h,
        anns: Vec::new(),
        tool: Tool::None,
        color_idx: 0,
        draft: None,
        text_buf: String::new(),
    };
    let mut g = G.get().unwrap().lock().unwrap();
    g.editing = Some(sess);
    drop(g);

    let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
    let cls = w!("WinsnapEditor");
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: WNDPROC::new(Some(editor_proc)),
        hInstance: hinst,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
        lpszClassName: cls,
        hbrBackground: HBRUSH(GetStockObject(COLOR_BTNFACE).0),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let sw = GetSystemMetrics(SM_CXSCREEN);
    let sh = GetSystemMetrics(SM_CYSCREEN);
    let winw = (w + 20).min(sw - 40);
    let winh = (h + 70).min(sh - 80);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        cls,
        w!("截图编辑"),
        WS_OVERLAPPEDWINDOW,
        (sw - winw) / 2,
        (sh - winh) / 2,
        winw,
        winh,
        None,
        HMENU::default(),
        hinst,
        None,
    )
    .unwrap();

    let mkbtn = |x: i32, w: i32, id: usize, text: &str| {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(wide.as_ptr()),
            WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
            x,
            4,
            w,
            26,
            hwnd,
            HMENU(id as *mut _),
            hinst,
            None,
        )
        .unwrap()
    };
    let mut x = 6;
    for (id, t) in [
        (ID_COPY, "复制"),
        (ID_SAVE, "保存"),
        (ID_PIN, "贴图"),
        (ID_PEN, "画笔"),
        (ID_RECT, "矩形"),
        (ID_ARROW, "箭头"),
        (ID_TEXT, "文字"),
        (ID_COLOR, "颜色"),
        (ID_UNDO, "撤销"),
    ] {
        mkbtn(x, 56, id, t);
        x += 60;
    }
    // text input box
    CreateWindowExW(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL,
        x + 4,
        4,
        140,
        26,
        hwnd,
        HMENU(ID_TEXTBOX as *mut _),
        hinst,
        None,
    )
    .unwrap();

    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
}

unsafe extern "system" fn editor_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let g = G.get().unwrap();
    match msg {
        WM_COMMAND => {
            let id = LOWORD(wp.0 as u32) as usize;
            let mut gg = g.lock().unwrap();
            if let Some(sess) = gg.editing.as_mut() {
                match id {
                    ID_COPY => {
                        // composite is duplicated inside copy_bitmap_to_clipboard;
                        // we still own `c` here and must free it.
                        let c = composite_bmp(sess.bmp, &sess.anns);
                        copy_bitmap_to_clipboard(c);
                        let _ = DeleteObject(c.into());
                        let _ = DestroyWindow(hwnd);
                    }
                    ID_SAVE => {
                        let c = composite_bmp(sess.bmp, &sess.anns);
                        save_png_dialog(c);
                        let _ = DeleteObject(c.into());
                        let _ = DestroyWindow(hwnd);
                    }
                    ID_PIN => {
                        // pin window takes ownership of `c` and deletes it on WM_DESTROY.
                        let c = composite_bmp(sess.bmp, &sess.anns);
                        open_pin(c);
                        let _ = DestroyWindow(hwnd);
                    }
                    ID_PEN => sess.tool = Tool::Pen,
                    ID_RECT => sess.tool = Tool::Rect,
                    ID_ARROW => sess.tool = Tool::Arrow,
                    ID_TEXT => sess.tool = Tool::Text,
                    ID_COLOR => sess.color_idx = (sess.color_idx + 1) % COLORS.len(),
                    ID_UNDO => {
                        sess.anns.pop();
                    }
                    _ => {}
                }
            }
            drop(gg);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = GET_X_LPARAM(lp);
            let y = GET_Y_LPARAM(lp) - 36; // below toolbar
            let mut gg = g.lock().unwrap();
            if let Some(sess) = gg.editing.as_mut() {
                let color = COLORS[sess.color_idx];
                match sess.tool {
                    Tool::Pen => {
                        sess.draft = Some(Annotation {
                            shape: Shape::Pen(vec![(x, y)]),
                            color,
                            width: 3,
                        });
                    }
                    Tool::Rect => {
                        sess.draft = Some(Annotation {
                            shape: Shape::Rect(x, y, x, y),
                            color,
                            width: 3,
                        });
                    }
                    Tool::Arrow => {
                        sess.draft = Some(Annotation {
                            shape: Shape::Arrow(x, y, x, y),
                            color,
                            width: 3,
                        });
                    }
                    Tool::Text => {
                        // read textbox
                        let len = SendMessageW(
                            GetDlgItem(hwnd, ID_TEXTBOX as i32),
                            WM_GETTEXTLENGTH,
                            WPARAM(0),
                            LPARAM(0),
                        )
                        .0 as usize;
                        let mut buf = vec![0u16; len + 1];
                        SendMessageW(
                            GetDlgItem(hwnd, ID_TEXTBOX as i32),
                            WM_GETTEXT,
                            WPARAM(buf.len()),
                            LPARAM(buf.as_mut_ptr() as isize),
                        );
                        let s: String = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8 as char).collect();
                        if !s.is_empty() {
                            sess.anns.push(Annotation {
                                shape: Shape::Text(x, y, s),
                                color,
                                width: 3,
                            });
                        }
                    }
                    Tool::None => {}
                }
            }
            drop(gg);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if GET_KEYSTATE_WPARAM(wp) & MK_LBUTTON != 0 {
                let x = GET_X_LPARAM(lp);
                let y = GET_Y_LPARAM(lp) - 36;
                let mut gg = g.lock().unwrap();
                if let Some(sess) = gg.editing.as_mut() {
                    if let Some(d) = sess.draft.as_mut() {
                        match &mut d.shape {
                            Shape::Pen(v) => v.push((x, y)),
                            Shape::Rect(_, _, x2, y2) => {
                                *x2 = x;
                                *y2 = y;
                            }
                            Shape::Arrow(_, _, x2, y2) => {
                                *x2 = x;
                                *y2 = y;
                            }
                            _ => {}
                        }
                    }
                }
                drop(gg);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut gg = g.lock().unwrap();
            if let Some(sess) = gg.editing.as_mut() {
                if let Some(d) = sess.draft.take() {
                    sess.anns.push(d);
                }
            }
            drop(gg);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let gg = g.lock().unwrap();
            if let Some(sess) = gg.editing.as_ref() {
                render(hdc, sess.bmp, &sess.anns, sess.draft.as_ref(), 10, 36);
            }
            drop(gg);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            let mut gg = g.lock().unwrap();
            if let Some(sess) = gg.editing.take() {
                let _ = DeleteObject(sess.bmp.into());
            }
            drop(gg);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------------------
// Pin window
// ---------------------------------------------------------------------------

static PINCLS_REG: OnceLock<()> = OnceLock::new();

unsafe fn open_pin(bmp: HBITMAP) {
    PINCLS_REG.get_or_init(|| {
        let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: WNDPROC::new(Some(pin_proc)),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            lpszClassName: w!("WinsnapPin"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
    let (w, h) = hbitmap_size(bmp);
    let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        w!("WinsnapPin"),
        w!("贴图"),
        WS_POPUP | WS_VISIBLE,
        100,
        100,
        w,
        h,
        None,
        HMENU::default(),
        hinst,
        None,
    )
    .unwrap();
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, bmp.0 as isize);
    pin_set(hwnd, w, h);
    let mut g = G.get().unwrap().lock().unwrap();
    g.pin_hwnds.push(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
}

fn pin_get(hwnd: HWND) -> (i32, i32) {
    let k = hwnd.0 as isize;
    PIN_SIZES
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|v| v.iter().find(|(h, _, _)| *h == k).map(|&(_, w, h)| (w, h)))
        .unwrap_or((200, 150))
}
fn pin_set(hwnd: HWND, w: i32, h: i32) {
    let k = hwnd.0 as isize;
    if let Some(m) = PIN_SIZES.get() {
        if let Ok(mut v) = m.lock() {
            if let Some(e) = v.iter_mut().find(|(hh, _, _)| *hh == k) {
                e.1 = w;
                e.2 = h;
            } else {
                v.push((k, w, h));
            }
        }
    }
}

unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let bmp = HBITMAP(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
            let mem = CreateCompatibleDC(hdc);
            let old = SelectObject(mem, bmp.into());
            let (w, h) = hbitmap_size(bmp);
            let (pw, ph) = pin_get(hwnd);
            let _ = SetStretchBltMode(hdc, HALFTONE);
            let _ = StretchBlt(hdc, 0, 0, pw, ph, mem, 0, 0, w, h, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteDC(mem);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let _ = ReleaseCapture();
            let _ = SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = (wp.0 as i32) >> 16;
            let factor = if delta > 0 { 1.1 } else { 1.0 / 1.1 };
            let (cw, ch) = pin_get(hwnd);
            let nw = (cw as f32 * factor).clamp(40.0, 4000.0) as i32;
            let nh = (ch as f32 * factor).clamp(40.0, 4000.0) as i32;
            pin_set(hwnd, nw, nh);
            let _ = SetWindowPos(hwnd, None, 0, 0, nw, nh, SWP_NOMOVE | SWP_NOZORDER);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let menu = CreatePopupMenu().unwrap();
            let _ = AppendMenuW(menu, MF_STRING, PIN_SAVE, w!("保存(&S)"));
            let _ = AppendMenuW(menu, MF_STRING, PIN_CLOSE, w!("关闭(&C)"));
            let mut pt = POINT { x: 0, y: 0 };
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
            let _ = DestroyMenu(menu);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = LOWORD(wp.0 as u32) as usize;
            if id == PIN_SAVE {
                let bmp = HBITMAP(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
                save_png_dialog(bmp);
            } else if id == PIN_CLOSE {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let bmp = HBITMAP(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut _);
            let _ = DeleteObject(bmp.into());
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
const PIN_SAVE: usize = 101;
const PIN_CLOSE: usize = 102;

static PIN_SIZES: OnceLock<Mutex<Vec<(isize, i32, i32)>>> = OnceLock::new();

// ---------------------------------------------------------------------------
// Tray + main
// ---------------------------------------------------------------------------

const WM_TRAY: u32 = WM_APP + 1;
const IDM_CAP: usize = 20;
const IDM_SETTINGS: usize = 21;
const IDM_EXIT: usize = 22;

unsafe fn add_tray(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        ..Default::default()
    };
    nid.hIcon = LoadIconW(None, IDI_APPLICATION).unwrap();
    let tip: Vec<u16> = "Winsnap 截图 (Alt+X)".encode_utf16().chain(std::iter::once(0)).collect();
    nid.szTip[..tip.len()].copy_from_slice(&tip);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            start_overlay();
            LRESULT(0)
        }
        WM_TRAY => {
            let lo = LOWORD(lp.0 as u32) as u32;
            if lo == WM_RBUTTONUP || lo == WM_LBUTTONUP {
                let menu = CreatePopupMenu().unwrap();
                let _ = AppendMenuW(menu, MF_STRING, IDM_CAP, w!("截图(&C)\tAlt+X"));
                let _ = AppendMenuW(menu, MF_STRING, IDM_SETTINGS, w!("设置快捷键(&S)"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, w!(""));
                let _ = AppendMenuW(menu, MF_STRING, IDM_EXIT, w!("退出(&Q)"));
                let mut pt = POINT { x: 0, y: 0 };
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
                let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
                let _ = DestroyMenu(menu);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = LOWORD(wp.0 as u32) as usize;
            match id {
                IDM_CAP => start_overlay(),
                IDM_SETTINGS => {
                    let msg: Vec<u16> = "快捷键配置保存在 %APPDATA%\\winsnap\\config.toml。\n修改 hotkey_vk（虚拟键码）与 hotkey_alt/ctrl/shift 后重启程序。".encode_utf16().chain(std::iter::once(0)).collect();
                    let title: Vec<u16> = "Winsnap 快捷键".encode_utf16().chain(std::iter::once(0)).collect();
                    let _ = MessageBoxW(hwnd, PCWSTR(msg.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONINFORMATION);
                }
                IDM_EXIT => {
                    let _ = DestroyWindow(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn main() {
    let _ = G.set(Mutex::new(G {
        config: load_config(),
        editing: None,
        pin_hwnds: Vec::new(),
    }));
    let _ = OVERLAY.set(Mutex::new(OverlayState::default()));
    let _ = LAST_DIR.set(Mutex::new(None));
    let _ = PIN_SIZES.set(Mutex::new(Vec::new()));

    unsafe {
        let hinst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
        let cls = w!("WinsnapHost");
        let wc = WNDCLASSW {
            lpfnWndProc: WNDPROC::new(Some(main_proc)),
            hInstance: hinst,
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            w!("Winsnap"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            HMENU::default(),
            hinst,
            None,
        )
        .unwrap();

        add_tray(hwnd);

        let cfg = G.get().unwrap().lock().unwrap().config.clone();
        let mut mods = HOT_KEY_MODIFIERS(0);
        if cfg.hotkey_alt {
            mods |= MOD_ALT;
        }
        if cfg.hotkey_ctrl {
            mods |= MOD_CONTROL;
        }
        if cfg.hotkey_shift {
            mods |= MOD_SHIFT;
        }
        let _ = RegisterHotKey(hwnd, 1, mods, cfg.hotkey_vk);

        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0);
            match r {
                Ok(BOOL(0)) => break,
                Ok(_) => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                Err(_) => break,
            }
        }
    }
}
