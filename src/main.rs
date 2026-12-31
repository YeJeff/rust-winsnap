//! Winsnap —— 极简、低内存占用的 Windows 截图工具。
//! 流程：托盘常驻 -> 全局热键 Alt+X -> 全屏框选(实时尺寸) -> 标注编辑器 -> 复制/保存/贴图。

mod annotate;
mod capture;
mod config;
mod editor;
mod overlay;
mod pin;
mod tray;
mod util;
mod winutil;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::System::DataExchange::CLIPBOARD_FORMAT;
trait Pcw { fn pcw(&self) -> PCWSTR; }
impl Pcw for [u16] { fn pcw(&self) -> PCWSTR { PCWSTR(self.as_ptr()) } }
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::Shell_NotifyIconW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::capture_virtual_screen;
use crate::config::Config;
use crate::editor::{run_editor, EditAction};
use crate::overlay::run_overlay;
use crate::tray::{register_hotkey, Tray, IDM_TRAY_CAPTURE, IDM_TRAY_EXIT, IDM_TRAY_SETTINGS, WM_HOTKEY_ID, WM_TRAYICON};
use crate::util::{copy_bitmap_to_clipboard, save_bitmap_png};

const WM_START_CAPTURE: u32 = WM_USER + 100;

// 全流程共享的可变上下文（在单线程消息循环里用 Arc<AtomicBool> 做退出信号）
struct App {
    config: Config,
    hotkey_registered: bool,
}

fn main() {
    unsafe {
        let cfg = Config::load();
        let hinstance = GetModuleHandleW(None).unwrap_or_default();

        // 注册一个隐藏宿主窗口类，用于接收托盘/热键消息
        let class_name = windows::w("WinsnapHost");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name,
            windows::w("Winsnap"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
        .expect("create host window");
        // 隐藏宿主窗口
        let _ = ShowWindow(hwnd, SW_HIDE);

        let tray = Tray::register(hwnd);
        let hk_ok = register_hotkey(
            hwnd,
            cfg.hotkey_vk,
            cfg.hotkey_alt,
            cfg.hotkey_ctrl,
            cfg.hotkey_shift,
        );

        let app = Box::new(App { config: cfg, hotkey_registered: hk_ok });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(app) as isize);

        // 存储托盘与配置到全局，供窗口过程访问
        G_TRAY = Box::into_raw(Box::new(tray));

        let mut msg = MSG::default();
        loop {
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret == BOOL(0) {
                break;
            }
            if ret == BOOL(-1) {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// 全局托盘指针（进程单实例，消息循环单线程访问）
static mut G_TRAY: *mut Tray = std::ptr::null_mut();

unsafe extern "system" fn host_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            if wparam.0 == WM_HOTKEY_ID as usize {
                start_capture_flow(hwnd);
            }
            LRESULT(0)
        }
        WM_TRAYICON => {
            // lparam 是鼠标消息
            let ev = LOWORD(lparam.0 as u32) as u32;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                if !G_TRAY.is_null() {
                    (*G_TRAY).show_menu();
                }
            } else if ev == WM_LBUTTONUP {
                start_capture_flow(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = LOWORD(wparam.0 as u32) as usize;
            match id {
                IDM_TRAY_CAPTURE => {
                    start_capture_flow(hwnd);
                }
                IDM_TRAY_EXIT => {
                    cleanup_and_quit(hwnd);
                }
                IDM_TRAY_SETTINGS => {
                    show_hotkey_help();
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_START_CAPTURE => {
            start_capture_flow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 执行一次完整截图流程（阻塞式，在消息循环线程上跑子循环）
unsafe fn start_capture_flow(_hwnd: HWND) {
    // 1) 抓全屏
    let cap = match capture_virtual_screen() {
        Some(c) => c,
        None => return,
    };
    let vx = crate::capture::virtual_left();
    let vy = crate::capture::virtual_top();
    let vw = cap.width;
    let vh = cap.height;

    // 2) 框选（实时尺寸）
    let sel = run_overlay(cap, vx, vy, vw, vh);
    let (sx, sy, sw, sh) = match sel {
        Some(s) => s,
        None => return, // 取消
    };

    // 3) 重新抓一次全屏用于编辑（拿到干净底图）
    let cap2 = match capture_virtual_screen() {
        Some(c) => c,
        None => return,
    };

    // 4) 标注编辑器
    let outcome = run_editor(&cap2, sx, sy, sw, sh);
    let bitmap = match outcome.bitmap {
        Some(b) => b,
        None => return,
    };

    // 5) 按动作处理
    match outcome.action {
        EditAction::Cancel => {}
        EditAction::Copy => {
            let _ = copy_bitmap_to_clipboard(bitmap.hbitmap);
        }
        EditAction::Save => {
            let app_ptr = GetWindowLongPtrW(_hwnd, GWLP_USERDATA) as *mut App;
            if !app_ptr.is_null() {
                let mut dir = (*app_ptr).config.last_save_dir.clone();
                if save_bitmap_png(bitmap.hbitmap, &mut dir) {
                    (*app_ptr).config.last_save_dir = dir;
                    (*app_ptr).config.save();
                }
            }
        }
        EditAction::Pin => {
            // 贴图窗口出现在选区原位置附近
            crate::pin::run_pin(bitmap, sx, sy);
        }
    }
}

unsafe fn cleanup_and_quit(hwnd: HWND) {
    // 注销热键
    let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(Some(hwnd), WM_HOTKEY_ID);
    if !G_TRAY.is_null() {
        (*G_TRAY).unregister();
        let _ = Box::from_raw(G_TRAY);
        G_TRAY = std::ptr::null_mut();
    }
    PostQuitMessage(0);
}

unsafe fn show_hotkey_help() {
    MessageBoxW(
        None,
        windows::w("快捷键配置保存在 %APPDATA%\\winsnap\\config.toml。\n\n修改 hotkey_vk（虚拟键码）与 hotkey_alt/ctrl/shift 后重启程序生效。\n\n默认：Alt + X"),
        windows::w("Winsnap 快捷键"),
        MB_OK | MB_ICONINFORMATION,
    );
}

#[inline]
fn LOWORD(v: u32) -> u16 {
    (v & 0xFFFF) as u16
}

// 抑制未使用告警
#[allow(dead_code)]
fn _assert_send() {
    let _: Option<Arc<AtomicBool>> = None;
    let _ = Ordering::SeqCst;
}
