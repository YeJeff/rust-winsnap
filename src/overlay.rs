//! 框选蒙层：全屏半透明窗口，鼠标拖拽选区，实时显示「宽 × 高 px」。
//! 返回选中的矩形（虚拟屏幕坐标）。ESC 取消返回 None。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }

use crate::winutil;
use crate::capture::CapturedBitmap;

const WM_SEL_DONE: u32 = WM_USER + 10;

struct OverlayState {
    cap: CapturedBitmap,
    origin_x: i32,
    origin_y: i32,
    dragging: bool,
    start: (i32, i32),
    cur: (i32, i32),
    result: Option<(i32, i32, i32, i32)>, // x, y, w, h（虚拟屏坐标）
    done: bool,
}

/// 弹出框选蒙层，阻塞直到用户选完或取消。
/// 返回 Some((vx, vy, w, h)) 表示选区，None 表示取消。
pub unsafe fn run_overlay(
    cap: CapturedBitmap,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> Option<(i32, i32, i32, i32)> {
    let hinstance = HINSTANCE(std::ptr::null_mut());
    let class_name = windows::w("WinsnapOverlay");

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(overlay_proc),
        hInstance: hinstance,
        hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
        hbrBackground: HBRUSH(std::ptr::null_mut()),
        lpszClassName: class_name,
        ..Default::default()
    };
    RegisterClassExW(&wc);

    let ex = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW;
    let hwnd = CreateWindowExW(
        ex,
        class_name,
        windows::w(""),
        WS_POPUP,
        vx,
        vy,
        vw,
        vh,
        None,
        None,
        hinstance,
        None,
    )
    .expect("create overlay window");

    let state = Box::new(OverlayState {
        cap,
        origin_x: vx,
        origin_y: vy,
        dragging: false,
        start: (0, 0),
        cur: (0, 0),
        result: None,
        done: false,
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

    SetLayeredWindowAttributes(hwnd, COLORREF(0), 200, LWA_ALPHA).ok();
    ShowWindow(hwnd, SW_SHOW);
    SetForegroundWindow(hwnd).ok();
    let _ = UpdateWindow(hwnd);

    // 消息循环
    let mut msg = MSG::default();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret == BOOL(0) || ret == BOOL(-1) {
            break;
        }
        let st = get_state(hwnd);
        if let Some(st) = st {
            if st.done {
                break;
            }
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState;
    let result = if st_ptr.is_null() {
        None
    } else {
        let st = Box::from_raw(st_ptr);
        st.result
    };
    let _ = DestroyWindow(hwnd);
    result
}

unsafe fn get_state(hwnd: HWND) -> Option<&'static mut OverlayState> {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState;
    if p.is_null() {
        None
    } else {
        Some(&mut *p)
    }
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            if let Some(st) = get_state(hwnd) {
                let x = winutil::loword(lparam.0 as u32) as i32;
                let y = winutil::hiword(lparam.0 as u32) as i32;
                st.dragging = true;
                st.start = (x, y);
                st.cur = (x, y);
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(st) = get_state(hwnd) {
                if st.dragging {
                    let x = winutil::loword(lparam.0 as u32) as i32;
                    let y = winutil::hiword(lparam.0 as u32) as i32;
                    st.cur = (x, y);
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(st) = get_state(hwnd) {
                if st.dragging {
                    st.dragging = false;
                    let _ = ReleaseCapture();
                    let x = winutil::loword(lparam.0 as u32) as i32;
                    let y = winutil::hiword(lparam.0 as u32) as i32;
                    let rx = st.start.0.min(x);
                    let ry = st.start.1.min(y);
                    let rw = (st.start.0 - x).abs();
                    let rh = (st.start.1 - y).abs();
                    if rw > 2 && rh > 2 {
                        st.result = Some((st.origin_x + rx, st.origin_y + ry, rw, rh));
                        st.done = true;
                        PostMessageW(hwnd, WM_SEL_DONE, WPARAM(0), LPARAM(0)).ok();
                    } else {
                        // 太小当作取消
                        st.done = true;
                        PostMessageW(hwnd, WM_SEL_DONE, WPARAM(0), LPARAM(0)).ok();
                    }
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                if let Some(st) = get_state(hwnd) {
                    st.result = None;
                    st.done = true;
                }
                PostMessageW(hwnd, WM_SEL_DONE, WPARAM(0), LPARAM(0)).ok();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(st) = get_state(hwnd) {
                let w = (st.cur.0 - st.start.0).abs();
                let h = (st.cur.1 - st.start.1).abs();
                let rx = st.start.0.min(st.cur.0);
                let ry = st.start.1.min(st.cur.1);

                // 用抓屏底图做背景，选区外压暗
                let mem = CreateCompatibleDC(hdc);
                let old = SelectObject(mem, st.cap.hbitmap.into());
                let _ = BitBlt(hdc, 0, 0, 4000, 4000, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteDC(mem);

                if st.dragging && w > 0 && h > 0 {
                    // 选区外压暗：四个矩形
                    let mut rgn_outer = CreateRectRgn(0, 0, 4000, 4000);
                    let rgn_sel = CreateRectRgn(rx, ry, rx + w, ry + h);
                    CombineRgn(rgn_outer, rgn_outer, rgn_sel, RGN_DIFF);
                    let brush = CreateSolidBrush(COLORREF(0x00505050));
                    FrameRgn(hdc, rgn_outer, brush, 1, 1);
                    FillRgn(hdc, rgn_outer, brush);
                    let _ = DeleteObject(HGDIOBJ(brush.0));
                    let _ = DeleteObject(HGDIOBJ(rgn_outer.0));
                    let _ = DeleteObject(HGDIOBJ(rgn_sel.0));

                    // 选区描边
                    let pen = CreatePen(PS_SOLID.into(), 1, COLORREF(0x0000FF00));
                    let op = SelectObject(hdc, pen.into());
                    let ob = SelectObject(hdc, HGDIOBJ(GetStockObject(NULL_BRUSH).0)).into());
                    let _ = Rectangle(hdc, rx, ry, rx + w, ry + h);
                    SelectObject(hdc, ob);
                    SelectObject(hdc, op);
                    let _ = DeleteObject(HGDIOBJ(pen.0));

                    // 尺寸标签
                    let label = format!("{} × {} px", w, h);
                    draw_label(hdc, rx, ry, &label);
                }
            }
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 在选区右上角画一个尺寸标签
unsafe fn draw_label(hdc: HDC, rx: i32, ry: i32, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let hfont = CreateFontW(
        15,
        0,
        0,
        0,
        FW_BOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        0,
        0,
        0,
        0,
        windows::w("Microsoft YaHei"),
    );
    let old_font = SelectObject(hdc, hfont.into());
    let mut rc = RECT::default();
    DrawTextW(
        hdc,
        &wide,
        &mut rc,
        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
    );
    let tw = rc.right - rc.left + 12;
    let th = rc.bottom - rc.top + 6;
    let lx = rx;
    let ly = if ry - th - 4 > 0 { ry - th - 4 } else { ry + 4 };

    let brush = CreateSolidBrush(COLORREF(0x00202020));
    let pen = CreatePen(PS_SOLID.into(), 1, COLORREF(0x0000FF00));
    let ob = SelectObject(hdc, brush.into());
    let op = SelectObject(hdc, pen.into());
    let _ = Rectangle(hdc, lx, ly, lx + tw, ly + th);
    SelectObject(hdc, ob);
    SelectObject(hdc, op);
    let _ = DeleteObject(HGDIOBJ(brush.0));
    let _ = DeleteObject(HGDIOBJ(pen.0));

    SetBkMode(hdc, TRANSPARENT);
    SetTextColor(hdc, COLORREF(0x00FFFFFF));
    let mut rc2 = RECT {
        left: lx + 6,
        top: ly + 3,
        right: lx + tw,
        bottom: ly + th,
    };
    let _ = DrawTextW(hdc, &wide, &mut rc2, DT_SINGLELINE | DT_NOPREFIX | DT_LEFT);
    SelectObject(hdc, old_font);
    let _ = DeleteObject(HGDIOBJ(hfont.0));
}

