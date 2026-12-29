//! 非 Windows 平台的轮询实现：每次直接尝试用 arboard 读取文本。
//!
//! 该平台没有等价的廉价序号 API，因此每个 tick 都尝试读取；
//! 重复内容由监听器内存中的 `last_hash` 与数据库层共同去重。

use arboard::Clipboard;

use super::{CapturePayload, ClipboardReader};

/// 非 Windows 平台不支持写入 Windows `CF_HDROP` 文件剪贴板格式。
pub fn write_files_to_clipboard(paths: &[String]) -> Result<(), String> {
    super::super::files::encode_dropfiles_utf16(paths)?;
    Err("写入剪贴板文件仅支持 Windows".to_owned())
}

/// 非 Windows 平台回退 `arboard::Clipboard::set_text` 写入纯文本。
pub fn write_rich_text_to_clipboard(
    plain: &str,
    _html: Option<&str>,
    _rtf: Option<&str>,
) -> Result<(), String> {
    Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(plain.to_owned()))
        .map_err(|err| err.to_string())
}

/// 基于 arboard 的轮询读取器。
pub struct ArboardReader {
    clipboard: Option<Clipboard>,
    last_error: Option<String>,
}

impl ArboardReader {
    /// 创建读取器；`arboard::Clipboard` 延迟到首次读取时初始化。
    pub fn new() -> Self {
        Self {
            clipboard: None,
            last_error: None,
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

impl Default for ArboardReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardReader for ArboardReader {
    fn read(&mut self) -> Option<String> {
        let result = {
            let clipboard = self.clipboard()?;
            clipboard.get_text()
        };

        match result {
            Ok(text) if !text.is_empty() => Some(text),
            Ok(_) => None,
            Err(err) => {
                // 相同错误只记录一次，避免每个 tick 刷屏。
                let message = err.to_string();
                if self.last_error.as_deref() != Some(message.as_str()) {
                    eprintln!("pyclip: 读取剪贴板文本失败: {message}");
                    self.last_error = Some(message);
                }
                None
            }
        }
    }

    fn read_capture(&mut self) -> Option<CapturePayload> {
        // 非 Windows 平台没有廉价的序号 API，每个 tick 先尝试图片再退化为文本。
        let image = {
            let clipboard = self.clipboard()?;
            clipboard.get_image()
        };
        match image {
            Ok(image) if !image.bytes.is_empty() => Some(CapturePayload::Image {
                width: image.width as u32,
                height: image.height as u32,
                rgba: image.bytes.into_owned(),
            }),
            Ok(_) => self.read().map(CapturePayload::plain_text),
            Err(arboard::Error::ContentNotAvailable) => self.read().map(CapturePayload::plain_text),
            Err(err) => {
                let message = err.to_string();
                if self.last_error.as_deref() != Some(message.as_str()) {
                    eprintln!("pyclip: 读取剪贴板图片失败: {message}");
                    self.last_error = Some(message);
                }
                self.read().map(CapturePayload::plain_text)
            }
        }
    }
}
