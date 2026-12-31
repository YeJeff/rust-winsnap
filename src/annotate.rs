//! 标注数据模型与渲染：划线、矩形框、文本、有向箭头。
//! 坐标均为「相对截图左上角的本地坐标」，便于编辑器与贴图窗口共用。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }

/// 标注颜色（BGRA，按 GDI 习惯存为 COLORREF: 0x00BBGGRR）
#[derive(Debug, Clone, Copy)]
pub struct Color(pub u32);

impl Color {
    pub const RED: Color = Color(0x000000FF);
    pub const YELLOW: Color = Color(0x0000FFFF);
    pub const GREEN: Color = Color(0x0000FF00);
    pub const BLUE: Color = Color(0x00FF0000);
    pub const WHITE: Color = Color(0x00FFFFFF);
    pub const BLACK: Color = Color(0x00000000);

    pub fn next_preset(self) -> Color {
        match self.0 {
            0x000000FF => Color::GREEN,
            0x0000FF00 => Color::BLUE,
            0x00FF0000 => Color::YELLOW,
            _ => Color::RED,
        }
    }
}

/// 一个标注元素
#[derive(Debug, Clone)]
pub enum Annotation {
    /// 自由画笔：一串点
    Pen { points: Vec<(i32, i32)>, color: Color, width: i32 },
    /// 矩形框：起点、终点（自动取正）
    Rect { x0: i32, y0: i32, x1: i32, y1: i32, color: Color, width: i32 },
    /// 有向箭头：起点 -> 终点
    Arrow { x0: i32, y0: i32, x1: i32, y1: i32, color: Color, width: i32 },
    /// 文本：锚点 + 内容
    Text { x: i32, y: i32, text: String, color: Color, size: i32 },
}

impl Annotation {
    /// 渲染到给定 DC（调用方负责设置背景模式等）
    pub unsafe fn draw(&self, hdc: HDC) {
        let pen = CreatePen(PS_SOLID.into(), self.width(), COLORREF(self.color().0));
        let old_pen = SelectObject(hdc, pen.into());
        let old_brush = SelectObject(hdc, HGDIOBJ(GetStockObject(NULL_BRUSH).0)).into();
        SetBkMode(hdc, TRANSPARENT);

        match self {
            Annotation::Pen { points, .. } => {
                if let Some(&(fx, fy)) = points.first() {
                    let _ = MoveToEx(hdc, fx, fy, None);
                    for &(x, y) in points.iter().skip(1) {
                        let _ = LineTo(hdc, x, y);
                    }
                    let _ = MoveToEx(hdc, fx, fy, None);
                    let _ = LineTo(hdc, fx, fy);
                }
            }
            Annotation::Rect { x0, y0, x1, y1, .. } => {
                let _ = Rectangle(hdc, *x0, *y0, *x1, *y1);
            }
            Annotation::Arrow { x0, y0, x1, y1, color, width } => {
                let _ = MoveToEx(hdc, *x0, *y0, None);
                let _ = LineTo(hdc, *x1, *y1);
                draw_arrow_head(hdc, *x0, *y0, *x1, *y1, color.0, *width);
            }
            Annotation::Text { x, y, text, color, size } => {
                let hfont = CreateFontW(
                    *size,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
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
                SetTextColor(hdc, COLORREF(color.0));
                let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = TextOutW(hdc, *x, *y, &wide);
                SelectObject(hdc, old_font);
                let _ = DeleteObject(HGDIOBJ(hfont.0));
            }
        }

        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
    }

    fn color(&self) -> Color {
        match self {
            Annotation::Pen { color, .. }
            | Annotation::Rect { color, .. }
            | Annotation::Arrow { color, .. }
            | Annotation::Text { color, .. } => *color,
        }
    }

    fn width(&self) -> i32 {
        match self {
            Annotation::Pen { width, .. }
            | Annotation::Rect { width, .. }
            | Annotation::Arrow { width, .. } => *width,
            Annotation::Text { .. } => 1,
        }
    }
}

/// 画箭头头部（两条短线构成 V 形）
unsafe fn draw_arrow_head(
    hdc: HDC,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: u32,
    width: i32,
) {
    let dx = (x1 - x0) as f32;
    let dy = (y1 - y0) as f32;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    // 垂直方向
    let px = -uy;
    let py = ux;
    let head_len = (6 + width * 2) as f32;
    let spread = 0.35f32;

    let base_x = x1 - ux * head_len;
    let base_y = y1 - uy * head_len;

    let lx = base_x + px * head_len * spread;
    let ly = base_y + py * head_len * spread;
    let rx = base_x - px * head_len * spread;
    let ry = base_y - py * head_len * spread;

    let pen = CreatePen(PS_SOLID.into(), width, COLORREF(color));
    let old = SelectObject(hdc, pen.into());
    let _ = MoveToEx(hdc, x1, y1, None);
    let _ = LineTo(hdc, lx as i32, ly as i32);
    let _ = MoveToEx(hdc, x1, y1, None);
    let _ = LineTo(hdc, rx as i32, ry as i32);
    SelectObject(hdc, old);
    let _ = DeleteObject(HGDIOBJ(pen.0));
}

/// 当前正在进行的工具类型
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tool {
    None,
    Pen,
    Rect,
    Arrow,
    Text,
}

pub fn draw(hdc: HDC, ann: &Annotation, ox: i32, oy: i32) {
    let color = ann.color().0;
    let w = ann.width();
    match ann {
        Annotation::Pen { points, .. } => {
            if points.len() < 2 { return; }
            let pen = CreatePen(PS_SOLID.into(), w, COLORREF(color));
            let old = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = MoveToEx(hdc, points[0].0 + ox, points[0].1 + oy, None);
            for p in &points[1..] { let _ = LineTo(hdc, p.0 + ox, p.1 + oy); }
            SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
        Annotation::Rect { x0, y0, x1, y1, .. } => {
            let pen = CreatePen(PS_SOLID.into(), w, COLORREF(color));
            let old = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = SelectObject(hdc, GetStockObject(NULL_BRUSH));
            let _ = Rectangle(hdc, (*x0).min(*x1) + ox, (*y0).min(*y1) + oy, (*x0).max(*x1) + ox, (*y0).max(*y1) + oy);
            SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
        Annotation::Arrow { x0, y0, x1, y1, .. } => {
            let pen = CreatePen(PS_SOLID.into(), w, COLORREF(color));
            let old = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = MoveToEx(hdc, *x0 + ox, *y0 + oy, None);
            let _ = LineTo(hdc, *x1 + ox, *y1 + oy);
            SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(pen.0));
            draw_arrow_head(hdc, *x0 + ox, *y0 + oy, *x1 + ox, *y1 + oy, color, w);
        }
        Annotation::Text { x, y, text, color, size } => {
            let font = CreateFontW(*size, 0, 0, 0, FW_NORMAL.into(), 0, 0, 0, DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, DEFAULT_QUALITY, DEFAULT_PITCH.into(), PCWSTR::null());
            let oldf = SelectObject(hdc, HGDIOBJ(font.0));
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(color.0));
            let wide: Vec<u16> = text.encode_utf16().collect();
            let _ = TextOutW(hdc, *x + ox, *y + oy, &wide);
            SelectObject(hdc, oldf);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
}
