//! 数据层单元测试。
//!
//! 所有测试都使用 `tempfile` 临时目录，绝不触碰真实用户数据库。

use std::path::{Path, PathBuf};

use rusqlite::params;
use tempfile::TempDir;

use super::*;

/// 在临时目录中打开一个全新的数据库。
fn temp_db() -> (TempDir, Db) {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db = Db::open(dir.path().join("clipboard.db")).expect("打开数据库失败");
    (dir, db)
}

/// 直接插入一条带显式 timestamp 的记录，返回其 id。
#[allow(clippy::too_many_arguments)]
fn insert_raw(
    db: &Db,
    timestamp: &str,
    data_type: &str,
    content: &str,
    preview: Option<&str>,
    thumbnail_path: Option<&str>,
    content_hash: &str,
    is_favorite: i64,
) -> i64 {
    db.conn
        .execute(
            r#"INSERT INTO clipboard_history
                 (timestamp, data_type, content, preview, thumbnail_path, content_hash, is_favorite)
               VALUES (?, ?, ?, ?, ?, ?, ?)"#,
            params![
                timestamp,
                data_type,
                content,
                preview,
                thumbnail_path,
                content_hash,
                is_favorite
            ],
        )
        .expect("插入种子数据失败");
    db.conn.last_insert_rowid()
}

/// 查询 `sqlite_master` 中指定类型与名称的对象是否存在。
fn master_has(db: &Db, kind: &str, name: &str) -> bool {
    let count: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = ? AND name = ?",
            params![kind, name],
            |row| row.get(0),
        )
        .unwrap();
    count > 0
}

#[test]
fn empty_db_creates_schema() {
    let (_dir, db) = temp_db();

    assert!(master_has(&db, "table", "clipboard_history"));
    assert!(master_has(&db, "table", "clipboard_history_fts"));
    assert!(master_has(&db, "trigger", "clipboard_history_ai"));
    assert!(master_has(&db, "trigger", "clipboard_history_ad"));
    for index in [
        "idx_content_hash",
        "idx_timestamp_desc",
        "idx_favorite_ts",
        "idx_type_ts",
    ] {
        assert!(master_has(&db, "index", index), "缺少索引 {index}");
    }
    for column in ["preview_base64", "content_pinyin", "content_initials"] {
        assert!(
            db.column_exists("clipboard_history", column).unwrap(),
            "缺少列 {column}"
        );
    }
    assert_eq!(db.history_count().unwrap(), 0);
    assert!(!db.fts_health_check().unwrap());
}

#[test]
fn pagination_sorting_and_filters() {
    let (_dir, db) = temp_db();

    let alpha = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "alpha one",
        None,
        None,
        "h-alpha",
        0,
    );
    let beta = insert_raw(
        &db,
        "2020-01-02 00:00:00",
        "TEXT",
        "beta two",
        None,
        None,
        "h-beta",
        1,
    );
    let img1 = insert_raw(
        &db,
        "2020-01-03 00:00:00",
        "IMAGE",
        "images/one.png",
        Some("thumb-one"),
        Some("thumb-one"),
        "h-img1",
        0,
    );
    insert_raw(
        &db,
        "2020-01-04 00:00:00",
        "FILES",
        "files/doc.zip",
        None,
        None,
        "h-files",
        0,
    );
    let img2 = insert_raw(
        &db,
        "2020-01-05 00:00:00",
        "IMAGE",
        "images/two.png",
        Some("thumb-two"),
        Some("thumb-two"),
        "h-img2",
        1,
    );

    assert_eq!(db.history_count().unwrap(), 5);

    // 默认全部按 timestamp 倒序。
    let all = db.get_history(HistoryFilter::All, None, 10, 0).unwrap();
    let ids: Vec<i64> = all.iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![img2, img2 - 1, img1, beta, alpha]);

    // 分页：limit=2 offset=1 取倒序的第 2、3 条。
    let page = db.get_history(HistoryFilter::All, None, 2, 1).unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, img2 - 1);
    assert_eq!(page[1].id, img1);

    // 类型筛选。
    let text_rows = db.get_history(HistoryFilter::Text, None, 10, 0).unwrap();
    assert_eq!(text_rows.len(), 2);
    assert!(text_rows.iter().all(|e| e.data_type == "TEXT"));
    assert_eq!(text_rows[0].id, beta);

    let image_rows = db.get_history(HistoryFilter::Image, None, 10, 0).unwrap();
    assert_eq!(image_rows.len(), 2);
    assert!(image_rows.iter().all(|e| e.data_type == "IMAGE"));
    assert_eq!(image_rows[0].id, img2);

    // 收藏筛选。
    let fav_rows = db
        .get_history(HistoryFilter::Favorites, None, 10, 0)
        .unwrap();
    assert_eq!(fav_rows.len(), 2);
    assert!(fav_rows.iter().all(|e| e.is_favorite));
    assert_eq!(fav_rows[0].id, img2);
    assert_eq!(fav_rows[1].id, beta);

    // 各筛选条件下的搜索。
    let all_search = db
        .get_history(HistoryFilter::All, Some("alpha"), 10, 0)
        .unwrap();
    assert_eq!(all_search.len(), 1);
    assert_eq!(all_search[0].id, alpha);

    let text_search = db
        .get_history(HistoryFilter::Text, Some("beta"), 10, 0)
        .unwrap();
    assert_eq!(text_search.len(), 1);
    assert_eq!(text_search[0].id, beta);

    // 命中 preview 列。
    let preview_search = db
        .get_history(HistoryFilter::Image, Some("thumb-one"), 10, 0)
        .unwrap();
    assert_eq!(preview_search.len(), 1);
    assert_eq!(preview_search[0].id, img1);

    let fav_search = db
        .get_history(HistoryFilter::Favorites, Some("beta"), 10, 0)
        .unwrap();
    assert_eq!(fav_search.len(), 1);
    assert_eq!(fav_search[0].id, beta);
}

#[test]
fn substring_search_ascii_and_chinese() {
    let (_dir, db) = temp_db();

    insert_raw(
        &db,
        "2021-01-01 00:00:00",
        "TEXT",
        "Welcome to PyClipboard",
        None,
        None,
        "h-welcome",
        0,
    );
    insert_raw(
        &db,
        "2021-01-02 00:00:00",
        "TEXT",
        "你好世界",
        None,
        None,
        "h-cn",
        0,
    );
    insert_raw(
        &db,
        "2021-01-03 00:00:00",
        "TEXT",
        "hello你好",
        None,
        None,
        "h-mix",
        0,
    );

    // 子串且大小写不敏感：come 命中 Welcome。
    let ascii = db
        .get_history(HistoryFilter::All, Some("come"), 10, 0)
        .unwrap();
    assert_eq!(ascii.len(), 1);
    assert!(ascii[0].content.contains("Welcome"));

    // 两个中文字作为子串：你好 命中两条中文记录。
    let cn = db
        .get_history(HistoryFilter::All, Some("你好"), 10, 0)
        .unwrap();
    assert_eq!(cn.len(), 2);
    assert!(cn.iter().any(|e| e.content == "你好世界"));
    assert!(cn.iter().any(|e| e.content == "hello你好"));

    // 前后空白会被 trim。
    let trimmed = db
        .get_history(HistoryFilter::All, Some("  你好  "), 10, 0)
        .unwrap();
    assert_eq!(trimmed.len(), 2);

    // 纯空白查询等价于无查询。
    let blank = db
        .get_history(HistoryFilter::All, Some("   "), 10, 0)
        .unwrap();
    assert_eq!(blank.len(), 3);
}

#[test]
fn add_entry_dedup_and_bump_timestamp() {
    let (_dir, db) = temp_db();

    let id = db
        .add_entry("TEXT", "dup content", "h-dup", None, None)
        .unwrap();
    assert_eq!(db.history_count().unwrap(), 1);

    // 人为把时间戳改到过去，确保后续提升可观测（CURRENT_TIMESTAMP 只有秒级精度）。
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = '2000-01-01 00:00:00' WHERE id = ?",
            [id],
        )
        .unwrap();

    let id2 = db
        .add_entry("TEXT", "dup content", "h-dup", None, None)
        .unwrap();
    assert_eq!(id2, id, "同一 hash 应返回原 id");
    assert_eq!(db.history_count().unwrap(), 1, "同一 hash 不应新增行");

    let entry = db.get_by_id(id).unwrap().expect("记录应存在");
    assert_ne!(
        entry.timestamp, "2000-01-01 00:00:00",
        "重复插入应提升时间戳"
    );

    // 本步不推导拼音，两列写 NULL。
    let pinyin: Option<String> = db
        .conn
        .query_row(
            "SELECT content_pinyin FROM clipboard_history WHERE id = ?",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pinyin.is_none());

    // get_by_hash 行为。
    assert_eq!(db.get_by_hash("h-dup").unwrap(), Some(id));
    assert_eq!(db.get_by_hash("missing").unwrap(), None);
}

#[test]
fn toggle_favorite_and_delete_removes_from_index() {
    let (_dir, db) = temp_db();

    let id = insert_raw(
        &db,
        "2022-01-01 00:00:00",
        "TEXT",
        "deletable content",
        None,
        None,
        "h-del",
        0,
    );

    let before = db
        .get_history(HistoryFilter::All, Some("delet"), 10, 0)
        .unwrap();
    assert_eq!(before.len(), 1);

    db.toggle_favorite(id).unwrap();
    assert!(db.get_by_id(id).unwrap().unwrap().is_favorite);
    db.toggle_favorite(id).unwrap();
    assert!(!db.get_by_id(id).unwrap().unwrap().is_favorite);

    db.delete_entry(id).unwrap();
    assert_eq!(db.history_count().unwrap(), 0);

    // AFTER DELETE 触发器已把 FTS 行一并删除。
    let after = db
        .get_history(HistoryFilter::All, Some("delet"), 10, 0)
        .unwrap();
    assert!(after.is_empty());
    assert!(!db.fts_health_check().unwrap());
}

#[test]
fn fts_self_heals_when_index_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clipboard.db");

    {
        let db = Db::open(&path).unwrap();
        for i in 0..5 {
            db.add_entry(
                "TEXT",
                &format!("item number {i}"),
                &format!("h-item-{i}"),
                None,
                None,
            )
            .unwrap();
        }
        assert_eq!(db.history_count().unwrap(), 5);
    }

    // 人为清空 FTS 索引影子表，制造「已索引文档数 < 基表 50%」的残缺场景。
    {
        let conn = Connection::open(&path).unwrap();
        // `_idx` 保存倒排项、`_docsize` 保存每个已索引文档一行，一并清空以模拟索引缺失。
        conn.execute("DELETE FROM clipboard_history_fts_idx", [])
            .expect("清空 FTS 倒排影子表失败");
        conn.execute("DELETE FROM clipboard_history_fts_docsize", [])
            .expect("清空 FTS 文档尺寸影子表失败");
    }

    // 重新打开：init 中的健康自检应触发重建，搜索恢复。
    let db = Db::open(&path).unwrap();
    assert!(!db.fts_health_check().unwrap(), "自愈后索引应恢复健康");
    let results = db
        .get_history(HistoryFilter::All, Some("item"), 10, 0)
        .unwrap();
    assert_eq!(results.len(), 5);
}

#[test]
fn legacy_db_compatibility_smoke() {
    // CARGO_MANIFEST_DIR = <repo>/rust/core，向上两级即仓库根目录。
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("无法定位仓库根目录");
    let source: PathBuf = repo_root.join("clipboard.db");
    if !source.exists() {
        eprintln!("跳过兼容冒烟：仓库根目录不存在 clipboard.db");
        return;
    }

    let before_bytes = std::fs::read(&source).expect("读取源数据库失败");
    let before_meta = std::fs::metadata(&source).expect("读取源数据库元数据失败");

    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("clipboard.db");
    std::fs::copy(&source, &copy).expect("复制数据库失败");

    // 用 Rust 打开副本（可读即可，允许对副本自身做 schema 兼容写入）。
    let db = Db::open(&copy).expect("Rust 打开老数据库失败");
    let count = db.history_count().expect("读取历史条数失败");
    assert!(count > 0, "老数据库应包含历史记录");

    // 断言仓库根目录的原始文件未被修改。
    let after_bytes = std::fs::read(&source).expect("再次读取源数据库失败");
    let after_meta = std::fs::metadata(&source).expect("再次读取源数据库元数据失败");
    assert_eq!(before_bytes, after_bytes, "源数据库内容不应被修改");
    assert_eq!(before_meta.len(), after_meta.len(), "源数据库大小不应变化");
    assert_eq!(
        before_meta.modified().unwrap(),
        after_meta.modified().unwrap(),
        "源数据库 mtime 不应变化"
    );
}
