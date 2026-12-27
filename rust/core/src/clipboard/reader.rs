//! 剪贴板读取抽象与平台实现。
//!
//! `ClipboardReader` 让监听器与具体平台解耦，测试可注入 fake reader。
//! 图片捕获通过 `read_capture` 实现；只关心文本的调用方继续使用 `read`。

/// 一次剪贴板读取的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturePayload {
    /// 文本内容及可选富文本负载（Windows `HTML Format` / `Rich Text Format`）。
    Text {
        text: String,
        html_content: Option<String>,
        rtf_content: Option<String>,
    },
    /// 图片像素（RGBA8）与尺寸。
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// 文件/文件夹路径列表（来自 Windows `CF_HDROP`）。
    Files(Vec<String>),
}

impl CapturePayload {
    /// 构造不带富文本格式的纯文本捕获负载。
    pub fn plain_text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            html_content: None,
            rtf_content: None,
        }
    }
}

/// 一次剪贴板读取的完整结果（负载 + 可选来源进程可执行文件名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedItem {
    /// 捕获到的文本或图片负载。
    pub payload: CapturePayload,
    /// 复制来源进程的可执行文件名（如 `keepass.exe`）；无法获取时为 `None`。
    pub source_process: Option<String>,
}

/// 剪贴板读取器：每个 tick 调用一次。
pub trait ClipboardReader {
    /// 读取当前剪贴板文本；本 tick 无新内容时返回 `None`。
    fn read(&mut self) -> Option<String>;

    /// 读取当前剪贴板内容（文件优先于图片与文本）。
    ///
    /// 默认实现退化为文本读取，保证仅实现 `read` 的测试 reader 继续可用。
    fn read_capture(&mut self) -> Option<CapturePayload> {
        self.read().map(CapturePayload::plain_text)
    }

    /// 设置是否跳过 Windows 标准隐私剪贴板格式；非 Windows 或测试 reader 默认忽略。
    fn set_filter_privacy_formats(&mut self, _enabled: bool) {}

    /// 读取当前剪贴板文本及其来源进程名。
    fn read_with_source(&mut self) -> Option<(String, Option<String>)> {
        self.read().map(|text| (text, None))
    }

    /// 读取当前剪贴板内容（图片优先）及其来源进程名。
    fn read_capture_with_source(&mut self) -> Option<CapturedItem> {
        self.read_capture().map(|payload| CapturedItem {
            payload,
            source_process: None,
        })
    }

    /// 推进读取器状态以跳过当前剪贴板内容（例如暂停后恢复监听时）。
    ///
    /// Windows 实现仅更新剪贴板序号而不打开剪贴板；默认实现通过读取当前内容
    /// 交由监听器更新内存去重状态，不持久化也不触发回调。
    fn skip_current(&mut self) -> Option<CapturePayload> {
        self.read_capture()
    }
}

#[cfg(windows)]
#[path = "windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::{WindowsClipboardReader, write_files_to_clipboard, write_rich_text_to_clipboard};
/// 当前平台的默认读取器类型。
#[cfg(windows)]
pub type DefaultClipboardReader = WindowsClipboardReader;

#[cfg(not(windows))]
#[path = "fallback.rs"]
mod fallback;
#[cfg(not(windows))]
pub use fallback::{ArboardReader, write_files_to_clipboard, write_rich_text_to_clipboard};
/// 当前平台的默认读取器类型。
#[cfg(not(windows))]
pub type DefaultClipboardReader = ArboardReader;

/// 构造当前平台的默认读取器。
pub fn default_reader() -> DefaultClipboardReader {
    DefaultClipboardReader::new()
}
