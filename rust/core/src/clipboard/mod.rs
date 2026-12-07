//! 文本剪贴板监听。
//!
//! 与 Electron 版 `checkClipboard` 的文本路径对齐：
//! 轮询读取 → MD5 → 内存 `last_hash` 快速跳过 → `Db::add_entry` 按 hash 去重。
//!
//! 本模块只处理文本；图片优先级与图片处理留待后续步骤。

mod monitor;
mod reader;

pub use monitor::{ClipboardMonitor, DEFAULT_INTERVAL, MonitorError, TextCapture};
pub use reader::{ClipboardReader, DefaultClipboardReader, default_reader};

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

#[cfg(test)]
mod tests;
