//! 系统托盘图标 + 全局热键。
//! 托盘右键菜单：截图 / 退出。左键或菜单项触发截图回调。

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_SHIFT};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_TRAYICON: u32 = WM_USER + 1;
pub const WM_HOTKEY_ID: i32 = 1;
pub const IDM_TRAY_CAPTURE: usize = 3001;
pub const IDM_TRAY_SETTINGS: usize = 3002;
pub const IDM_TRAY_EXIT: usize = 3003;

pub struct Tray {
    pub hwnd: HWND,
    pub hicon: HICON,
}

impl Tray {
    /// 注册托盘图标。hwnd 需已创建并可接收 WM_TRAYICON。
    pub unsafe fn register(hwnd: HWND) -> Self {
        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        // 用系统信息图标作为托盘图标，避免额外资源文件
        let hicon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        let mut tip = [0u16; 128];
        for (i, c) in "Winsnap 截图 (Alt+X)".encode_utf16().enumerate() {
            if i + 1 < 128 {
                tip[i] = c;
            }
        }
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: hicon,
            szTip: tip,
            ..Default::default()
        };
        let _ = hinstance;
        Shell_NotifyIconW(NIM_ADD, &nid).ok();
        Self { hwnd, hicon }
    }

    pub unsafe fn unregister(&self) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        Shell_NotifyIconW(NIM_DELETE, &nid).ok();
    }

    /// 弹出托盘右键菜单
    pub unsafe fn show_menu(&self) {
        let menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_CAPTURE, windows::w("截图(&C)\tAlt+X"));
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_SETTINGS, windows::w("设置快捷键(&S)"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, windows::w(""));
        let _ = AppendMenuW(menu, MF_STRING, IDM_TRAY_EXIT, windows::w("退出(&Q)"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(self.hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_RETURNCMD, pt.x, pt.y, 0, self.hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

/// 注册全局热键（Alt+X 或自定义）
pub unsafe fn register_hotkey(hwnd: HWND, vk: u32, alt: bool, ctrl: bool, shift: bool) -> bool {
    let mut mods = 0u32;
    if alt {
        mods |= MOD_ALT;
    }
    if ctrl {
        mods |= MOD_CONTROL;
    }
    if shift {
        mods |= MOD_SHIFT;
    }
    RegisterHotKey(Some(hwnd), WM_HOTKEY_ID, mods, vk).is_ok()
}
