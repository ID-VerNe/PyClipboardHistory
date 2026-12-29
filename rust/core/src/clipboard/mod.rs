//! 剪贴板监听与写回。
//!
//! 与 Electron 版 `checkClipboard` 对齐：轮询读取 → 内存快路径 → 哈希入库去重。
//! 捕获内容统一为 [`CaptureEvent`]，Windows 下按 `CF_HDROP` 文件 > 图片 > 文本顺序捕获；
//! 捕获文本时同步读取可选的 `HTML Format` / `Rich Text Format` 富文本负载（单格式上限
//! [`MAX_RICH_FORMAT_BYTES`]，超限时平滑回退纯文本），并支持原子富文本与 `CF_HDROP` 写回；
//! 图片编码在独立工作线程完成，绝不阻塞轮询线程。

mod files;
mod monitor;
mod privacy;
mod reader;
mod rich_text;

pub use files::{
    CF_HDROP_FORMAT, DROPEFFECT_COPY, ExistingPathsSplit, FORMAT_PREFERRED_DROP_EFFECT,
    FilesCapture, encode_dropfiles_utf16, file_display_name, files_hash, files_preview,
    normalize_file_paths, parse_dropfiles_bytes, parse_file_paths, partition_existing_paths,
    partition_paths_with, serialize_file_paths,
};
pub use monitor::{ClipboardMonitor, DEFAULT_INTERVAL, MonitorError, TextCapture};
pub use privacy::{
    DEFAULT_EXCLUDED_PROCESSES, FORMAT_CAN_INCLUDE_IN_HISTORY, FORMAT_CAN_UPLOAD_TO_CLOUD,
    FORMAT_CLIPBOARD_VIEWER_IGNORE, FORMAT_EXCLUDE_FROM_MONITOR, PrivacyConfig, PrivacyConfigError,
    PrivacyMarkers, extract_executable_name, matches_process_pattern, parse_dword,
};
pub use reader::{
    CapturePayload, CapturedItem, ClipboardReader, DefaultClipboardReader, default_reader,
    write_files_to_clipboard, write_rich_text_to_clipboard,
};
pub use rich_text::{
    CF_UNICODETEXT_FORMAT, FORMAT_HTML, FORMAT_RTF, MAX_RICH_FORMAT_BYTES, encode_utf8_nul,
    encode_utf16_nul, parse_rich_format_bytes,
};

pub use crate::image::ImageCapture;

/// 一次成功的剪贴板捕获（文本、图片或文件列表）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// 文本捕获。
    Text(TextCapture),
    /// 图片捕获。
    Image(ImageCapture),
    /// 文件/文件夹路径列表捕获。
    Files(FilesCapture),
}

/// 计算文本的 MD5（小写十六进制），与 Electron 版 `crypto.createHash('md5')` 一致。
pub fn text_hash(text: &str) -> String {
    use md5::{Digest, Md5};

    let mut hasher = Md5::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

/// 生成预览：前 200 个字符（按 Unicode 字符计数）。
pub fn text_preview(text: &str) -> String {
    text.chars().take(200).collect()
}

/// 统计文本的逻辑行数：同时兼容 `\r\n`、`\n` 与单独的 `\r`，末尾单个换行不额外计一行。
pub fn count_lines(text: &str) -> usize {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    let mut lines = 1usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                let next = if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i + 2
                } else {
                    i + 1
                };
                if next < bytes.len() {
                    lines += 1;
                }
                i = next;
            }
            b'\n' => {
                let next = i + 1;
                if next < bytes.len() {
                    lines += 1;
                }
                i = next;
            }
            _ => i += 1,
        }
    }
    lines
}

#[cfg(test)]
mod tests;
