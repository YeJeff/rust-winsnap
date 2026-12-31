//! 共享的小工具：窗口坐标、宽字符字面量。

#[inline]
pub fn loword(v: u32) -> u16 {
    (v & 0xFFFF) as u16
}
#[inline]
pub fn hiword(v: u32) -> u16 {
    ((v >> 16) & 0xFFFF) as u16
}

/// 把 Rust 字符串转成以 0 结尾的 UTF-16 向量（生命周期归属调用者）
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 编译期宽字符串字面量指针（用于 MENUITEMINFO 等需要 PWSTR 的场合）
macro_rules! wstr {
    ($s:literal) => {{
        windows::w($s).as_ptr()
    }};
}
pub(crate) use wstr;
