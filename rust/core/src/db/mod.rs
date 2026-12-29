//! SQLite 数据层。
//!
//! 与 Electron 版 `src/main/db.js` 行为对齐，但有两处有意改进：
//!
//! 1. **启动时不再 DROP + 重建 FTS 索引**：仅在 FTS 表缺失时创建；启动时做健康
//!    自检，只有当索引行数低于基表的 50% 时才 drop + recreate + INSERT-SELECT 自愈。
//! 2. **只做加法式 schema 兼容**：缺失的列通过 `ALTER TABLE ... ADD COLUMN` 补齐，
//!    绝不 DROP 旧列（如 `rich_content` 等），不做破坏性清理。

mod error;
mod models;

#[cfg(test)]
mod tests;

pub use error::DbError;
pub use models::{ClipGroup, HistoryEntry, HistoryEntrySummary, HistoryFilter};

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use crate::clipboard::{count_lines, text_hash, text_preview};
use crate::image::ImageStore;
use crate::search::{
    FuzzyQuery, FuzzyScratch, MIN_FUZZY_QUERY_CHARS, char_mask, derive_pinyin, normalize_candidate,
};

/// 默认非收藏历史最大保留条数（与列表上限 500 对齐）。
pub const DEFAULT_MAX_HISTORY_ENTRIES: usize = 500;
/// 默认非收藏历史最大保留天数。
pub const DEFAULT_MAX_HISTORY_AGE_DAYS: i64 = 30;
/// 默认图片目录存储上限（MB）；0 表示不限制。
pub const DEFAULT_MAX_IMAGE_STORAGE_MB: u64 = 0;
/// 默认是否保护收藏条目免受自动清理。
pub const DEFAULT_PROTECT_FAVORITES: bool = true;

const SETTING_MAX_ENTRIES: &str = "retention.max_entries";
const SETTING_MAX_AGE_DAYS: &str = "retention.max_age_days";
const SETTING_MAX_IMAGE_STORAGE_MB: &str = "retention.max_image_storage_mb";
const SETTING_PROTECT_FAVORITES: &str = "retention.protect_favorites";

/// 历史保留策略；任一数值上限设为 `0` 表示关闭该项规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// 最大保留条数；`0` 表示不按条数限制。
    pub max_entries: usize,
    /// 最大保留天数；`<= 0` 表示不按天数过期。
    pub max_age_days: i64,
    /// 图片目录最大占用（MB）；`0` 表示不按存储上限清理。
    pub max_image_storage_mb: u64,
    /// 是否保护收藏条目免受自动清理。
    pub protect_favorites: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_HISTORY_ENTRIES,
            max_age_days: DEFAULT_MAX_HISTORY_AGE_DAYS,
            max_image_storage_mb: DEFAULT_MAX_IMAGE_STORAGE_MB,
            protect_favorites: DEFAULT_PROTECT_FAVORITES,
        }
    }
}

impl RetentionPolicy {
    /// 序列化为 `app_settings` 键值对。
    pub fn to_kv_pairs(self) -> [(&'static str, String); 4] {
        [
            (SETTING_MAX_ENTRIES, self.max_entries.to_string()),
            (SETTING_MAX_AGE_DAYS, self.max_age_days.max(0).to_string()),
            (
                SETTING_MAX_IMAGE_STORAGE_MB,
                self.max_image_storage_mb.to_string(),
            ),
            (
                SETTING_PROTECT_FAVORITES,
                if self.protect_favorites { "1" } else { "0" }.to_owned(),
            ),
        ]
    }

    /// 从 `app_settings` 键值对反序列化；缺失或非法字段回退为安全默认值。
    pub fn from_kv_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut policy = Self::default();
        for (key, raw_value) in pairs {
            let value = raw_value.trim();
            match key {
                SETTING_MAX_ENTRIES => {
                    if let Ok(parsed) = value.parse::<usize>() {
                        policy.max_entries = parsed;
                    }
                }
                SETTING_MAX_AGE_DAYS => {
                    if let Ok(parsed) = value.parse::<i64>() {
                        if parsed >= 0 {
                            policy.max_age_days = parsed;
                        }
                    }
                }
                SETTING_MAX_IMAGE_STORAGE_MB => {
                    if let Ok(parsed) = value.parse::<u64>() {
                        policy.max_image_storage_mb = parsed;
                    }
                }
                SETTING_PROTECT_FAVORITES => match value {
                    "1" | "true" | "TRUE" => policy.protect_favorites = true,
                    "0" | "false" | "FALSE" => policy.protect_favorites = false,
                    _ => {}
                },
                _ => {}
            }
        }
        policy
    }

    /// 校验并解析界面输入的保留策略文本；拒绝空白、负数或非法数字。
    pub fn parse_inputs(
        max_entries: &str,
        max_age_days: &str,
        max_image_storage_mb: &str,
        protect_favorites: bool,
    ) -> Result<Self, String> {
        let max_entries = parse_non_negative_usize(max_entries, "最大保留条数")?;
        let max_age_days = parse_non_negative_i64(max_age_days, "最大保留天数")?;
        let max_image_storage_mb = parse_non_negative_u64(max_image_storage_mb, "图片存储上限")?;
        Ok(Self {
            max_entries,
            max_age_days,
            max_image_storage_mb,
            protect_favorites,
        })
    }
}

fn parse_non_negative_usize(raw: &str, field: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field}不能为空（填 0 表示不限制）"));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{field}不能为负数"));
    }
    trimmed
        .parse::<usize>()
        .map_err(|_| format!("{field}必须为非负整数"))
}

fn parse_non_negative_i64(raw: &str, field: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field}不能为空（填 0 表示不限制）"));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{field}不能为负数"));
    }
    let parsed = trimmed
        .parse::<i64>()
        .map_err(|_| format!("{field}必须为非负整数"))?;
    if parsed > 36_500 {
        return Err(format!("{field}不能超过 36500 天"));
    }
    Ok(parsed)
}

fn parse_non_negative_u64(raw: &str, field: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field}不能为空（填 0 表示不限制）"));
    }
    if trimmed.starts_with('-') {
        return Err(format!("{field}不能为负数"));
    }
    trimmed
        .parse::<u64>()
        .map_err(|_| format!("{field}必须为非负整数"))
}

/// 分级批量清空模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearMode {
    /// 清空所有非收藏记录（保留收藏条目）。
    NonFavorites,
    /// 清空早于指定天数的记录（`protect_favorites` 为 true 时保留收藏条目）。
    OlderThanDays { days: i64, protect_favorites: bool },
    /// 清空全部记录（包括收藏条目）。
    AllIncludingFavorites,
}

/// 历史与图片目录的实时统计信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    /// 历史记录总条数。
    pub total_entries: usize,
    /// 收藏记录条数。
    pub favorite_entries: usize,
    /// 图片记录条数。
    pub image_entries: usize,
    /// 图片及缩略图目录总字节数。
    pub image_dir_bytes: u64,
}

/// 自动清理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PruneReport {
    /// 删除的数据库记录总数。
    pub removed: usize,
    /// 其中尝试清理文件的 IMAGE 记录数。
    pub images_removed: usize,
}

/// 基表建表语句与索引。
const SCHEMA_BASE: &str = r#"
CREATE TABLE IF NOT EXISTS clipboard_history (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
  data_type TEXT NOT NULL,
  content TEXT NOT NULL,
  preview TEXT,
  preview_base64 TEXT,
  is_favorite INTEGER DEFAULT 0 NOT NULL,
  thumbnail_path TEXT,
  content_hash TEXT,
  note TEXT,
  line_count INTEGER,
  char_count INTEGER,
  html_content TEXT,
  rtf_content TEXT,
  group_id INTEGER
);
CREATE INDEX IF NOT EXISTS idx_content_hash ON clipboard_history(content_hash);
CREATE INDEX IF NOT EXISTS idx_timestamp_desc ON clipboard_history(timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_favorite_ts ON clipboard_history(is_favorite, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_favorite_ts_id ON clipboard_history(is_favorite, timestamp DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_type_ts ON clipboard_history(data_type, timestamp DESC);
CREATE TABLE IF NOT EXISTS clip_groups (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL COLLATE NOCASE UNIQUE,
  sort_order INTEGER NOT NULL DEFAULT 0,
  created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE TABLE IF NOT EXISTS app_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
"#;

/// 旧版本遗留的低基数单列索引（只删索引，不动数据）。
const DROP_LEGACY_INDEXES: &str = r#"
DROP INDEX IF EXISTS idx_timestamp;
DROP INDEX IF EXISTS idx_favorite;
DROP INDEX IF EXISTS idx_data_type;
"#;

/// 外部内容 FTS5 虚拟表（trigram 分词）。
const CREATE_FTS_TABLE: &str = r#"
CREATE VIRTUAL TABLE clipboard_history_fts USING fts5(
  content, preview, content_pinyin, content_initials, note,
  content='clipboard_history', content_rowid=id, tokenize='trigram'
);
"#;

/// FTS 同步触发器：覆盖 INSERT、DELETE 与索引列 UPDATE。
const CREATE_FTS_TRIGGERS: &str = r#"
CREATE TRIGGER IF NOT EXISTS clipboard_history_ai AFTER INSERT ON clipboard_history BEGIN
  INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials, note)
  VALUES (new.id, new.content, new.preview, new.content_pinyin, new.content_initials, new.note);
END;
CREATE TRIGGER IF NOT EXISTS clipboard_history_ad AFTER DELETE ON clipboard_history BEGIN
  INSERT INTO clipboard_history_fts(clipboard_history_fts, rowid, content, preview, content_pinyin, content_initials, note)
  VALUES ('delete', old.id, old.content, old.preview, old.content_pinyin, old.content_initials, old.note);
END;
CREATE TRIGGER IF NOT EXISTS clipboard_history_au AFTER UPDATE OF content, preview, content_pinyin, content_initials, note ON clipboard_history BEGIN
  INSERT INTO clipboard_history_fts(clipboard_history_fts, rowid, content, preview, content_pinyin, content_initials, note)
  VALUES ('delete', old.id, old.content, old.preview, old.content_pinyin, old.content_initials, old.note);
  INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials, note)
  VALUES (new.id, new.content, new.preview, new.content_pinyin, new.content_initials, new.note);
END;
"#;

/// 五列 LIKE UNION 的子查询：每个列独立走 trigram 索引，再合并 rowid。
const SEARCH_SUBQUERY: &str = r#"(
  SELECT rowid FROM clipboard_history_fts WHERE content LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE preview LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE content_pinyin LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE content_initials LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE note LIKE ?
)"#;

/// 历史列表查询的公共 SELECT 列（富文本仅投影非空标志，不加载大字符串）。
const SELECT_COLUMNS: &str = "SELECT id, timestamp, data_type, content, preview, thumbnail_path, is_favorite, note, CASE WHEN html_content IS NOT NULL THEN 1 ELSE 0 END, CASE WHEN rtf_content IS NOT NULL THEN 1 ELSE 0 END, group_id FROM clipboard_history";

/// 轻量级列表摘要投影列：对 TEXT 行跳过读取完整 `content` 及富文本正文。
const SELECT_SUMMARY_COLUMNS: &str = "SELECT id, timestamp, data_type, preview, thumbnail_path, is_favorite, note, line_count, char_count, CASE WHEN data_type = 'IMAGE' THEN content ELSE NULL END, CASE WHEN data_type = 'FILES' THEN CASE WHEN instr(content, char(10)) > 0 THEN substr(content, 1, instr(content, char(10)) - 1) ELSE content END ELSE NULL END, CASE WHEN html_content IS NOT NULL THEN 1 ELSE 0 END, CASE WHEN rtf_content IS NOT NULL THEN 1 ELSE 0 END, group_id FROM clipboard_history";

/// IMAGE 记录的路径对：`(content, thumbnail_path)`。
pub type ImagePathPair = (Option<String>, Option<String>);

/// 待清理候选行：`(id, data_type, image_path, thumbnail_path)`。
/// 仅在 `data_type == "IMAGE"` 时填充 `image_path`，避免清理时读取超大文本正文。
type PruneCandidate = (i64, String, Option<String>, Option<String>);

/// 模糊兜底的候选行：已转小写的正文、全拼与备注及其 64 位字符存在位图。
#[derive(Debug, Clone)]
pub struct FuzzyCandidate {
    id: i64,
    is_text: bool,
    is_files: bool,
    content: String,
    content_mask: u64,
    pinyin: String,
    pinyin_mask: u64,
    note: String,
    note_mask: u64,
    is_favorite: bool,
    group_id: Option<i64>,
}

impl FuzzyCandidate {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: i64,
        is_text: bool,
        is_files: bool,
        content: &str,
        pinyin: &str,
        note: &str,
        is_favorite: bool,
        group_id: Option<i64>,
    ) -> Self {
        let content = normalize_candidate(content);
        let content_mask = char_mask(&content);
        let pinyin = normalize_candidate(pinyin);
        let pinyin_mask = char_mask(&pinyin);
        let note = normalize_candidate(note);
        let note_mask = char_mask(&note);
        Self {
            id,
            is_text,
            is_files,
            content,
            content_mask,
            pinyin,
            pinyin_mask,
            note,
            note_mask,
            is_favorite,
            group_id,
        }
    }
}

/// 在不持锁的情况下对候选快照执行模糊评分，返回按 `(score asc, index asc)` 截断后的条目 ID。
pub fn score_fuzzy_candidates(
    candidates: &[FuzzyCandidate],
    query: &str,
    filter: HistoryFilter,
    limit: i64,
) -> Vec<i64> {
    if filter == HistoryFilter::Image {
        return Vec::new();
    }
    let trimmed = query.trim();
    if trimmed.chars().count() < MIN_FUZZY_QUERY_CHARS {
        return Vec::new();
    }
    let Some(fuzzy) = FuzzyQuery::new(trimmed) else {
        return Vec::new();
    };
    let limit = limit.max(0) as usize;
    if limit == 0 {
        return Vec::new();
    }

    let mut scratch = FuzzyScratch::new();
    let mut scored: Vec<(f64, usize, i64)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let filter_matches = match filter {
            HistoryFilter::All => true,
            HistoryFilter::Text => candidate.is_text,
            HistoryFilter::Files => candidate.is_files,
            HistoryFilter::Favorites => candidate.is_favorite,
            HistoryFilter::Group(group_id) => candidate.group_id == Some(group_id),
            HistoryFilter::Image => false,
        };
        if !filter_matches {
            continue;
        }
        let mut best = if !candidate.content.is_empty() && fuzzy.passes_mask(candidate.content_mask)
        {
            fuzzy.score_with_scratch(&candidate.content, &mut scratch)
        } else {
            None
        };
        if best != Some(0.0)
            && !candidate.pinyin.is_empty()
            && fuzzy.passes_mask(candidate.pinyin_mask)
        {
            if let Some(score) = fuzzy.score_with_scratch(&candidate.pinyin, &mut scratch) {
                best = Some(best.map_or(score, |current| current.min(score)));
            }
        }
        if best != Some(0.0) && !candidate.note.is_empty() && fuzzy.passes_mask(candidate.note_mask)
        {
            if let Some(score) = fuzzy.score_with_scratch(&candidate.note, &mut scratch) {
                best = Some(best.map_or(score, |current| current.min(score)));
            }
        }
        if let Some(score) = best {
            scored.push((score, index, candidate.id));
        }
    }

    if scored.is_empty() {
        return Vec::new();
    }
    // 分数升序；同分按缓存顺序（timestamp 倒序）稳定排列。
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, _, id)| id).collect()
}

/// 拼音回填结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackfillReport {
    /// 本次实际更新（写入拼音列）的条数。
    pub updated: usize,
    /// 检查过但无需处理（不含 CJK）的条数。
    pub skipped: usize,
}

/// SQLite 数据层封装。
///
/// 内部持有单个 `rusqlite::Connection`，与 Electron 版 better-sqlite3 的单连接语义一致。
pub struct Db {
    conn: Connection,
    /// 数据库文件路径；图片目录与一次性清理标记均从它派生。
    path: PathBuf,
    /// 模糊兜底候选缓存；使用 `Arc` 支持无锁快照扫描，写入时按需写时复制。
    fuzzy_cache: RefCell<Option<Arc<Vec<FuzzyCandidate>>>>,
    /// 当前生效的保留策略（启动时从 `app_settings` 加载，保存时同步更新）。
    retention_policy: Cell<RetentionPolicy>,
}

impl Db {
    /// 返回默认数据库路径 `~/.pyclipboard-history/storage/clipboard.db`（不创建目录）。
    pub fn default_path() -> Result<PathBuf, DbError> {
        let home = dirs::home_dir().ok_or(DbError::HomeDirNotFound)?;
        Ok(home
            .join(".pyclipboard-history")
            .join("storage")
            .join("clipboard.db"))
    }

    /// 打开默认数据库 `~/.pyclipboard-history/storage/clipboard.db`，自动创建目录。
    pub fn open_default() -> Result<Self, DbError> {
        let path = Self::default_path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::open(path)
    }

    /// 打开（不存在则创建）指定路径的数据库，并初始化 PRAGMA 与 schema。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref().to_path_buf();
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "cache_size", -20_000i64)?;
        conn.pragma_update(None, "mmap_size", 67_108_864i64)?;

        let db = Self {
            conn,
            path,
            fuzzy_cache: RefCell::new(None),
            retention_policy: Cell::new(RetentionPolicy::default()),
        };
        db.init()?;
        Ok(db)
    }

    /// 数据库文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 初始化基表、索引、列兼容、FTS 与健康自检。
    fn init(&self) -> Result<(), DbError> {
        self.conn.execute_batch(SCHEMA_BASE)?;
        self.apply_column_compat()?;
        self.conn.execute_batch(DROP_LEGACY_INDEXES)?;
        self.set_user_version()?;
        self.ensure_fts()?;
        if self.fts_health_check()? {
            self.rebuild_fts()?;
        }
        self.load_retention_policy_from_db()?;
        Ok(())
    }

    /// 从 `app_settings` 读取保留策略并刷新内存缓存。
    fn load_retention_policy_from_db(&self) -> Result<RetentionPolicy, DbError> {
        let mut pairs: Vec<(String, String)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT key, value FROM app_settings WHERE key LIKE 'retention.%'")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in rows {
                pairs.push(row?);
            }
        }
        let policy =
            RetentionPolicy::from_kv_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        self.retention_policy.set(policy);
        Ok(policy)
    }

    /// 获取当前持久化的保留策略（不存在配置时返回默认值）。
    pub fn get_retention_policy(&self) -> Result<RetentionPolicy, DbError> {
        self.load_retention_policy_from_db()
    }

    /// 读取任意应用设置项；不存在时返回 `None`。
    pub fn get_app_setting(&self, key: &str) -> Result<Option<String>, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM app_settings WHERE key = ?1")?;
        let mut rows = stmt.query([key])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
    }

    /// 写入（`Some`）或删除（`None`）单个应用设置项。
    pub fn set_app_setting(&self, key: &str, value: Option<&str>) -> Result<(), DbError> {
        match value {
            Some(value) => {
                self.conn.execute(
                    "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )?;
            }
            None => {
                self.conn
                    .execute("DELETE FROM app_settings WHERE key = ?1", [key])?;
            }
        }
        Ok(())
    }

    /// 持久化保存保留策略到 `app_settings` 表，并更新内存缓存。
    pub fn set_retention_policy(&self, mut policy: RetentionPolicy) -> Result<(), DbError> {
        if policy.max_age_days < 0 {
            policy.max_age_days = 0;
        }
        {
            let tx = self.conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )?;
                for (key, value) in policy.to_kv_pairs() {
                    stmt.execute(params![key, value])?;
                }
            }
            tx.commit()?;
        }
        self.retention_policy.set(policy);
        self.invalidate_fuzzy_cache();
        Ok(())
    }

    /// 统计当前历史记录数与图片目录磁盘占用。
    pub fn storage_stats(&self, store: &ImageStore) -> Result<StorageStats, DbError> {
        let (total, favorites, images): (i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN is_favorite != 0 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN data_type = 'IMAGE' THEN 1 ELSE 0 END), 0)
             FROM clipboard_history",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(StorageStats {
            total_entries: usize::try_from(total.max(0)).unwrap_or(0),
            favorite_entries: usize::try_from(favorites.max(0)).unwrap_or(0),
            image_entries: usize::try_from(images.max(0)).unwrap_or(0),
            image_dir_bytes: store.total_storage_bytes(),
        })
    }

    /// 只做加法式兼容：补齐缺失的列，绝不 DROP。
    fn apply_column_compat(&self) -> Result<(), DbError> {
        // preview_base64 为历史兼容列；pinyin 两列为搜索派生列；note 为可搜索备注列；
        // html_content / rtf_content 为富文本按需存储列（不进入 FTS 索引）。
        for column in [
            "preview_base64",
            "content_pinyin",
            "content_initials",
            "note",
            "html_content",
            "rtf_content",
        ] {
            if !self.column_exists("clipboard_history", column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE clipboard_history ADD COLUMN {column} TEXT"
                ))?;
            }
        }
        // line_count / char_count 为文本摘要持久化统计列，group_id 为自定义分组外键列，均不在 FTS 索引中。
        for column in ["line_count", "char_count", "group_id"] {
            if !self.column_exists("clipboard_history", column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE clipboard_history ADD COLUMN {column} INTEGER"
                ))?;
            }
        }
        // 索引需在 group_id 列确保存在后再创建，兼容老库原地升级。
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_group_ts ON clipboard_history(group_id, timestamp DESC);",
        )?;
        Ok(())
    }

    /// 设置 `user_version`（与 Electron 版保持一致，仅在版本 < 1 时置为 1）。
    fn set_user_version(&self) -> Result<(), DbError> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 1 {
            self.conn.execute_batch("PRAGMA user_version = 1")?;
        }
        Ok(())
    }

    /// 仅在 FTS 表缺失时创建；老库缺少 `note` 列时一次性重建以升级索引。
    fn ensure_fts(&self) -> Result<(), DbError> {
        if self.table_exists("clipboard_history_fts")? {
            if !self.column_exists("clipboard_history_fts", "note")? {
                self.rebuild_fts()?;
                return Ok(());
            }
            self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;
            return Ok(());
        }

        self.conn.execute_batch(CREATE_FTS_TABLE)?;
        self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;

        let base_count = self.history_count()?;
        if base_count > 0 {
            self.conn.execute(
                r#"INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials, note)
                   SELECT id, content, preview, content_pinyin, content_initials, note FROM clipboard_history"#,
                [],
            )?;
        }
        Ok(())
    }

    /// 重建 FTS：drop 触发器与虚拟表后重建，并 INSERT-SELECT 全量回灌。
    pub fn rebuild_fts(&self) -> Result<(), DbError> {
        self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS clipboard_history_ai;
             DROP TRIGGER IF EXISTS clipboard_history_ad;
             DROP TRIGGER IF EXISTS clipboard_history_au;
             DROP TABLE IF EXISTS clipboard_history_fts;",
        )?;
        self.conn.execute_batch(CREATE_FTS_TABLE)?;
        self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;
        self.conn.execute(
            r#"INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials, note)
               SELECT id, content, preview, content_pinyin, content_initials, note FROM clipboard_history"#,
            [],
        )?;
        Ok(())
    }

    /// FTS 索引健康自检：返回 `true` 表示需要重建。
    ///
    /// 基表为空视为健康；否则比较「已索引文档数」与基表行数，低于 50% 判为索引残缺。
    ///
    /// 注意：这里用 `_docsize`（每个已索引文档一行）而不是 `_idx` 的行数。
    /// 在 SQLite 3.53（rusqlite bundled）下，`_idx` 的行数取决于分段布局，
    /// 批量 `INSERT-SELECT` 重建后可能只有 1 行，直接对比 `_idx` 会把健康索引误判为损坏，
    /// 导致每次启动都重建（正是本步要避免的 Electron 旧行为）。`_docsize` 行数
    /// 始终等于已索引文档数，语义等价且跨版本稳定。
    pub fn fts_health_check(&self) -> Result<bool, DbError> {
        let base_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM clipboard_history", [], |row| {
                    row.get(0)
                })?;
        if base_count == 0 {
            return Ok(false);
        }
        let indexed_count: i64 = if self.table_exists("clipboard_history_fts_docsize")? {
            self.conn.query_row(
                "SELECT COUNT(*) FROM clipboard_history_fts_docsize",
                [],
                |row| row.get(0),
            )?
        } else {
            // 兜底：极端情况下影子表不存在，退回统计 `_idx`。
            self.conn.query_row(
                "SELECT COUNT(*) FROM clipboard_history_fts_idx",
                [],
                |row| row.get(0),
            )?
        };
        Ok((indexed_count as f64) < (base_count as f64) * 0.5)
    }

    /// 按筛选条件查询历史，支持可选的子串搜索。
    ///
    /// 搜索语义与 Electron 一致：`trim()` 后作为单个 `%token%`，对
    /// content / preview / content_pinyin / content_initials / note 五列 LIKE 后 UNION，
    /// 外层 `id IN (子查询)`，再按 timestamp 倒序分页。
    pub fn get_history(
        &self,
        filter: HistoryFilter,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<HistoryEntry>, DbError> {
        let token = query.map(str::trim).filter(|s| !s.is_empty());

        let mut params: Vec<Value> = Vec::new();
        let sql = match token {
            Some(token) => {
                let like = format!("%{token}%");
                let mut sql = String::from(SELECT_COLUMNS);
                sql.push_str(" WHERE ");
                if let Some(data_type) = filter.data_type() {
                    sql.push_str("data_type = ? AND ");
                    params.push(Value::Text(data_type.to_string()));
                } else if filter.favorites_only() {
                    sql.push_str("is_favorite = 1 AND ");
                } else if let Some(group_id) = filter.group_id() {
                    sql.push_str("group_id = ? AND ");
                    params.push(Value::Integer(group_id));
                }
                sql.push_str("id IN ");
                sql.push_str(SEARCH_SUBQUERY);
                sql.push_str(" ORDER BY timestamp DESC LIMIT ? OFFSET ?");
                for _ in 0..5 {
                    params.push(Value::Text(like.clone()));
                }
                sql
            }
            None => {
                let mut sql = String::from(SELECT_COLUMNS);
                if let Some(data_type) = filter.data_type() {
                    sql.push_str(" WHERE data_type = ?");
                    params.push(Value::Text(data_type.to_string()));
                } else if filter.favorites_only() {
                    sql.push_str(" WHERE is_favorite = 1");
                } else if let Some(group_id) = filter.group_id() {
                    sql.push_str(" WHERE group_id = ?");
                    params.push(Value::Integer(group_id));
                }
                sql.push_str(" ORDER BY timestamp DESC LIMIT ? OFFSET ?");
                sql
            }
        };

        params.push(Value::Integer(limit));
        params.push(Value::Integer(offset));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), map_entry)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 按筛选条件查询轻量级历史摘要（省略 TEXT 行的完整 `content`）。
    pub fn get_history_summaries(
        &self,
        filter: HistoryFilter,
        query: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<HistoryEntrySummary>, DbError> {
        let token = query.map(str::trim).filter(|s| !s.is_empty());

        let mut params: Vec<Value> = Vec::new();
        let sql = match token {
            Some(token) => {
                let like = format!("%{token}%");
                let mut sql = String::from(SELECT_SUMMARY_COLUMNS);
                sql.push_str(" WHERE ");
                if let Some(data_type) = filter.data_type() {
                    sql.push_str("data_type = ? AND ");
                    params.push(Value::Text(data_type.to_string()));
                } else if filter.favorites_only() {
                    sql.push_str("is_favorite = 1 AND ");
                } else if let Some(group_id) = filter.group_id() {
                    sql.push_str("group_id = ? AND ");
                    params.push(Value::Integer(group_id));
                }
                sql.push_str("id IN ");
                sql.push_str(SEARCH_SUBQUERY);
                sql.push_str(" ORDER BY timestamp DESC LIMIT ? OFFSET ?");
                for _ in 0..5 {
                    params.push(Value::Text(like.clone()));
                }
                sql
            }
            None => {
                let mut sql = String::from(SELECT_SUMMARY_COLUMNS);
                if let Some(data_type) = filter.data_type() {
                    sql.push_str(" WHERE data_type = ?");
                    params.push(Value::Text(data_type.to_string()));
                } else if filter.favorites_only() {
                    sql.push_str(" WHERE is_favorite = 1");
                } else if let Some(group_id) = filter.group_id() {
                    sql.push_str(" WHERE group_id = ?");
                    params.push(Value::Integer(group_id));
                }
                sql.push_str(" ORDER BY timestamp DESC LIMIT ? OFFSET ?");
                sql
            }
        };

        params.push(Value::Integer(limit));
        params.push(Value::Integer(offset));

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), map_entry_summary)?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 按 id 查询单条记录。
    pub fn get_by_id(&self, id: i64) -> Result<Option<HistoryEntry>, DbError> {
        let sql = format!("{SELECT_COLUMNS} WHERE id = ?");
        let entry = self.conn.query_row(&sql, [id], map_entry).optional()?;
        Ok(entry)
    }

    /// 按 id 查询单条轻量摘要。
    pub fn get_entry_summary_by_id(&self, id: i64) -> Result<Option<HistoryEntrySummary>, DbError> {
        let sql = format!("{SELECT_SUMMARY_COLUMNS} WHERE id = ?");
        let entry = self
            .conn
            .query_row(&sql, [id], map_entry_summary)
            .optional()?;
        Ok(entry)
    }

    /// 按 id 读取单条记录的完整 `content`（供按需粘贴、悬停预览与编辑使用）。
    pub fn get_entry_content(&self, id: i64) -> Result<Option<String>, DbError> {
        let content = self
            .conn
            .query_row(
                "SELECT content FROM clipboard_history WHERE id = ?",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(content)
    }

    /// 按 id 按需读取单条记录的 `(html_content, rtf_content)`（仅在粘贴/复制时调用，避免列表查询加载大字段）。
    pub fn get_rich_formats(&self, id: i64) -> Result<(Option<String>, Option<String>), DbError> {
        let pair = self
            .conn
            .query_row(
                "SELECT html_content, rtf_content FROM clipboard_history WHERE id = ?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(pair.unwrap_or((None, None)))
    }

    /// 幂等后台回填旧库缺失的 `line_count` 与 `char_count`（不触发 FTS 重建）。
    pub fn backfill_text_metrics(&self) -> Result<usize, DbError> {
        let mut rows: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, content FROM clipboard_history
                 WHERE data_type IN ('TEXT', 'FILES')
                   AND (line_count IS NULL OR char_count IS NULL)",
            )?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in mapped {
                rows.push(row?);
            }
        }
        if rows.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE clipboard_history SET line_count = ?, char_count = ? WHERE id = ?",
            )?;
            for (id, content) in &rows {
                let line_count = count_lines(content) as i64;
                let char_count = content.chars().count() as i64;
                stmt.execute(params![line_count, char_count, id])?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    /// 按内容哈希查询已有记录的 id。
    pub fn get_by_hash(&self, content_hash: &str) -> Result<Option<i64>, DbError> {
        let id = self
            .conn
            .query_row(
                "SELECT id FROM clipboard_history WHERE content_hash = ? LIMIT 1",
                [content_hash],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// 首次调用时填充缓存，返回模糊候选列表的 `Arc` 快照供调用方在锁外评分。
    pub fn fuzzy_candidates_snapshot(&self) -> Result<Arc<Vec<FuzzyCandidate>>, DbError> {
        self.ensure_fuzzy_cache()?;
        let cache = self.fuzzy_cache.borrow();
        Ok(Arc::clone(cache.as_ref().expect("模糊候选缓存应已填充")))
    }

    /// 模糊兜底查询：仅匹配 TEXT 行的 content / content_pinyin。
    ///
    /// 评分语义对齐 Electron 版 fuse.js：归一化编辑距离 ≤ 0.3 即命中，允许
    /// 任意位置子串、大小写不敏感、相邻字符互换算一次编辑。查询长度不足
    /// 4 个字符、筛选为 IMAGE 或没有候选时返回空列表。
    ///
    /// 与 Electron 不同的是结果尊重当前筛选：`Favorites` 只并入收藏项，
    /// `IMAGE` 直接不触发（Electron 在两种筛选下也会混入文本结果）。
    pub fn fuzzy_search(
        &self,
        query: &str,
        filter: HistoryFilter,
        limit: i64,
    ) -> Result<Vec<HistoryEntry>, DbError> {
        if filter == HistoryFilter::Image {
            return Ok(Vec::new());
        }
        let trimmed = query.trim();
        if trimmed.chars().count() < MIN_FUZZY_QUERY_CHARS {
            return Ok(Vec::new());
        }
        if FuzzyQuery::new(trimmed).is_none() {
            return Ok(Vec::new());
        }

        let candidates = self.fuzzy_candidates_snapshot()?;
        let ids = score_fuzzy_candidates(&candidates, trimmed, filter, limit);
        self.fetch_entries_by_ids(&ids)
    }

    /// 一次性拼音回填：仅处理含 CJK 且拼音列为 `NULL` 的 TEXT 行。
    ///
    /// 更新后必须重建 FTS（外部内容表的 UPDATE 不会更新索引）；重复执行幂等，
    /// 只有确实发生更新时才重建索引。
    pub fn backfill_pinyin(&self) -> Result<BackfillReport, DbError> {
        let mut rows: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, content FROM clipboard_history
                 WHERE data_type IN ('TEXT', 'FILES')
                   AND (content_pinyin IS NULL OR content_initials IS NULL)",
            )?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in mapped {
                rows.push(row?);
            }
        }

        let mut updated = 0usize;
        let mut skipped = 0usize;
        if !rows.is_empty() {
            let tx = self.conn.unchecked_transaction()?;
            for (id, content) in &rows {
                match derive_pinyin(content) {
                    Some((pinyin, initials)) => {
                        tx.execute(
                            "UPDATE clipboard_history
                             SET content_pinyin = ?, content_initials = ?
                             WHERE id = ?",
                            params![pinyin, initials, id],
                        )?;
                        updated += 1;
                    }
                    // 不含 CJK 的行无需拼音，保持 NULL。
                    None => skipped += 1,
                }
            }
            tx.commit()?;
        }

        if updated > 0 {
            self.rebuild_fts()?;
            self.invalidate_fuzzy_cache();
        }
        Ok(BackfillReport { updated, skipped })
    }

    /// 按 id 批量取完整条目，按 timestamp 倒序（与 Electron 版一致）；
    /// 已在快照评分与回表之间被删除的 ID 会被静默忽略而不报错。
    pub fn fetch_entries_by_ids(&self, ids: &[i64]) -> Result<Vec<HistoryEntry>, DbError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!("{SELECT_COLUMNS} WHERE id IN ({placeholders}) ORDER BY timestamp DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params_from_iter(ids.iter().copied().map(Value::Integer)),
            map_entry,
        )?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 按 id 批量取轻量级摘要，按 timestamp 倒序（省略 TEXT 行的完整 `content`）。
    pub fn fetch_entry_summaries_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<HistoryEntrySummary>, DbError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "{SELECT_SUMMARY_COLUMNS} WHERE id IN ({placeholders}) ORDER BY timestamp DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params_from_iter(ids.iter().copied().map(Value::Integer)),
            map_entry_summary,
        )?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(row?);
        }
        Ok(entries)
    }

    /// 确保模糊候选缓存已加载（TEXT 行，按 timestamp 倒序）。
    fn ensure_fuzzy_cache(&self) -> Result<(), DbError> {
        if self.fuzzy_cache.borrow().is_some() {
            return Ok(());
        }
        let candidates = self.load_fuzzy_candidates()?;
        *self.fuzzy_cache.borrow_mut() = Some(Arc::new(candidates));
        Ok(())
    }

    /// 读取全部 TEXT / FILES 候选及带备注的其他类型候选并转小写，供模糊匹配复用。
    fn load_fuzzy_candidates(&self) -> Result<Vec<FuzzyCandidate>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, data_type, content, COALESCE(content_pinyin, ''), COALESCE(note, ''), is_favorite, group_id
             FROM clipboard_history
             WHERE data_type IN ('TEXT', 'FILES') OR (note IS NOT NULL AND note != '')
             ORDER BY timestamp DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            let id: i64 = row.get(0)?;
            let data_type: String = row.get(1)?;
            let is_text = data_type == "TEXT";
            let is_files = data_type == "FILES";
            let content: String = if is_text || is_files {
                row.get(2)?
            } else {
                String::new()
            };
            let pinyin: String = if is_text || is_files {
                row.get(3)?
            } else {
                String::new()
            };
            let note: String = row.get(4)?;
            let is_favorite: i64 = row.get(5)?;
            let group_id: Option<i64> = row.get(6)?;
            Ok(FuzzyCandidate::new(
                id,
                is_text,
                is_files,
                &content,
                &pinyin,
                &note,
                is_favorite != 0,
                group_id,
            ))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        Ok(candidates)
    }

    /// 缓存已加载时，把新插入的 TEXT / FILES 条目放到最前面（timestamp 最新）。
    fn cache_push(
        &self,
        id: i64,
        is_text: bool,
        is_files: bool,
        content: &str,
        pinyin: Option<&str>,
    ) {
        let mut cache = self.fuzzy_cache.borrow_mut();
        let Some(candidates) = cache.as_mut() else {
            return;
        };
        Arc::make_mut(candidates).insert(
            0,
            FuzzyCandidate::new(
                id,
                is_text,
                is_files,
                content,
                pinyin.unwrap_or_default(),
                "",
                false,
                None,
            ),
        );
    }

    /// 缓存已加载时，移除被删除的条目。
    fn cache_remove(&self, id: i64) {
        self.cache_remove_ids(&[id]);
    }

    /// 缓存已加载时，按写时复制（`Arc::make_mut`）增量移除一组被淘汰或删除的条目 ID。
    fn cache_remove_ids(&self, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let mut cache = self.fuzzy_cache.borrow_mut();
        let Some(candidates) = cache.as_mut() else {
            return;
        };
        if ids.len() == 1 {
            let target = ids[0];
            if candidates.iter().any(|candidate| candidate.id == target) {
                Arc::make_mut(candidates).retain(|candidate| candidate.id != target);
            }
        } else {
            let id_set: HashSet<i64> = ids.iter().copied().collect();
            if candidates
                .iter()
                .any(|candidate| id_set.contains(&candidate.id))
            {
                Arc::make_mut(candidates).retain(|candidate| !id_set.contains(&candidate.id));
            }
        }
    }

    /// 缓存已加载时，同步收藏状态（影响 Favorites 筛选下的模糊结果）。
    fn cache_set_favorite(&self, id: i64, is_favorite: bool) {
        let mut cache = self.fuzzy_cache.borrow_mut();
        if let Some(candidates) = cache.as_mut() {
            if let Some(pos) = candidates.iter().position(|candidate| candidate.id == id) {
                if candidates[pos].is_favorite != is_favorite {
                    Arc::make_mut(candidates)[pos].is_favorite = is_favorite;
                }
            }
        }
    }

    /// 缓存已加载时，同步条目的分组归属（影响自定义分组筛选下的模糊结果）。
    fn cache_set_group(&self, id: i64, group_id: Option<i64>) {
        let mut cache = self.fuzzy_cache.borrow_mut();
        if let Some(candidates) = cache.as_mut() {
            if let Some(pos) = candidates.iter().position(|candidate| candidate.id == id) {
                if candidates[pos].group_id != group_id {
                    Arc::make_mut(candidates)[pos].group_id = group_id;
                }
            }
        }
    }

    /// 缓存已加载时，清空已删除分组的成员标记。
    fn cache_clear_group(&self, group_id: i64) {
        let mut cache = self.fuzzy_cache.borrow_mut();
        if let Some(candidates) = cache.as_mut() {
            if candidates
                .iter()
                .any(|candidate| candidate.group_id == Some(group_id))
            {
                for candidate in Arc::make_mut(candidates) {
                    if candidate.group_id == Some(group_id) {
                        candidate.group_id = None;
                    }
                }
            }
        }
    }

    /// 使模糊候选缓存失效（下次查询时重读）。
    fn invalidate_fuzzy_cache(&self) {
        *self.fuzzy_cache.borrow_mut() = None;
    }

    /// 新增记录；按 hash 去重，重复时仅提升 timestamp 并返回原 id。
    ///
    /// 新插入的 `TEXT` / `FILES` 行会派生并写入 `content_pinyin` / `content_initials`
    /// 以及 `line_count` / `char_count`；重复内容只提升时间戳；图片等其他类型保持 `NULL`。
    pub fn add_entry(
        &self,
        data_type: &str,
        content: &str,
        content_hash: &str,
        preview: Option<&str>,
        thumbnail_path: Option<&str>,
    ) -> Result<i64, DbError> {
        self.add_entry_with_rich_formats(
            data_type,
            content,
            content_hash,
            preview,
            thumbnail_path,
            None,
            None,
        )
    }

    /// 新增记录并可选写入 `html_content` / `rtf_content`（仅 `TEXT` 生效）；
    /// 重复内容命中 `content_hash` 时提升时间戳，并在新捕获携带富文本时刷新对应富文本列。
    #[allow(clippy::too_many_arguments)]
    pub fn add_entry_with_rich_formats(
        &self,
        data_type: &str,
        content: &str,
        content_hash: &str,
        preview: Option<&str>,
        thumbnail_path: Option<&str>,
        html_content: Option<&str>,
        rtf_content: Option<&str>,
    ) -> Result<i64, DbError> {
        let (id, pruned_images) = self.add_entry_with_rich_formats_returning_pruned_images(
            data_type,
            content,
            content_hash,
            preview,
            thumbnail_path,
            html_content,
            rtf_content,
        )?;
        if !pruned_images.is_empty() {
            let store = ImageStore::from_db_path(&self.path);
            for (img, thumb) in &pruned_images {
                store.remove_entry_files(img.as_deref(), thumb.as_deref());
            }
        }
        Ok(id)
    }

    /// 新增记录并执行数据库侧保留策略裁剪，但不直接删除磁盘上的淘汰图片文件，
    /// 而是返回待清理的 [`ImagePathPair`] 供调用方在释放 `Mutex<Db>` 后再执行文件删除。
    pub fn add_entry_returning_pruned_images(
        &self,
        data_type: &str,
        content: &str,
        content_hash: &str,
        preview: Option<&str>,
        thumbnail_path: Option<&str>,
    ) -> Result<(i64, Vec<ImagePathPair>), DbError> {
        self.add_entry_with_rich_formats_returning_pruned_images(
            data_type,
            content,
            content_hash,
            preview,
            thumbnail_path,
            None,
            None,
        )
    }

    /// 新增记录（带可选 HTML/RTF 富文本负载）并执行数据库侧保留策略裁剪，返回待在锁外删除的淘汰图片路径。
    #[allow(clippy::too_many_arguments)]
    pub fn add_entry_with_rich_formats_returning_pruned_images(
        &self,
        data_type: &str,
        content: &str,
        content_hash: &str,
        preview: Option<&str>,
        thumbnail_path: Option<&str>,
        html_content: Option<&str>,
        rtf_content: Option<&str>,
    ) -> Result<(i64, Vec<ImagePathPair>), DbError> {
        let html_content = if data_type == "TEXT" {
            html_content.filter(|s| !s.is_empty())
        } else {
            None
        };
        let rtf_content = if data_type == "TEXT" {
            rtf_content.filter(|s| !s.is_empty())
        } else {
            None
        };

        if let Some(id) = self.get_by_hash(content_hash)? {
            if html_content.is_some() || rtf_content.is_some() {
                self.conn.execute(
                    "UPDATE clipboard_history
                     SET timestamp = CURRENT_TIMESTAMP,
                         html_content = COALESCE(?1, html_content),
                         rtf_content = COALESCE(?2, rtf_content)
                     WHERE id = ?3",
                    params![html_content, rtf_content, id],
                )?;
            } else {
                self.conn.execute(
                    "UPDATE clipboard_history SET timestamp = CURRENT_TIMESTAMP WHERE id = ?",
                    [id],
                )?;
            }
            return Ok((id, Vec::new()));
        }

        let is_searchable_text = data_type == "TEXT" || data_type == "FILES";
        let pinyin = if is_searchable_text {
            derive_pinyin(content)
        } else {
            None
        };
        let (content_pinyin, content_initials) = match pinyin {
            Some((pinyin, initials)) => (Some(pinyin), Some(initials)),
            None => (None, None),
        };
        let (line_count, char_count) = if is_searchable_text {
            (
                Some(count_lines(content) as i64),
                Some(content.chars().count() as i64),
            )
        } else {
            (None, None)
        };

        self.conn.execute(
            r#"INSERT INTO clipboard_history
                 (data_type, content, preview, thumbnail_path, content_hash, content_pinyin, content_initials, line_count, char_count, html_content, rtf_content)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            params![
                data_type,
                content,
                preview,
                thumbnail_path,
                content_hash,
                content_pinyin,
                content_initials,
                line_count,
                char_count,
                html_content,
                rtf_content
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        if is_searchable_text {
            self.cache_push(
                id,
                data_type == "TEXT",
                data_type == "FILES",
                content,
                content_pinyin.as_deref(),
            );
        }
        let store = ImageStore::from_db_path(&self.path);
        let policy = self.retention_policy.get();
        // 图片目录存储上限只在写入 IMAGE 时复核：文本捕获无需全表扫描图片并逐文件取大小。
        let max_image_storage_mb = if data_type == "IMAGE" {
            policy.max_image_storage_mb
        } else {
            0
        };
        let (_report, pruned_images) = self.prune_history_with_policy_db_only(
            &store,
            RetentionPolicy {
                max_entries: policy.max_entries,
                max_age_days: 0,
                max_image_storage_mb,
                protect_favorites: policy.protect_favorites,
            },
        )?;
        Ok((id, pruned_images))
    }

    /// 按当前持久化的保留策略清理历史并删除关联图片文件。
    pub fn prune_history(&self, store: &ImageStore) -> Result<PruneReport, DbError> {
        self.prune_history_with_policy(store, self.retention_policy.get())
    }

    /// 按当前持久化的保留策略仅清理数据库行，返回待在锁外删除的淘汰图片路径。
    pub fn prune_history_db_only(
        &self,
        store: &ImageStore,
    ) -> Result<(PruneReport, Vec<ImagePathPair>), DbError> {
        self.prune_history_with_policy_db_only(store, self.retention_policy.get())
    }

    /// 按指定保留策略清理历史：依次执行天数过期、条数上限、图片目录存储上限；
    /// 任一规则设为 `0` 时跳过该规则；删除关联图片文件与数据库行，并增量淘汰模糊缓存。
    pub fn prune_history_with_policy(
        &self,
        store: &ImageStore,
        policy: RetentionPolicy,
    ) -> Result<PruneReport, DbError> {
        let (report, pruned_images) = self.prune_history_with_policy_db_only(store, policy)?;
        for (img, thumb) in &pruned_images {
            store.remove_entry_files(img.as_deref(), thumb.as_deref());
        }
        Ok(report)
    }

    /// 按指定保留策略仅删除数据库行并增量更新模糊缓存，返回待在锁外删除的图片路径列表。
    pub fn prune_history_with_policy_db_only(
        &self,
        store: &ImageStore,
        policy: RetentionPolicy,
    ) -> Result<(PruneReport, Vec<ImagePathPair>), DbError> {
        let mut total = PruneReport::default();
        let mut removed_ids: Vec<i64> = Vec::new();
        let mut pruned_images: Vec<ImagePathPair> = Vec::new();

        // 1a. 按最大保留天数清理（先删过期行，确保后续条数上限查询无需嵌套子查询）。
        if policy.max_age_days > 0 {
            let candidates = self.select_age_prune_candidates(policy)?;
            if !candidates.is_empty() {
                let report = self.delete_candidate_rows_db_only(
                    &candidates,
                    &mut removed_ids,
                    &mut pruned_images,
                )?;
                total.removed += report.removed;
                total.images_removed += report.images_removed;
            }
        }

        // 1b. 按最大保留条数清理（直接走 idx_favorite_ts_id 索引顺序扫描，无临时 B-Tree）。
        if policy.max_entries > 0 {
            let candidates = self.select_count_prune_candidates(policy)?;
            if !candidates.is_empty() {
                let report = self.delete_candidate_rows_db_only(
                    &candidates,
                    &mut removed_ids,
                    &mut pruned_images,
                )?;
                total.removed += report.removed;
                total.images_removed += report.images_removed;
            }
        }

        // 2. 按图片目录存储上限清理（从最旧的符合条件图片开始淘汰）。
        if policy.max_image_storage_mb > 0 {
            let max_bytes = policy.max_image_storage_mb.saturating_mul(1024 * 1024);
            let report = self.prune_image_storage_bytes_db_only(
                store,
                max_bytes,
                policy.protect_favorites,
                &mut removed_ids,
                &mut pruned_images,
            )?;
            total.removed += report.removed;
            total.images_removed += report.images_removed;
        }

        if !removed_ids.is_empty() {
            self.cache_remove_ids(&removed_ids);
        }

        Ok((total, pruned_images))
    }

    /// 构造按保留天数淘汰的直接索引查询 SQL（仅 IMAGE 行读取 `content`）。
    fn age_prune_sql(protect_favorites: bool) -> &'static str {
        if protect_favorites {
            "SELECT id, data_type, CASE WHEN data_type = 'IMAGE' THEN content ELSE NULL END, thumbnail_path
             FROM clipboard_history
             WHERE is_favorite = 0
               AND group_id IS NULL
               AND timestamp IS NOT NULL
               AND timestamp < datetime('now', ?1)
             ORDER BY timestamp DESC, id DESC"
        } else {
            "SELECT id, data_type, CASE WHEN data_type = 'IMAGE' THEN content ELSE NULL END, thumbnail_path
             FROM clipboard_history
             WHERE timestamp IS NOT NULL
               AND timestamp < datetime('now', ?1)"
        }
    }

    /// 构造按保留条数淘汰的直接索引查询 SQL（仅 IMAGE 行读取 `content`）。
    fn count_prune_sql(protect_favorites: bool) -> &'static str {
        if protect_favorites {
            "SELECT id, data_type, CASE WHEN data_type = 'IMAGE' THEN content ELSE NULL END, thumbnail_path
             FROM clipboard_history
             WHERE is_favorite = 0
               AND group_id IS NULL
             ORDER BY timestamp DESC, id DESC
             LIMIT -1 OFFSET ?1"
        } else {
            "SELECT id, data_type, CASE WHEN data_type = 'IMAGE' THEN content ELSE NULL END, thumbnail_path
             FROM clipboard_history
             ORDER BY timestamp DESC, id DESC
             LIMIT -1 OFFSET ?1"
        }
    }

    /// 查询因超过保留天数需要删除的候选行。
    fn select_age_prune_candidates(
        &self,
        policy: RetentionPolicy,
    ) -> Result<Vec<PruneCandidate>, DbError> {
        let age_modifier = format!("-{} days", policy.max_age_days);
        let sql = Self::age_prune_sql(policy.protect_favorites);
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![age_modifier], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        Ok(candidates)
    }

    /// 查询因超出最大保留条数需要删除的候选行。
    fn select_count_prune_candidates(
        &self,
        policy: RetentionPolicy,
    ) -> Result<Vec<PruneCandidate>, DbError> {
        let max_entries = i64::try_from(policy.max_entries).unwrap_or(i64::MAX);
        let sql = Self::count_prune_sql(policy.protect_favorites);
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![max_entries], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        Ok(candidates)
    }

    /// 按图片磁盘总字节数上限从最旧图片开始淘汰（受保护收藏及已分组图片不删除）；
    /// 仅删除数据库行并把关联图片路径追加到 `pruned_images`。
    fn prune_image_storage_bytes_db_only(
        &self,
        store: &ImageStore,
        max_bytes: u64,
        protect_favorites: bool,
        removed_ids: &mut Vec<i64>,
        pruned_images: &mut Vec<ImagePathPair>,
    ) -> Result<PruneReport, DbError> {
        let mut image_rows: Vec<(i64, String, Option<String>, bool, u64)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, content, thumbnail_path, is_favorite, group_id
                 FROM clipboard_history
                 WHERE data_type = 'IMAGE'
                 ORDER BY timestamp ASC, id ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let content: String = row.get(1)?;
                let thumbnail_path: Option<String> = row.get(2)?;
                let is_favorite: i64 = row.get(3)?;
                let group_id: Option<i64> = row.get(4)?;
                Ok((
                    id,
                    content,
                    thumbnail_path,
                    is_favorite != 0 || group_id.is_some(),
                ))
            })?;
            for row in rows {
                let (id, content, thumbnail_path, is_protected) = row?;
                let bytes = store.entry_files_size(Some(&content), thumbnail_path.as_deref());
                image_rows.push((id, content, thumbnail_path, is_protected, bytes));
            }
        }

        let mut total_bytes: u64 = image_rows
            .iter()
            .fold(0u64, |acc, (_, _, _, _, size)| acc.saturating_add(*size));
        if total_bytes <= max_bytes {
            return Ok(PruneReport::default());
        }

        let mut to_delete: Vec<PruneCandidate> = Vec::new();
        for (id, content, thumbnail_path, is_protected, size) in image_rows {
            if total_bytes <= max_bytes {
                break;
            }
            if protect_favorites && is_protected {
                continue;
            }
            total_bytes = total_bytes.saturating_sub(size);
            to_delete.push((id, "IMAGE".to_owned(), Some(content), thumbnail_path));
        }

        if to_delete.is_empty() {
            return Ok(PruneReport::default());
        }
        self.delete_candidate_rows_db_only(&to_delete, removed_ids, pruned_images)
    }

    /// 在事务中批量删除候选数据库行，并收集被删除的 ID 与待在锁外清理的 IMAGE 路径对。
    fn delete_candidate_rows_db_only(
        &self,
        candidates: &[PruneCandidate],
        removed_ids: &mut Vec<i64>,
        pruned_images: &mut Vec<ImagePathPair>,
    ) -> Result<PruneReport, DbError> {
        let mut images_removed = 0usize;
        for (_, data_type, image_path, thumbnail_path) in candidates {
            if data_type == "IMAGE" {
                pruned_images.push((image_path.clone(), thumbnail_path.clone()));
                images_removed += 1;
            }
        }

        let mut removed = 0usize;
        {
            let tx = self.conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare("DELETE FROM clipboard_history WHERE id = ?")?;
                for (id, _, _, _) in candidates {
                    let count = stmt.execute([id])?;
                    if count > 0 {
                        removed += count;
                        removed_ids.push(*id);
                    }
                }
            }
            tx.commit()?;
        }

        Ok(PruneReport {
            removed,
            images_removed,
        })
    }

    /// 分级批量清空历史记录：删除匹配行及其图片文件，并在删除后使模糊缓存失效。
    pub fn clear_history(&self, store: &ImageStore, mode: ClearMode) -> Result<usize, DbError> {
        match mode {
            ClearMode::NonFavorites => self.clear_non_favorites(store),
            ClearMode::OlderThanDays {
                days,
                protect_favorites,
            } => {
                if days <= 0 {
                    return Ok(0);
                }
                let age_modifier = format!("-{days} days");
                let fav_clause = if protect_favorites {
                    "AND is_favorite = 0 AND group_id IS NULL"
                } else {
                    ""
                };
                let mut image_rows: Vec<(String, Option<String>)> = Vec::new();
                {
                    let sql = format!(
                        "SELECT content, thumbnail_path
                         FROM clipboard_history
                         WHERE data_type = 'IMAGE'
                           AND timestamp IS NOT NULL
                           AND timestamp < datetime('now', ?1)
                           {fav_clause}"
                    );
                    let mut stmt = self.conn.prepare(&sql)?;
                    let rows = stmt
                        .query_map(params![age_modifier], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    for row in rows {
                        image_rows.push(row?);
                    }
                }
                for (content, thumbnail_path) in &image_rows {
                    store.remove_entry_files(Some(content), thumbnail_path.as_deref());
                }
                let delete_sql = format!(
                    "DELETE FROM clipboard_history
                     WHERE timestamp IS NOT NULL
                       AND timestamp < datetime('now', ?1)
                       {fav_clause}"
                );
                let removed = self.conn.execute(&delete_sql, params![age_modifier])?;
                if removed > 0 {
                    self.invalidate_fuzzy_cache();
                }
                Ok(removed)
            }
            ClearMode::AllIncludingFavorites => {
                let mut image_rows: Vec<(String, Option<String>)> = Vec::new();
                {
                    let mut stmt = self.conn.prepare(
                        "SELECT content, thumbnail_path
                         FROM clipboard_history
                         WHERE data_type = 'IMAGE'",
                    )?;
                    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    for row in rows {
                        image_rows.push(row?);
                    }
                }
                for (content, thumbnail_path) in &image_rows {
                    store.remove_entry_files(Some(content), thumbnail_path.as_deref());
                }
                let removed = self.conn.execute("DELETE FROM clipboard_history", [])?;
                if removed > 0 {
                    self.invalidate_fuzzy_cache();
                }
                Ok(removed)
            }
        }
    }

    /// 批量清空所有非收藏且未分组记录：保留收藏与已分组条目，先删图片原图与缩略图再删数据库行。
    pub fn clear_non_favorites(&self, store: &ImageStore) -> Result<usize, DbError> {
        let mut image_rows: Vec<(String, Option<String>)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT content, thumbnail_path
                 FROM clipboard_history
                 WHERE is_favorite = 0 AND group_id IS NULL AND data_type = 'IMAGE'",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in rows {
                image_rows.push(row?);
            }
        }

        for (content, thumbnail_path) in &image_rows {
            store.remove_entry_files(Some(content), thumbnail_path.as_deref());
        }

        let removed = self.conn.execute(
            "DELETE FROM clipboard_history WHERE is_favorite = 0 AND group_id IS NULL",
            [],
        )?;
        if removed > 0 {
            self.invalidate_fuzzy_cache();
        }
        Ok(removed)
    }

    /// 编辑已有历史条目的文本内容（仅 `TEXT`）与/或可搜索备注（任意类型）。
    ///
    /// - `TEXT` 条目传入 `Some(content)` 时会校验非空白，并同步更新 `preview`、`content_hash`、
    ///   `content_pinyin`、`content_initials`；若新 `content_hash` 与其他行冲突，返回
    ///   [`DbError::DuplicateContent`] 拒绝保存，避免库内出现两条内容相同但哈希去重失准的记录。
    /// - 非 `TEXT` 条目（如 `IMAGE`）忽略 `content` 参数，仅更新 `note`。
    /// - `note` 为空或纯空白时会清空为 `NULL`。
    /// - 更新会触发 `clipboard_history_au` 同步 FTS5，并使 `fuzzy_cache` 失效。
    pub fn update_entry(
        &self,
        id: i64,
        content: Option<&str>,
        note: Option<&str>,
    ) -> Result<HistoryEntry, DbError> {
        let existing = self.get_by_id(id)?.ok_or(DbError::NotFound(id))?;
        let normalized_note = note.map(str::trim).filter(|s| !s.is_empty());

        if existing.data_type == "TEXT" {
            if let Some(new_content) = content {
                if new_content.trim().is_empty() {
                    return Err(DbError::EmptyContent);
                }
                let preview = text_preview(new_content);
                let content_hash = text_hash(new_content);
                let (content_pinyin, content_initials) = match derive_pinyin(new_content) {
                    Some((pinyin, initials)) => (Some(pinyin), Some(initials)),
                    None => (None, None),
                };
                let duplicate: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT id FROM clipboard_history WHERE content_hash = ? AND id != ? LIMIT 1",
                        params![&content_hash, id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if duplicate.is_some() {
                    return Err(DbError::DuplicateContent);
                }

                let line_count = count_lines(new_content) as i64;
                let char_count = new_content.chars().count() as i64;
                let content_changed = new_content != existing.content;

                if content_changed {
                    // 正文被编辑后清空陈旧的 HTML / RTF 富文本，确保后续粘贴与编辑后的纯文本一致。
                    self.conn.execute(
                        "UPDATE clipboard_history
                         SET content = ?, preview = ?, content_hash = ?, content_pinyin = ?, content_initials = ?, note = ?, line_count = ?, char_count = ?, html_content = NULL, rtf_content = NULL
                         WHERE id = ?",
                        params![
                            new_content,
                            preview,
                            content_hash,
                            content_pinyin,
                            content_initials,
                            normalized_note,
                            line_count,
                            char_count,
                            id
                        ],
                    )?;
                } else {
                    self.conn.execute(
                        "UPDATE clipboard_history
                         SET content = ?, preview = ?, content_hash = ?, content_pinyin = ?, content_initials = ?, note = ?, line_count = ?, char_count = ?
                         WHERE id = ?",
                        params![
                            new_content,
                            preview,
                            content_hash,
                            content_pinyin,
                            content_initials,
                            normalized_note,
                            line_count,
                            char_count,
                            id
                        ],
                    )?;
                }
            } else {
                self.conn.execute(
                    "UPDATE clipboard_history SET note = ? WHERE id = ?",
                    params![normalized_note, id],
                )?;
            }
        } else {
            self.conn.execute(
                "UPDATE clipboard_history SET note = ? WHERE id = ?",
                params![normalized_note, id],
            )?;
        }

        self.invalidate_fuzzy_cache();
        self.get_by_id(id)?.ok_or(DbError::NotFound(id))
    }

    /// 切换收藏状态。
    pub fn toggle_favorite(&self, id: i64) -> Result<(), DbError> {
        let favorite: i64 = self.conn.query_row(
            "UPDATE clipboard_history SET is_favorite = NOT is_favorite WHERE id = ?
             RETURNING is_favorite",
            [id],
            |row| row.get(0),
        )?;
        self.cache_set_favorite(id, favorite != 0);
        Ok(())
    }

    /// 列出全部自定义分组（按 `sort_order ASC, id ASC` 排序）。
    pub fn list_groups(&self) -> Result<Vec<ClipGroup>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, sort_order, COALESCE(created_at, '')
             FROM clip_groups
             ORDER BY sort_order ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ClipGroup {
                id: row.get(0)?,
                name: row.get(1)?,
                sort_order: row.get(2)?,
                created_at: row.get(3)?,
            })
        })?;
        let mut groups = Vec::new();
        for row in rows {
            groups.push(row?);
        }
        Ok(groups)
    }

    /// 新建自定义分组；拒绝空名与忽略大小写的重复名称。
    pub fn create_group(&self, name: &str) -> Result<ClipGroup, DbError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(DbError::EmptyGroupName);
        }
        let lowered = trimmed.to_lowercase();
        let existing = self.list_groups()?;
        if existing
            .iter()
            .any(|group| group.name.to_lowercase() == lowered)
        {
            return Err(DbError::DuplicateGroupName);
        }
        let next_order: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM clip_groups",
            [],
            |row| row.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO clip_groups (name, sort_order) VALUES (?1, ?2)",
            params![trimmed, next_order],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_group_by_id(id)?.ok_or(DbError::GroupNotFound(id))
    }

    /// 重命名自定义分组；拒绝空名与忽略大小写的重复名称。
    pub fn rename_group(&self, id: i64, name: &str) -> Result<ClipGroup, DbError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(DbError::EmptyGroupName);
        }
        let existing = self.list_groups()?;
        if !existing.iter().any(|group| group.id == id) {
            return Err(DbError::GroupNotFound(id));
        }
        let lowered = trimmed.to_lowercase();
        if existing
            .iter()
            .any(|group| group.id != id && group.name.to_lowercase() == lowered)
        {
            return Err(DbError::DuplicateGroupName);
        }
        self.conn.execute(
            "UPDATE clip_groups SET name = ?1 WHERE id = ?2",
            params![trimmed, id],
        )?;
        self.get_group_by_id(id)?.ok_or(DbError::GroupNotFound(id))
    }

    /// 删除自定义分组，并将该分组下所有条目的 `group_id` 置空（保留条目本身）。
    pub fn delete_group(&self, id: i64) -> Result<(), DbError> {
        let deleted = {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE clipboard_history SET group_id = NULL WHERE group_id = ?1",
                [id],
            )?;
            let count = tx.execute("DELETE FROM clip_groups WHERE id = ?1", [id])?;
            tx.commit()?;
            count
        };
        if deleted == 0 {
            return Err(DbError::GroupNotFound(id));
        }
        self.cache_clear_group(id);
        Ok(())
    }

    /// 设置或清空单条历史记录的自定义分组归属，并返回更新后的轻量摘要。
    pub fn set_entry_group(
        &self,
        entry_id: i64,
        group_id: Option<i64>,
    ) -> Result<HistoryEntrySummary, DbError> {
        if let Some(gid) = group_id {
            if self.get_group_by_id(gid)?.is_none() {
                return Err(DbError::GroupNotFound(gid));
            }
        }
        let updated = self.conn.execute(
            "UPDATE clipboard_history SET group_id = ?1 WHERE id = ?2",
            params![group_id, entry_id],
        )?;
        if updated == 0 {
            return Err(DbError::NotFound(entry_id));
        }
        self.cache_set_group(entry_id, group_id);
        self.get_entry_summary_by_id(entry_id)?
            .ok_or(DbError::NotFound(entry_id))
    }

    /// 按 id 查询单个自定义分组。
    pub fn get_group_by_id(&self, id: i64) -> Result<Option<ClipGroup>, DbError> {
        let group = self
            .conn
            .query_row(
                "SELECT id, name, sort_order, COALESCE(created_at, '')
                 FROM clip_groups
                 WHERE id = ?1",
                [id],
                |row| {
                    Ok(ClipGroup {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        sort_order: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(group)
    }

    /// 删除记录（AFTER DELETE 触发器会同步删除 FTS 索引行）。
    pub fn delete_entry(&self, id: i64) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM clipboard_history WHERE id = ?", [id])?;
        self.cache_remove(id);
        Ok(())
    }

    /// 提升记录时间戳到当前时间（重复内容再次复制时使用）。
    pub fn bump_timestamp(&self, id: i64) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE clipboard_history SET timestamp = CURRENT_TIMESTAMP WHERE id = ?",
            [id],
        )?;
        Ok(())
    }

    /// 一次性清理：把遗留的 `preview_base64` 置空以回收空间。
    ///
    /// FTS 触发器只覆盖 INSERT/DELETE，且该列不在索引中，因此无需重建索引。
    pub fn clear_preview_base64(&self) -> Result<(), DbError> {
        self.conn
            .execute("UPDATE clipboard_history SET preview_base64 = NULL", [])?;
        Ok(())
    }

    /// 返回所有 IMAGE 记录的 `(content, thumbnail_path)`，供孤儿文件清理比对。
    pub fn image_paths(&self) -> Result<Vec<ImagePathPair>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT content, thumbnail_path FROM clipboard_history WHERE data_type = 'IMAGE'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut paths = Vec::new();
        for row in rows {
            paths.push(row?);
        }
        Ok(paths)
    }

    /// 将 WAL 帧折回主库（PASSIVE，不阻塞写入）。
    pub fn checkpoint(&self) -> Result<(), DbError> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
        Ok(())
    }

    /// 历史记录总数。
    pub fn history_count(&self) -> Result<i64, DbError> {
        let count = self
            .conn
            .query_row("SELECT COUNT(*) FROM clipboard_history", [], |row| {
                row.get(0)
            })?;
        Ok(count)
    }

    /// 判断表/虚拟表是否存在。
    fn table_exists(&self, name: &str) -> Result<bool, DbError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','view') AND name = ?",
            [name],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// 判断指定表是否存在某列。
    fn column_exists(&self, table: &str, column: &str) -> Result<bool, DbError> {
        // table 名来自内部常量，非用户输入，拼接安全。
        let mut stmt = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// 将查询行映射为 `HistoryEntry`。
fn map_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
    let has_html = row.get::<_, i64>(8)? != 0;
    let has_rtf = row.get::<_, i64>(9)? != 0;
    Ok(HistoryEntry {
        id: row.get(0)?,
        timestamp: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        data_type: row.get(2)?,
        content: row.get(3)?,
        preview: row.get(4)?,
        thumbnail_path: row.get(5)?,
        is_favorite: row.get::<_, i64>(6)? != 0,
        group_id: row.get(10)?,
        note: row.get(7)?,
        has_rich_text: has_html || has_rtf,
        has_html,
        has_rtf,
    })
}

/// 将查询行映射为轻量级 `HistoryEntrySummary`。
fn map_entry_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntrySummary> {
    let line_count = row
        .get::<_, Option<i64>>(7)?
        .and_then(|v| usize::try_from(v).ok());
    let char_count = row
        .get::<_, Option<i64>>(8)?
        .and_then(|v| usize::try_from(v).ok());
    let has_html = row.get::<_, i64>(11)? != 0;
    let has_rtf = row.get::<_, i64>(12)? != 0;
    Ok(HistoryEntrySummary {
        id: row.get(0)?,
        timestamp: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        data_type: row.get(2)?,
        preview: row.get(3)?,
        thumbnail_path: row.get(4)?,
        is_favorite: row.get::<_, i64>(5)? != 0,
        group_id: row.get(13)?,
        note: row.get(6)?,
        line_count,
        char_count,
        image_path: row.get(9)?,
        first_file_path: row.get(10)?,
        has_rich_text: has_html || has_rtf,
        has_html,
        has_rtf,
    })
}
