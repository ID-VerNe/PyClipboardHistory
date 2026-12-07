//! 剪贴板读取抽象与平台实现。
//!
//! `ClipboardReader` 让监听器与具体平台解耦，测试可注入 fake reader。

/// 剪贴板文本读取器：每个 tick 调用一次 `read`。
pub trait ClipboardReader {
    /// 读取当前剪贴板文本；本 tick 无新内容时返回 `None`。
    fn read(&mut self) -> Option<String>;
}

#[cfg(windows)]
#[path = "windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::WindowsClipboardReader;
/// 当前平台的默认读取器类型。
#[cfg(windows)]
pub type DefaultClipboardReader = WindowsClipboardReader;

#[cfg(not(windows))]
#[path = "fallback.rs"]
mod fallback;
#[cfg(not(windows))]
pub use fallback::ArboardReader;
/// 当前平台的默认读取器类型。
#[cfg(not(windows))]
pub type DefaultClipboardReader = ArboardReader;

/// 构造当前平台的默认读取器。
pub fn default_reader() -> DefaultClipboardReader {
    DefaultClipboardReader::new()
}
