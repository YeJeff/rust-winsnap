//! 配置持久化：快捷键（Alt+X 默认）、上次保存目录等。
//! 存放在 %APPDATA%/winsnap/config.toml，缺失时用默认值。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// 全局热键的虚拟键码（VK_*）。默认 'X'
    pub hotkey_vk: u32,
    /// 是否按住 Alt（MOD_ALT）。默认 true
    pub hotkey_alt: bool,
    /// 是否按住 Ctrl
    pub hotkey_ctrl: bool,
    /// 是否按住 Shift
    pub hotkey_shift: bool,
    /// 上次保存图片的目录
    pub last_save_dir: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey_vk: 0x58, // 'X'
            hotkey_alt: true,
            hotkey_ctrl: false,
            hotkey_shift: false,
            last_save_dir: None,
        }
    }
}

impl Config {
    fn path() -> Option<PathBuf> {
        let mut p = dirs::config_dir()?;
        p.push("winsnap");
        fs::create_dir_all(&p).ok()?;
        p.push("config.toml");
        Some(p)
    }

    pub fn load() -> Self {
        if let Some(path) = Self::path() {
            if let Ok(s) = fs::read_to_string(&path) {
                if let Ok(c) = toml::from_str::<Config>(&s) {
                    return c;
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        if let Some(path) = Self::path() {
            if let Ok(s) = toml::to_string_pretty(self) {
                fs::write(path, s).ok();
            }
        }
    }

    /// 生成 MOD_* 组合标志供 RegisterHotKey 使用
    pub fn mod_flags(&self) -> u32 {
        let mut m = 0u32;
        if self.hotkey_alt {
            m |= 0x0001; // MOD_ALT
        }
        if self.hotkey_ctrl {
            m |= 0x0002; // MOD_CONTROL
        }
        if self.hotkey_shift {
            m |= 0x0004; // MOD_SHIFT
        }
        m
    }
}
