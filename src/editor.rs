//! 标注编辑器：显示裁剪后的截图，顶部工具栏提供
//! 复制 / 保存 / 贴图 / 画笔 / 矩形框 / 文本 / 箭头 / 颜色 / 撤销。
//! 关闭时通过回调把「合成后的最终图 + 用户动作」交回。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }

use crate::annotate::{Annotation, Color, Tool};
use crate::winutil;
use crate::capture::CapturedBitmap;

/// 用户在编辑器里选择的收尾动作
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditAction {
    Copy,
    Save,
    Pin,
    Cancel,
}

/// 编辑器产出：最终合成位图 + 动作
pub struct EditOutcome {
    pub action: EditAction,
    pub bitmap: Option<CapturedBitmap>,
}

const BTN_HEIGHT: i32 = 40;

struct EditorState {
    /// 裁剪后的截图（本地坐标，左上角为 0,0）
    base: CapturedBitmap,
    annotations: Vec<Annotation>,
    tool: Tool,
    color: Color,
    drawing: bool,
    draft: Option<Annotation>,
    text_input: Option<(i32, i32)>, // 待输入文本的锚点
    text_buf: String,
    action: EditAction,
    finished: bool,
}

// 工具栏按钮定义
const TOOLBAR: &[(&str, u32)] = &[
    ("复制", 1001),
    ("保存", 1002),
    ("贴图", 1003),
    ("画笔", 1010),
    ("框", 1011),
    ("箭头", 1012),
    ("文本", 1013),
    ("颜色", 1014),
    ("撤销", 1015),
    ("完成", 1099),
];

pub unsafe fn run_editor(
    full: &CapturedBitmap,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> EditOutcome {
    // 先从全屏图裁剪出选区
    let base_crop = crop_bitmap(full, vx, vy, vw, vh).unwrap();

    let hinstance = HINSTANCE(std::ptr::null_mut());
    let class_name = windows::w("WinsnapEditor");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(editor_proc),
        hInstance: hinstance,
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH(((COLOR_BTNFACE.0 as u32 + 1)) as isize),
        lpszClassName: class_name,
        ..Default::default()
    };
    RegisterClassExW(&wc);

    // 窗口大小：贴着选区，顶部留工具栏
    let x = vx;
    let y = vy - BTN_HEIGHT;
    let w = vw.max(360);
    let h = vh + BTN_HEIGHT;

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class_name,
        windows::w("截图编辑"),
        WS_POPUP | WS_CAPTION | WS_SYSMENU,
        x,
        y.max(0),
        w,
        h,
        None,
        None,
        hinstance,
        None,
    )
    .expect("create editor window");

    let state = Box::new(EditorState {
        base: base_crop,
        annotations: Vec::new(),
        tool: Tool::None,
        color: Color::RED,
        drawing: false,
        draft: None,
        text_input: None,
        text_buf: String::new(),
        action: EditAction::Cancel,
        finished: false,
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);

    // 创建工具栏按钮
    let mut bx = 6;
    for &(label, id) in TOOLBAR {
        let wl = winutil::wide(label);
        let wid = if label == "颜色" { 56 } else { 48 };
        CreateWindowExW(
            0,
            windows::w("BUTTON"),
            wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
            bx,
            6,
            wid,
            BTN_HEIGHT - 12,
            hwnd,
            Some(HMENU(id as usize as *mut _)),
            hinstance,
            None,
        )
        .ok();
        bx += wid + 4;
    }

    ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);

    let mut msg = MSG::default();
    loop {
        let ret = GetMessageW(&mut msg, None, 0, 0);
        if ret == BOOL(0) || ret == BOOL(-1) {
            break;
        }
        let st = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut EditorState;
        if !st.is_null() && (*st).finished {
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    // 取状态、合成最终图
    let st_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut EditorState;
    let outcome = if st_ptr.is_null() {
        EditOutcome { action: EditAction::Cancel, bitmap: None }
    } else {
        let st = Box::from_raw(st_ptr);
        let final_bmp = if st.action == EditAction::Cancel {
            None
        } else {
            compose_final(&st)
        };
        EditOutcome { action: st.action, bitmap: final_bmp }
    };
    let _ = DestroyWindow(hwnd);
    outcome
}

/// 裁剪出选区位图
unsafe fn crop_bitmap(
    full: &CapturedBitmap,
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
) -> Option<CapturedBitmap> {
    let hdc = GetDC(HWND::default()).ok()?;
    let dst = CreateCompatibleBitmap(hdc, vw, vh);
    let src_dc = CreateCompatibleDC(hdc);
    let dst_dc = CreateCompatibleDC(hdc);
    let old_s = SelectObject(src_dc, full.hbitmap.into());
    let old_d = SelectObject(dst_dc, dst.into());
    let _ = BitBlt(dst_dc, 0, 0, vw, vh, src_dc, vx, vy, SRCCOPY);
    SelectObject(src_dc, old_s);
    SelectObject(dst_dc, old_d);
    DeleteDC(src_dc);
    DeleteDC(dst_dc);
    let _ = ReleaseDC(HWND::default(), hdc);
    Some(CapturedBitmap { hbitmap: dst, width: vw, height: vh })
}

/// 把底图和所有标注合成到一张新位图
fn compose_final(st: &EditorState) -> Option<CapturedBitmap> {
    unsafe {
        let w = st.base.width;
        let h = st.base.height;
        let hdc = GetDC(HWND::default()).ok()?;
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let mem = CreateCompatibleDC(hdc);
        let old = SelectObject(mem, bmp.into());
        // 画底图
        let src_dc = CreateCompatibleDC(hdc);
        let old_s = SelectObject(src_dc, st.base.hbitmap.into());
        let _ = BitBlt(mem, 0, 0, w, h, src_dc, 0, 0, SRCCOPY);
        SelectObject(src_dc, old_s);
        DeleteDC(src_dc);
        // 画标注
        for ann in &st.annotations {
            ann.draw(mem);
        }
        if let Some(d) = &st.draft {
            d.draw(mem);
        }
        SelectObject(mem, old);
        DeleteDC(mem);
        let _ = ReleaseDC(HWND::default(), hdc);
        Some(CapturedBitmap { hbitmap: bmp, width: w, height: h })
    }
}

unsafe fn st_mut(hwnd: HWND) -> Option<&'static mut EditorState> {
    let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut EditorState;
    if p.is_null() {
        None
    } else {
        Some(&mut *p)
    }
}

unsafe extern "system" fn editor_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = winutil::loword(wparam.0 as u32) as u32;
            if let Some(st) = st_mut(hwnd) {
                match id {
                    1001 => { finish_with(hwnd, st, EditAction::Copy); }
                    1002 => { finish_with(hwnd, st, EditAction::Save); }
                    1003 => { finish_with(hwnd, st, EditAction::Pin); }
                    1010 => st.tool = Tool::Pen,
                    1011 => st.tool = Tool::Rect,
                    1012 => st.tool = Tool::Arrow,
                    1013 => {
                        st.tool = Tool::Text;
                        st.text_input = Some((20, 20));
                        st.text_buf.clear();
                    }
                    1014 => st.color = st.color.next_preset(),
                    1015 => { st.annotations.pop(); }
                    1099 => { finish_with(hwnd, st, EditAction::Copy); }
                    _ => {}
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if let Some(st) = st_mut(hwnd) {
                let (x, y) = client_pt(st, lparam);
                if y < 0 {
                    return LRESULT(0); // 点在工具栏区域
                }
                match st.tool {
                    Tool::Pen => {
                        st.drawing = true;
                        st.draft = Some(Annotation::Pen {
                            points: vec![(x, y)],
                            color: st.color,
                            width: 3,
                        });
                    }
                    Tool::Rect | Tool::Arrow => {
                        st.drawing = true;
                        let t = st.tool;
                        let a = match t {
                            Tool::Rect => Annotation::Rect {
                                x0: x, y0: y, x1: x, y1: y, color: st.color, width: 3,
                            },
                            _ => Annotation::Arrow {
                                x0: x, y0: y, x1: x, y1: y, color: st.color, width: 3,
                            },
                        };
                        st.draft = Some(a);
                    }
                    Tool::Text => {
                        if let Some(_) = st.text_input.take() {
                            // 提交当前输入
                            if !st.text_buf.is_empty() {
                                let txt = st.text_buf.clone();
                                st.annotations.push(Annotation::Text {
                                    x, y, text: txt, color: st.color, size: 18,
                                });
                            }
                            st.text_input = None;
                            st.tool = Tool::None;
                        } else {
                            st.text_input = Some((x, y));
                            st.text_buf.clear();
                        }
                    }
                    Tool::None => {}
                }
                let _ = SetCapture(hwnd);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(st) = st_mut(hwnd) {
                if st.drawing {
                    let (x, y) = client_pt(st, lparam);
                    match (&mut st.draft, st.tool) {
                        (Some(Annotation::Pen { points, .. }), _) => points.push((x, y)),
                        (Some(Annotation::Rect { x1, y1, .. }), Tool::Rect) => {
                            *x1 = x; *y1 = y;
                        }
                        (Some(Annotation::Arrow { x1, y1, .. }), Tool::Arrow) => {
                            *x1 = x; *y1 = y;
                        }
                        _ => {}
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(st) = st_mut(hwnd) {
                if st.drawing {
                    st.drawing = false;
                    let _ = ReleaseCapture();
                    if let Some(d) = st.draft.take() {
                        st.annotations.push(d);
                    }
                    st.tool = Tool::None;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(st) = st_mut(hwnd) {
                if st.text_input.is_some() {
                    let ch = wparam.0 as u32;
                    if ch == 8 {
                        st.text_buf.pop();
                    } else if ch == 13 {
                        if let Some((x, y)) = st.text_input.take() {
                            if !st.text_buf.is_empty() {
                                let txt = st.text_buf.clone();
                                st.annotations.push(Annotation::Text {
                                    x, y, text: txt, color: st.color, size: 18,
                                });
                            }
                        }
                        st.tool = Tool::None;
                    } else if ch >= 32 {
                        st.text_buf.push(ch as u8 as char);
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == VK_ESCAPE.0 as usize {
                if let Some(st) = st_mut(hwnd) {
                    st.action = EditAction::Cancel;
                    st.finished = true;
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if let Some(st) = st_mut(hwnd) {
                st.action = EditAction::Cancel;
                st.finished = true;
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(st) = st_mut(hwnd) {
                // 工具栏底色
                let _ = FillRect(hdc, &RECT { left: 0, top: 0, right: 4000, bottom: BTN_HEIGHT },
                    HBRUSH(((COLOR_BTNFACE.0 as u32 + 1)) as isize));
                // 底图
                let mem = CreateCompatibleDC(hdc);
                let old = SelectObject(mem, st.base.hbitmap.into());
                let _ = BitBlt(hdc, 0, BTN_HEIGHT, st.base.width, st.base.height, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteDC(mem);
                // 标注
                let old_org = OffsetWindowOrgEx(hdc, 0, -BTN_HEIGHT, None);
                for ann in &st.annotations {
                    ann.draw(hdc);
                }
                if let Some(d) = &st.draft {
                    d.draw(hdc);
                }
                let mut dummy = POINT::default();
                OffsetWindowOrgEx(hdc, 0, -old_org, Some(&mut dummy));
                // 正在输入文本的光标提示
                if let Some((tx, ty)) = st.text_input {
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, COLORREF(st.color.0));
                    let mut rc = RECT { left: tx, top: ty + BTN_HEIGHT, right: tx + 300, bottom: ty + BTN_HEIGHT + 24 };
                    let wide: Vec<u16> = format!("{}_", st.text_buf).encode_utf16().chain(std::iter::once(0)).collect();
                    let _ = DrawTextW(hdc, &wide, &mut rc, DT_SINGLELINE | DT_NOPREFIX);
                }
            }
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn finish_with(hwnd: HWND, st: &mut EditorState, action: EditAction) {
    st.action = action;
    st.finished = true;
    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
}

/// 把客户区坐标转成相对截图的本地坐标（去掉工具栏高度）
unsafe fn client_pt(_st: &EditorState, lparam: LPARAM) -> (i32, i32) {
    let x = winutil::loword(lparam.0 as u32) as i32;
    let y = winutil::hiword(lparam.0 as u32) as i32;
    (x, y - BTN_HEIGHT)
}
