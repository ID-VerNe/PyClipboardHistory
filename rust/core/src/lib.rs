//! PyClipboardHistory 的核心库。
//!
//! 本 crate 是纯 Rust 实现（不使用 Tauri / WebView）的核心逻辑层，
//! 承载 SQLite/FTS5 存储、轻量摘要投影、自定义分组与保留策略（`db`）、
//! 剪贴板监听与隐私/文件/富文本（HTML/RTF）处理（`clipboard`）、
//! 图片/缩略图管线（`image`）及拼音/模糊搜索（`search`）等模块；
//! GUI 外壳由 `pyclip-app` 负责，便于核心逻辑独立测试与复用。

pub mod clipboard;
pub mod db;
pub mod image;
pub mod search;

pub use clipboard::{
    CF_HDROP_FORMAT, CF_UNICODETEXT_FORMAT, CaptureEvent, CapturePayload, CapturedItem,
    ClipboardMonitor, ClipboardReader, DEFAULT_EXCLUDED_PROCESSES, DEFAULT_INTERVAL,
    DROPEFFECT_COPY, ExistingPathsSplit, FORMAT_HTML, FORMAT_RTF, FilesCapture, ImageCapture,
    MAX_RICH_FORMAT_BYTES, MonitorError, PrivacyConfig, PrivacyConfigError, TextCapture,
    count_lines, default_reader, encode_dropfiles_utf16, encode_utf8_nul, encode_utf16_nul,
    extract_executable_name, file_display_name, files_hash, files_preview, matches_process_pattern,
    normalize_file_paths, parse_dropfiles_bytes, parse_file_paths, parse_rich_format_bytes,
    partition_existing_paths, partition_paths_with, serialize_file_paths, text_hash, text_preview,
    write_files_to_clipboard, write_rich_text_to_clipboard,
};
pub use db::{
    BackfillReport, ClearMode, ClipGroup, DEFAULT_MAX_HISTORY_AGE_DAYS,
    DEFAULT_MAX_HISTORY_ENTRIES, DEFAULT_MAX_IMAGE_STORAGE_MB, DEFAULT_PROTECT_FAVORITES, Db,
    DbError, FuzzyCandidate, HistoryEntry, HistoryEntrySummary, HistoryFilter, ImagePathPair,
    PruneReport, RetentionPolicy, StorageStats, score_fuzzy_candidates,
};
pub use image::{
    CleanupReport, ImageError, ImageStore, OPTIMIZED_MARKER, PreviewImage, run_one_shot_cleanup,
};
pub use search::{
    FUZZY_RESULT_LIMIT, FuzzyQuery, FuzzyScratch, MIN_FUZZY_QUERY_CHARS, contains_cjk,
    derive_pinyin, fuzzy_score,
};

/// 返回核心库的版本号。
///
/// 自动发布构建由工作流通过 `PYCLIP_RELEASE_VERSION` 注入时间戳版本
/// （`yyyy.MMdd.HHmmss`，UTC+8）；本地开发构建回退到 workspace 包版本。
pub fn version() -> &'static str {
    option_env!("PYCLIP_RELEASE_VERSION")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
