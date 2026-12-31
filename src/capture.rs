//! 屏幕抓取：把整个虚拟桌面（多屏）抓成 HBITMAP，并提供 HBITMAP <-> RGBA 缓冲互转。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }
use windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
use windows::Win32::UI::WindowsAndMessaging::{SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};

/// 一块抓下来的屏幕内容（拥有 HBITMAP 的生命周期）
pub struct CapturedBitmap {
    pub hbitmap: HBITMAP,
    pub width: i32,
    pub height: i32,
}

impl Drop for CapturedBitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.hbitmap.0));
        }
    }
}

/// 抓取整个虚拟屏幕（包含所有显示器）
pub fn capture_virtual_screen() -> Option<CapturedBitmap> {
    unsafe {
        let hdc_screen = GetDC(HWND::default());
        if hdc_screen.is_invalid() { return None; }
        let hdc_screen = hdc_screen;

        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);

        let mem_dc = CreateCompatibleDC(hdc_screen);
        let hbitmap = CreateCompatibleBitmap(hdc_screen, width, height);
        let old = SelectObject(mem_dc, hbitmap.into());

        // 用 CAPTUREBLT 把分层窗口也抓进来
        let ok = BitBlt(
            mem_dc,
            0,
            0,
            width,
            height,
            hdc_screen,
            left,
            top,
            SRCCOPY | CAPTUREBLT,
        );

        SelectObject(mem_dc, old);
        DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), hdc_screen);

        if ok.is_err() {
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            return None;
        }

        Some(CapturedBitmap {
            hbitmap,
            width,
            height,
        })
    }
}

pub fn virtual_left() -> i32 { unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) } }
pub fn virtual_top() -> i32 { unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) } }

/// 从 HBITMAP 取出 32 位 BGRA 像素缓冲（自底向上），返回 (buf, width, height)
pub unsafe fn hbitmap_to_bgra(hbitmap: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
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
    let mut bmp = BITMAP::default();
    if GetObjectW(
        hbitmap.into(),
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bmp as *mut _ as *mut _),
    ) == 0
    {
        return None;
    }
    bi.biWidth = bmp.bmWidth;
    bi.biHeight = -bmp.bmHeight; // 自顶向下
    let w = bmp.bmWidth;
    let h = bmp.bmHeight;
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let hdc = CreateCompatibleDC(HDC(std::ptr::null_mut()));
    let bmi = BITMAPINFO {
        bmiHeader: bi,
        bmiColors: [RGBQUAD::default()],
    };
    let res = GetDIBits(
        hdc,
        hbitmap,
        0,
        h as u32,
        Some(buf.as_mut_ptr() as *mut _),
        &bmi as *const _ as *mut _,
        DIB_RGB_COLORS,
    );
    DeleteDC(hdc);
    if res == 0 {
        return None;
    }
    Some((buf, w, h))
}

/// 由 BGRA 缓冲创建 HBITMAP（供置顶贴图窗口显示）
pub unsafe fn bgra_to_hbitmap(buf: &[u8], w: i32, h: i32) -> Option<HBITMAP> {
    let hdc = GetDC(HWND::default()).ok()?;
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let _ = ReleaseDC(HWND::default(), hdc);
    if bmp.is_invalid() {
        return None;
    }
    let mut bi = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: w,
        biHeight: -h,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };
    let bmi = BITMAPINFO {
        bmiHeader: bi,
        bmiColors: [RGBQUAD::default()],
    };
    let hdc2 = CreateCompatibleDC(HDC(std::ptr::null_mut()));
    let res = SetDIBits(
        hdc2,
        bmp,
        0,
        h as u32,
        buf.as_ptr() as *const _,
        &bmi as *const _ as *mut _,
        DIB_RGB_COLORS,
    );
    DeleteDC(hdc2);
    if res == 0 {
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        return None;
    }
    Some(bmp)
}
