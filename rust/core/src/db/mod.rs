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
pub use models::{HistoryEntry, HistoryFilter};

use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

/// 基表建表语句与四个索引。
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
  content_hash TEXT
);
CREATE INDEX IF NOT EXISTS idx_content_hash ON clipboard_history(content_hash);
CREATE INDEX IF NOT EXISTS idx_timestamp_desc ON clipboard_history(timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_favorite_ts ON clipboard_history(is_favorite, timestamp DESC);
CREATE INDEX IF NOT EXISTS idx_type_ts ON clipboard_history(data_type, timestamp DESC);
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
  content, preview, content_pinyin, content_initials,
  content='clipboard_history', content_rowid=id, tokenize='trigram'
);
"#;

/// FTS 同步触发器：仅 INSERT 与 DELETE，无需 UPDATE（索引列不可变）。
const CREATE_FTS_TRIGGERS: &str = r#"
CREATE TRIGGER IF NOT EXISTS clipboard_history_ai AFTER INSERT ON clipboard_history BEGIN
  INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials)
  VALUES (new.id, new.content, new.preview, new.content_pinyin, new.content_initials);
END;
CREATE TRIGGER IF NOT EXISTS clipboard_history_ad AFTER DELETE ON clipboard_history BEGIN
  INSERT INTO clipboard_history_fts(clipboard_history_fts, rowid, content, preview, content_pinyin, content_initials)
  VALUES ('delete', old.id, old.content, old.preview, old.content_pinyin, old.content_initials);
END;
"#;

/// 四列 LIKE UNION 的子查询：每个列独立走 trigram 索引，再合并 rowid。
const SEARCH_SUBQUERY: &str = r#"(
  SELECT rowid FROM clipboard_history_fts WHERE content LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE preview LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE content_pinyin LIKE ?
  UNION
  SELECT rowid FROM clipboard_history_fts WHERE content_initials LIKE ?
)"#;

/// 历史列表查询的公共 SELECT 列。
const SELECT_COLUMNS: &str = "SELECT id, timestamp, data_type, content, preview, thumbnail_path, is_favorite FROM clipboard_history";

/// IMAGE 记录的路径对：`(content, thumbnail_path)`。
pub type ImagePathPair = (Option<String>, Option<String>);

/// SQLite 数据层封装。
///
/// 内部持有单个 `rusqlite::Connection`，与 Electron 版 better-sqlite3 的单连接语义一致。
pub struct Db {
    conn: Connection,
    /// 数据库文件路径；图片目录与一次性清理标记均从它派生。
    path: PathBuf,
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

        let db = Self { conn, path };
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
        Ok(())
    }

    /// 只做加法式兼容：补齐缺失的列，绝不 DROP。
    fn apply_column_compat(&self) -> Result<(), DbError> {
        // preview_base64 为历史兼容列；pinyin 两列为搜索派生列。
        for column in ["preview_base64", "content_pinyin", "content_initials"] {
            if !self.column_exists("clipboard_history", column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE clipboard_history ADD COLUMN {column} TEXT"
                ))?;
            }
        }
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

    /// 仅在 FTS 表缺失时创建；老库已有数据时一次性灌入索引。
    fn ensure_fts(&self) -> Result<(), DbError> {
        if self.table_exists("clipboard_history_fts")? {
            self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;
            return Ok(());
        }

        self.conn.execute_batch(CREATE_FTS_TABLE)?;
        self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;

        let base_count = self.history_count()?;
        if base_count > 0 {
            self.conn.execute(
                r#"INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials)
                   SELECT id, content, preview, content_pinyin, content_initials FROM clipboard_history"#,
                [],
            )?;
        }
        Ok(())
    }

    /// 重建 FTS：drop 触发器与虚拟表后重建，并 INSERT-SELECT 全量回灌。
    fn rebuild_fts(&self) -> Result<(), DbError> {
        self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS clipboard_history_ai;
             DROP TRIGGER IF EXISTS clipboard_history_ad;
             DROP TABLE IF EXISTS clipboard_history_fts;",
        )?;
        self.conn.execute_batch(CREATE_FTS_TABLE)?;
        self.conn.execute_batch(CREATE_FTS_TRIGGERS)?;
        self.conn.execute(
            r#"INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials)
               SELECT id, content, preview, content_pinyin, content_initials FROM clipboard_history"#,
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
    /// content / preview / content_pinyin / content_initials 四列 LIKE 后 UNION，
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
                }
                sql.push_str("id IN ");
                sql.push_str(SEARCH_SUBQUERY);
                sql.push_str(" ORDER BY timestamp DESC LIMIT ? OFFSET ?");
                for _ in 0..4 {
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

    /// 按 id 查询单条记录。
    pub fn get_by_id(&self, id: i64) -> Result<Option<HistoryEntry>, DbError> {
        let sql = format!("{SELECT_COLUMNS} WHERE id = ?");
        let entry = self.conn.query_row(&sql, [id], map_entry).optional()?;
        Ok(entry)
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

    /// 新增记录；按 hash 去重，重复时仅提升 timestamp 并返回原 id。
    ///
    /// 本步不做拼音推导，`content_pinyin` / `content_initials` 先写 NULL。
    pub fn add_entry(
        &self,
        data_type: &str,
        content: &str,
        content_hash: &str,
        preview: Option<&str>,
        thumbnail_path: Option<&str>,
    ) -> Result<i64, DbError> {
        if let Some(id) = self.get_by_hash(content_hash)? {
            self.conn.execute(
                "UPDATE clipboard_history SET timestamp = CURRENT_TIMESTAMP WHERE id = ?",
                [id],
            )?;
            return Ok(id);
        }

        self.conn.execute(
            r#"INSERT INTO clipboard_history
                 (data_type, content, preview, thumbnail_path, content_hash, content_pinyin, content_initials)
               VALUES (?, ?, ?, ?, ?, NULL, NULL)"#,
            params![data_type, content, preview, thumbnail_path, content_hash],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// 切换收藏状态。
    pub fn toggle_favorite(&self, id: i64) -> Result<(), DbError> {
        self.conn.execute(
            "UPDATE clipboard_history SET is_favorite = NOT is_favorite WHERE id = ?",
            [id],
        )?;
        Ok(())
    }

    /// 删除记录（AFTER DELETE 触发器会同步删除 FTS 索引行）。
    pub fn delete_entry(&self, id: i64) -> Result<(), DbError> {
        self.conn
            .execute("DELETE FROM clipboard_history WHERE id = ?", [id])?;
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
    Ok(HistoryEntry {
        id: row.get(0)?,
        timestamp: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        data_type: row.get(2)?,
        content: row.get(3)?,
        preview: row.get(4)?,
        thumbnail_path: row.get(5)?,
        is_favorite: row.get::<_, i64>(6)? != 0,
    })
}
