//! 数据模型：历史记录条目与筛选条件。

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
    pub note: Option<String>,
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
}

impl HistoryFilter {
    /// 类型筛选对应的 `data_type` 值；`All` / `Favorites` 不使用类型过滤。
    pub(crate) fn data_type(self) -> Option<&'static str> {
        match self {
            HistoryFilter::Text => Some("TEXT"),
            HistoryFilter::Image => Some("IMAGE"),
            HistoryFilter::Files => Some("FILES"),
            HistoryFilter::All | HistoryFilter::Favorites => None,
        }
    }

    /// 是否为收藏筛选。
    pub(crate) fn favorites_only(self) -> bool {
        matches!(self, HistoryFilter::Favorites)
    }
}
