//! 置顶贴图窗口：把一张位图钉在屏幕上，始终置顶。
//! - 左键拖动移动
//! - 滚轮缩放（0.1x ~ 8x，以鼠标位置为锚点）
//! - 右键菜单：保存 / 关闭

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }

use crate::capture::CapturedBitmap;
use crate::winutil::{hiword, loword};

const IDM_SAVE: usize = 2001;
const IDM_CLOSE: usize = 2002;

struct PinState {
    bmp: CapturedBitmap,
    scale: f32,
    dragging: bool,
    drag_off: (i32, i32),
    base_w: i32,
    base_h: i32,
    want_save: bool,
    closing: bool,
}

/// 在 (x, y) 处弹出一个置顶贴图窗口，阻塞直到关闭。
/// 返回 true 表示用户在右键菜单里选择了“保存”。
pub unsafe fn run_pin(bmp: CapturedBitmap, x: i32, y: i32) -> bool {
    let w = bmp.width;
    let h = bmp.height;
    let class_name = windows::w("WinsnapPin");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(pin_proc),
        hInstance: HINSTANCE(std::ptr::null_mut()),
        hCursor: LoadCursorW(None, IDC_SIZEALL).unwrap_or_default(),
        hbrBackground: HBRUSH(std::ptr::null_mut()),
        lpszClassName: class_name,
        ..Default::default()
    };
    RegisterClassExW(&wc);

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class_name,
        windows::w("贴图"),
        WS_POPUP,
        x,
        y,
        w,
        h,
        None,
        None,
        HINSTANCE(std::ptr::null_mut()),
        None,
    )
    .expect("create pin window");

    let state = Box::new(PinState {
        bmp,
        scale: 1.0,
        dragging: false,
        drag_off: (0, 0),
        base_w: w,
        base_h: h,
        want_save: false,
        closing: false,
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

    ShowWindow(hwnd, SW_SHOW);
    let _ = UpdateWindow(hwnd);

    let mut msg = MSG::default();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret == BOOL(0) || ret == BOOL(-1) {
            break;
        }
        let st = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
        if st.is_null() || (*st).closing {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let st = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
    let want_save = if st.is_null() { false } else { (*st).want_save };
    if !st.is_null() {
        let _ = Box::from_raw(st);
    }
    // 位图随 PinState 释放；置空 userdata 防止后续消息野访问
    let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    let _ = DestroyWindow(hwnd);
    want_save
}

unsafe fn st_mut(hwnd: HWND) -> Option<&'static mut PinState> {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut PinState;
    if p.is_null() {
        None
    } else {
        Some(&mut *p)
    }
}

unsafe extern "system" fn pin_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            if let Some(st) = st_mut(hwnd) {
                st.dragging = true;
                let x = loword(lparam.0 as u32) as i32;
                let y = hiword(lparam.0 as u32) as i32;
                st.drag_off = (x, y);
                let _ = SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(st) = st_mut(hwnd) {
                if st.dragging {
                    let x = loword(lparam.0 as u32) as i32;
                    let y = hiword(lparam.0 as u32) as i32;
                    let mut rc = RECT::default();
                    let _ = GetWindowRect(hwnd, &mut rc);
                    let nx = rc.left + (x - st.drag_off.0);
                    let ny = rc.top + (y - st.drag_off.1);
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        nx,
                        ny,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(st) = st_mut(hwnd) {
                st.dragging = false;
                let _ = ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            if let Some(st) = st_mut(hwnd) {
                let delta = hiword(wparam.0 as u32) as i16;
                let factor = if delta > 0 { 1.1f32 } else { 0.9f32 };
                let mut ns = st.scale * factor;
                if ns < 0.1 {
                    ns = 0.1;
                }
                if ns > 8.0 {
                    ns = 8.0;
                }
                st.scale = ns;
                let nw = (st.base_w as f32 * ns) as i32;
                let nh = (st.base_h as f32 * ns) as i32;
                // 以鼠标位置为锚点缩放
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                let mx = loword(lparam.0 as u32) as i32;
                let my = hiword(lparam.0 as u32) as i32;
                let rx = mx as f32 / st.base_w.max(1) as f32;
                let ry = my as f32 / st.base_h.max(1) as f32;
                let nx = rc.left + mx - (nw as f32 * rx) as i32;
                let ny = rc.top + my - (nh as f32 * ry) as i32;
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), nx, ny, nw, nh, SWP_NOACTIVATE);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // 弹出右键菜单
            let menu = CreatePopupMenu().unwrap();
            let _ = AppendMenuW(menu, MF_STRING, IDM_SAVE, windows::w("保存(&S)"));
            let _ = AppendMenuW(menu, MF_STRING, IDM_CLOSE, windows::w("关闭(&C)"));
            let mut pt = POINT { x: loword(lparam.0 as u32) as i32, y: hiword(lparam.0 as u32) as i32 };
            let _ = ClientToScreen(hwnd, &mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, 0, hwnd, None);
            let _ = DestroyMenu(menu);
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = loword(wparam.0 as u32) as usize;
            match id {
                IDM_SAVE => {
                    if let Some(st) = st_mut(hwnd) {
                        st.want_save = true;
                    }
                    PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).ok();
                }
                IDM_CLOSE => {
                    PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).ok();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(st) = st_mut(hwnd) {
                st.closing = true;
            }
            DestroyWindow(hwnd).ok();
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(st) = st_mut(hwnd) {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let mem = CreateCompatibleDC(hdc);
                let old = SelectObject(mem, st.bmp.hbitmap.into());
                let _ = SetStretchBltMode(hdc, HALFTONE);
                let _ = StretchBlt(
                    hdc, 0, 0, rc.right, rc.bottom,
                    mem, 0, 0, st.base_w, st.base_h, SRCCOPY,
                );
                SelectObject(mem, old);
                DeleteDC(mem);
            }
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

