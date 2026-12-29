//! 数据模型：历史记录条目、轻量摘要投影、自定义分组与筛选条件。

/// 一个自定义剪贴板分组（扁平结构，每条记录最多归属一个分组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipGroup {
    pub id: i64,
    pub name: String,
    pub sort_order: i64,
    /// SQLite `CURRENT_TIMESTAMP` 生成的 `YYYY-MM-DD HH:MM:SS` 字符串。
    pub created_at: String,
}

/// 一条剪贴板历史记录。
///
/// 字段与 Electron 版 `clipboard_history` 表的查询列保持一致；
/// `data_type` 保留为字符串（`TEXT` / `IMAGE` / `FILES` 等），便于后续扩展。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub id: i64,
    /// SQLite `CURRENT_TIMESTAMP` 生成的 `YYYY-MM-DD HH:MM:SS` 字符串。
    pub timestamp: String,
    pub data_type: String,
    pub content: String,
    pub preview: Option<String>,
    pub thumbnail_path: Option<String>,
    pub is_favorite: bool,
    pub group_id: Option<i64>,
    pub note: Option<String>,
    /// 是否携带任意富文本格式（`HTML Format` 或 `Rich Text Format`）。
    pub has_rich_text: bool,
    /// 是否携带 `HTML Format` 富文本负载（正文按需加载）。
    pub has_html: bool,
    /// 是否携带 `Rich Text Format` 富文本负载（正文按需加载）。
    pub has_rtf: bool,
}

/// 轻量级历史列表摘要投影：列表与搜索渲染无需加载完整文本 `content`。
///
/// - `image_path` 仅在 `data_type == "IMAGE"` 时填充（原图路径）；
/// - `first_file_path` 仅在 `data_type == "FILES"` 时填充（首条路径，用于卡片摘要）；
/// - `line_count` 与 `char_count` 在写入或后台回填时持久化，避免 UI 线程重复扫描；
/// - `has_rich_text` / `has_html` / `has_rtf` 仅反映非空标志位，不在列表查询中加载富文本大字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntrySummary {
    pub id: i64,
    pub timestamp: String,
    pub data_type: String,
    pub preview: Option<String>,
    pub thumbnail_path: Option<String>,
    pub is_favorite: bool,
    pub group_id: Option<i64>,
    pub note: Option<String>,
    pub line_count: Option<usize>,
    pub char_count: Option<usize>,
    pub image_path: Option<String>,
    pub first_file_path: Option<String>,
    pub has_rich_text: bool,
    pub has_html: bool,
    pub has_rtf: bool,
}

impl HistoryEntrySummary {
    /// 从完整 [`HistoryEntry`] 投影出轻量摘要。
    pub fn from_entry(entry: &HistoryEntry) -> Self {
        let is_image = entry.data_type == "IMAGE";
        let is_files = entry.data_type == "FILES";
        let is_text = entry.data_type == "TEXT";
        let (line_count, char_count) = if is_text || is_files {
            (
                Some(crate::clipboard::count_lines(&entry.content)),
                Some(entry.content.chars().count()),
            )
        } else {
            (None, None)
        };
        let image_path = is_image.then(|| entry.content.clone());
        let first_file_path = if is_files {
            entry
                .content
                .lines()
                .find(|line| !line.trim().is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        Self {
            id: entry.id,
            timestamp: entry.timestamp.clone(),
            data_type: entry.data_type.clone(),
            preview: entry.preview.clone(),
            thumbnail_path: entry.thumbnail_path.clone(),
            is_favorite: entry.is_favorite,
            group_id: entry.group_id,
            note: entry.note.clone(),
            line_count,
            char_count,
            image_path,
            first_file_path,
            has_rich_text: entry.has_rich_text,
            has_html: entry.has_html,
            has_rtf: entry.has_rtf,
        }
    }
}

/// 历史列表筛选条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryFilter {
    /// 全部类型。
    All,
    /// 仅文本。
    Text,
    /// 仅图片。
    Image,
    /// 仅文件/文件夹。
    Files,
    /// 仅收藏。
    Favorites,
    /// 指定自定义分组。
    Group(i64),
}

impl HistoryFilter {
    /// 类型筛选对应的 `data_type` 值；`All` / `Favorites` / `Group` 不使用类型过滤。
    pub(crate) fn data_type(self) -> Option<&'static str> {
        match self {
            HistoryFilter::Text => Some("TEXT"),
            HistoryFilter::Image => Some("IMAGE"),
            HistoryFilter::Files => Some("FILES"),
            HistoryFilter::All | HistoryFilter::Favorites | HistoryFilter::Group(_) => None,
        }
    }

    /// 是否为收藏筛选。
    pub(crate) fn favorites_only(self) -> bool {
        matches!(self, HistoryFilter::Favorites)
    }

    /// 自定义分组筛选对应的 `group_id`。
    pub(crate) fn group_id(self) -> Option<i64> {
        match self {
            HistoryFilter::Group(id) => Some(id),
            _ => None,
        }
    }
}
