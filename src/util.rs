//! 工具：HBITMAP -> PNG 存盘、复制到剪贴板、保存文件对话框、设置快捷键对话框。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::hbitmap_to_bgra;

/// 把位图复制到系统剪贴板（CF_BITMAP + DIB）
pub unsafe fn copy_bitmap_to_clipboard(hbitmap: HBITMAP) -> bool {
    if OpenClipboard(Some(HWND::default())).is_err() {
        return false;
    }
    let _ = EmptyClipboard();
    // 复制一份位图交给剪贴板管理
    let copy = copy_hbitmap(hbitmap);
    if let Some(c) = copy {
        let _ = SetClipboardData(CF_BITMAP.0, c.into());
    }
    CloseClipboard().ok();
    copy.is_some()
}

unsafe fn copy_hbitmap(src: HBITMAP) -> Option<HBITMAP> {
    let mut bmp = BITMAP::default();
    if GetObjectW(
        src.into(),
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bmp as *mut _ as *mut _),
    ) == 0
    {
        return None;
    }
    let hdc = GetDC(HWND::default()).ok()?;
    let dst = CreateCompatibleBitmap(hdc, bmp.bmWidth, bmp.bmHeight);
    let sdc = CreateCompatibleDC(hdc);
    let ddc = CreateCompatibleDC(hdc);
    let os = SelectObject(sdc, src.into());
    let od = SelectObject(ddc, dst.into());
    let _ = BitBlt(ddc, 0, 0, bmp.bmWidth, bmp.bmHeight, sdc, 0, 0, SRCCOPY);
    SelectObject(sdc, os);
    SelectObject(ddc, od);
    DeleteDC(sdc);
    DeleteDC(ddc);
    let _ = ReleaseDC(HWND::default(), hdc);
    Some(dst)
}

/// 弹出保存对话框并把位图存为 PNG，返回是否成功
pub unsafe fn save_bitmap_png(hbitmap: HBITMAP, last_dir: &mut Option<String>) -> bool {
    // 先取像素
    let (buf, w, h) = match hbitmap_to_bgra(hbitmap) {
        Some(v) => v,
        None => return false,
    };
    // BGRA -> RGBA
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for i in 0..(w * h) as usize {
        rgba[i * 4] = buf[i * 4 + 2];
        rgba[i * 4 + 1] = buf[i * 4 + 1];
        rgba[i * 4 + 2] = buf[i * 4];
        rgba[i * 4 + 3] = 255;
    }
    let img = match image::RgbaImage::from_raw(w as u32, h as u32, rgba) {
        Some(im) => im,
        None => return false,
    };

    // 保存对话框
    let path = match pick_save_path(last_dir) {
        Some(p) => p,
        None => return false,
    };
    // 记住目录
    if let Some(parent) = std::path::Path::new(&path).parent() {
        *last_dir = Some(parent.to_string_lossy().into_owned());
    }
    image::save_buffer(&path, img.as_raw(), img.width(), img.height(), image::ColorType::Rgba8)
        .is_ok()
}

/// 使用 GetSaveFileName 弹保存对话框
unsafe fn pick_save_path(last_dir: &mut Option<String>) -> Option<String> {
    use windows::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OPENFILENAMEW};
    let mut file_buf = [0u16; 260];
    let mut filter_buf: Vec<u16> = "PNG 图片\0*.png\0所有文件\0*.*\0\0".encode_utf16().collect();
    let dir_w: Vec<u16> = last_dir.as_ref().map(|d| d.encode_utf16().chain(std::iter::once(0)).collect()).unwrap_or_else(|| {
        let mut v: Vec<u16> = std::env::var("USERPROFILE").unwrap_or_default().encode_utf16().chain(std::iter::once(0)).collect(); v
    });
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND::default(),
        lpstrFilter: filter_buf.as_mut_ptr(),
        lpstrFile: file_buf.as_mut_ptr(),
        nMaxFile: 260,
        lpstrInitialDir: dir_w.as_ptr(),
        Flags: OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    if GetSaveFileNameW(&mut ofn).as_bool() {
        let s = String::from_utf16_lossy(&file_buf);
        let s: String = s.trim_end_matches('\0').to_string();
        if s.is_empty() { None } else {
            Some(if s.to_lowercase().ends_with(".png") { s.clone() } else { format!("{}.png", s) })
        }
    } else { None }
}

