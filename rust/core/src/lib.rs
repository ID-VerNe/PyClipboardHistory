//! PyClipboardHistory 的核心库。
//!
//! 本 crate 是纯 Rust 重写（不使用 Tauri / WebView）的核心逻辑层，
//! 后续将承载数据库、剪贴板捕获、图片处理与搜索等模块；
//! GUI 外壳由 `pyclip-app` 负责，便于核心逻辑独立测试与复用。
//!
//! 当前已完成 Step 2 的 SQLite 数据层（`db` 模块）、Step 3 的文本剪贴板监听、
//! Step 6 的图片管线（`image` 模块）与 Step 8 的拼音/模糊搜索（`search` 模块）。

pub mod clipboard;
pub mod db;
pub mod image;
pub mod search;

pub use clipboard::{
    CaptureEvent, CapturePayload, ClipboardMonitor, ClipboardReader, DEFAULT_INTERVAL,
    ImageCapture, MonitorError, TextCapture, default_reader, text_hash, text_preview,
};
pub use db::{
    BackfillReport, DEFAULT_MAX_HISTORY_AGE_DAYS, DEFAULT_MAX_HISTORY_ENTRIES, Db, DbError,
    FuzzyCandidate, HistoryEntry, HistoryFilter, PruneReport, RetentionPolicy,
    score_fuzzy_candidates,
};
pub use image::{
    CleanupReport, ImageError, ImageStore, OPTIMIZED_MARKER, PreviewImage, run_one_shot_cleanup,
};
pub use search::{
    FUZZY_RESULT_LIMIT, FuzzyQuery, FuzzyScratch, MIN_FUZZY_QUERY_CHARS, contains_cjk,
    derive_pinyin, fuzzy_score,
};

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
