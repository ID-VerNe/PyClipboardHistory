//! PyClipboardHistory 的核心库。
//!
//! 本 crate 是纯 Rust 重写（不使用 Tauri / WebView）的核心逻辑层，
//! 后续将承载数据库、剪贴板捕获、图片处理与搜索等模块；
//! GUI 外壳由 `pyclip-app` 负责，便于核心逻辑独立测试与复用。
//!
//! 当前已完成 Step 2 的 SQLite 数据层（`db` 模块）与 Step 3 的文本剪贴板监听
//! （`clipboard` 模块）；图片捕获与 GUI 待后续步骤。

pub mod clipboard;
pub mod db;

pub use clipboard::{
    ClipboardMonitor, ClipboardReader, DEFAULT_INTERVAL, MonitorError, TextCapture, default_reader,
    text_hash, text_preview,
};
pub use db::{Db, DbError, HistoryEntry, HistoryFilter};

/// 返回核心库的版本号。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
