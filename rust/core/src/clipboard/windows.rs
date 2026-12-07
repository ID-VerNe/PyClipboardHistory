//! Windows 剪贴板读取器：序号变更检测 + arboard 读取文本。
//!
//! `GetClipboardSequenceNumber` 是廉价的系统调用，剪贴板内容每次变化序号都会递增；
//! 只有序号变化时才用 `arboard` 读取文本，避免每个 tick 都打开剪贴板。

use arboard::Clipboard;
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

use super::ClipboardReader;

/// 判断是否需要读取剪贴板：序号变化（或首次读取）才读取。
///
/// 首次读取时 `last` 为 `None`，返回 `true`，保证启动时能捕获已有内容。
pub(crate) fn should_read(last: Option<u32>, current: u32) -> bool {
    last != Some(current)
}

/// 基于剪贴板序号的 Windows 文本读取器。
pub struct WindowsClipboardReader {
    clipboard: Option<Clipboard>,
    last_sequence: Option<u32>,
    last_error_sequence: Option<u32>,
}

impl WindowsClipboardReader {
    /// 创建读取器；`arboard::Clipboard` 延迟到首次读取时初始化。
    pub fn new() -> Self {
        Self {
            clipboard: None,
            last_sequence: None,
            last_error_sequence: None,
        }
    }

    /// 懒加载 `arboard::Clipboard`，失败时记录错误并返回 `None`。
    fn clipboard(&mut self) -> Option<&mut Clipboard> {
        if self.clipboard.is_none() {
            match Clipboard::new() {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(err) => {
                    eprintln!("pyclip: 初始化剪贴板读取器失败: {err}");
                    return None;
                }
            }
        }
        self.clipboard.as_mut()
    }
}

impl Default for WindowsClipboardReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardReader for WindowsClipboardReader {
    fn read(&mut self) -> Option<String> {
        // SAFETY: 该函数无参数、不涉及指针，仅查询当前窗口站的剪贴板序号。
        let current = unsafe { GetClipboardSequenceNumber() };
        if !should_read(self.last_sequence, current) {
            return None;
        }
        // 先记账再读取：即使本次读取失败，同一序号也不会被反复重试。
        self.last_sequence = Some(current);

        let result = {
            let clipboard = self.clipboard()?;
            clipboard.get_text()
        };

        match result {
            Ok(text) if !text.is_empty() => Some(text),
            Ok(_) => None,
            Err(err) => {
                // 同一序号只记录一次，避免每个 tick 刷屏。
                if self.last_error_sequence != Some(current) {
                    self.last_error_sequence = Some(current);
                    eprintln!("pyclip: 读取剪贴板文本失败（序号 {current}）: {err}");
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_read;

    #[test]
    fn reads_on_first_tick_and_on_sequence_change() {
        assert!(should_read(None, 7), "首次读取应返回 true");
        assert!(!should_read(Some(7), 7), "序号未变应返回 false");
        assert!(should_read(Some(7), 8), "序号变化应返回 true");
    }
}
