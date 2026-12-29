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
    assert!(master_has(&db, "trigger", "clipboard_history_au"));
    for index in [
        "idx_content_hash",
        "idx_timestamp_desc",
        "idx_favorite_ts",
        "idx_type_ts",
    ] {
        assert!(master_has(&db, "index", index), "缺少索引 {index}");
    }
    for column in [
        "preview_base64",
        "content_pinyin",
        "content_initials",
        "note",
    ] {
        assert!(
            db.column_exists("clipboard_history", column).unwrap(),
            "缺少列 {column}"
        );
    }
    assert!(
        db.column_exists("clipboard_history_fts", "note").unwrap(),
        "FTS 缺少列 note"
    );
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

    // 无 CJK 的文本不派生拼音，两列保持 NULL。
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
fn add_entry_derives_pinyin_for_text_only() {
    let (_dir, db) = temp_db();

    let id = db
        .add_entry("TEXT", "你好世界", "h-cn", Some("你好世界"), None)
        .unwrap();
    let (pinyin, initials): (Option<String>, Option<String>) = db
        .conn
        .query_row(
            "SELECT content_pinyin, content_initials FROM clipboard_history WHERE id = ?",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pinyin.as_deref(), Some("nihaoshijie"));
    assert_eq!(initials.as_deref(), Some("nhsj"));

    // 绿色 → lvse / ls（ü 归一化为 v）。
    let green = db.add_entry("TEXT", "绿色", "h-green", None, None).unwrap();
    let (pinyin, initials): (Option<String>, Option<String>) = db
        .conn
        .query_row(
            "SELECT content_pinyin, content_initials FROM clipboard_history WHERE id = ?",
            [green],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pinyin.as_deref(), Some("lvse"));
    assert_eq!(initials.as_deref(), Some("ls"));

    // 中英混合：非中文连续片段作为一个 token。
    let mixed = db
        .add_entry("TEXT", "hello你好", "h-mixed", None, None)
        .unwrap();
    let (pinyin, initials): (Option<String>, Option<String>) = db
        .conn
        .query_row(
            "SELECT content_pinyin, content_initials FROM clipboard_history WHERE id = ?",
            [mixed],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pinyin.as_deref(), Some("hellonihao"));
    assert_eq!(initials.as_deref(), Some("hnh"));

    // 无 CJK 与图片行保持 NULL。
    for (data_type, content, hash) in [
        ("TEXT", "plain ascii", "h-ascii"),
        ("IMAGE", "images/pic.png", "h-img"),
    ] {
        let id = db.add_entry(data_type, content, hash, None, None).unwrap();
        let pinyin: Option<String> = db
            .conn
            .query_row(
                "SELECT content_pinyin FROM clipboard_history WHERE id = ?",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(pinyin.is_none(), "{data_type} 行不应派生拼音");
    }

    // 重复内容只提升时间戳，不改写拼音。
    db.conn
        .execute(
            "UPDATE clipboard_history SET content_pinyin = 'sentinel', content_initials = 's' WHERE id = ?",
            [id],
        )
        .unwrap();
    let again = db
        .add_entry("TEXT", "你好世界", "h-cn", Some("你好世界"), None)
        .unwrap();
    assert_eq!(again, id);
    let pinyin: Option<String> = db
        .conn
        .query_row(
            "SELECT content_pinyin FROM clipboard_history WHERE id = ?",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pinyin.as_deref(), Some("sentinel"), "重复条目不回写拼音");
}

#[test]
fn pinyin_columns_are_searchable() {
    let (_dir, db) = temp_db();
    db.add_entry("TEXT", "你好世界", "h-cn", None, None)
        .unwrap();
    db.add_entry("TEXT", "绿色生活", "h-green", None, None)
        .unwrap();

    // 全拼子串。
    let by_full = db
        .get_history(HistoryFilter::All, Some("nihaoshi"), 10, 0)
        .unwrap();
    assert_eq!(by_full.len(), 1);
    assert_eq!(by_full[0].content, "你好世界");

    // 首字母。
    let by_initials = db
        .get_history(HistoryFilter::All, Some("nhsj"), 10, 0)
        .unwrap();
    assert_eq!(by_initials.len(), 1);

    // v 归一化后的全拼。
    let by_v = db
        .get_history(HistoryFilter::All, Some("lvse"), 10, 0)
        .unwrap();
    assert_eq!(by_v.len(), 1);
    assert_eq!(by_v[0].content, "绿色生活");
}

#[test]
fn fuzzy_search_matches_typos_and_respects_filter() {
    let (_dir, db) = temp_db();
    let welcome = db
        .add_entry("TEXT", "welcome to the app", "h-welcome", None, None)
        .unwrap();
    let nihao = db.add_entry("TEXT", "你好", "h-nihao", None, None).unwrap();
    let fav = db
        .add_entry("TEXT", "welcome favorite", "h-fav", None, None)
        .unwrap();
    db.toggle_favorite(fav).unwrap();
    let image = db
        .add_entry("IMAGE", "images/x.png", "h-img", Some("[Image]"), None)
        .unwrap();

    // 两个 typo 场景必须命中。
    let welcome_hits = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    let ids: Vec<i64> = welcome_hits.iter().map(|entry| entry.id).collect();
    assert!(ids.contains(&welcome), "welocme 应命中 welcome");
    assert!(ids.contains(&fav));
    assert!(!ids.contains(&image), "图片行不参与模糊搜索");

    let nihao_hits = db.fuzzy_search("nihoa", HistoryFilter::All, 50).unwrap();
    assert!(nihao_hits.iter().any(|entry| entry.id == nihao));

    // 收藏筛选只并入收藏项。
    let fav_hits = db
        .fuzzy_search("welocme", HistoryFilter::Favorites, 50)
        .unwrap();
    assert!(fav_hits.iter().all(|entry| entry.is_favorite));
    assert!(fav_hits.iter().any(|entry| entry.id == fav));
    assert!(!fav_hits.iter().any(|entry| entry.id == welcome));

    // IMAGE 筛选不触发。
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::Image, 50)
            .unwrap()
            .is_empty()
    );

    // 查询过短或无匹配时返回空。
    assert!(
        db.fuzzy_search("wel", HistoryFilter::All, 50)
            .unwrap()
            .is_empty()
    );
    assert!(
        db.fuzzy_search("zzzzzz", HistoryFilter::All, 50)
            .unwrap()
            .is_empty()
    );

    // limit 生效。
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::All, 1)
            .unwrap()
            .len()
            <= 1
    );
}

#[test]
fn fuzzy_cache_invalidated_on_insert_and_delete() {
    let (_dir, db) = temp_db();
    db.add_entry("TEXT", "welcome first", "h-first", None, None)
        .unwrap();
    // 先触发一次缓存填充。
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::All, 50)
            .unwrap()
            .len()
            == 1
    );

    let second = db
        .add_entry("TEXT", "welcome second", "h-second", None, None)
        .unwrap();
    let hits = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert!(
        hits.iter().any(|entry| entry.id == second),
        "新插入应立即可见"
    );

    db.delete_entry(second).unwrap();
    let hits = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert!(
        !hits.iter().any(|entry| entry.id == second),
        "删除应立即可见"
    );
}

#[test]
fn fuzzy_cache_tracks_favorite_toggle() {
    let (_dir, db) = temp_db();
    let id = db
        .add_entry("TEXT", "welcome to the app", "h-fav-cache", None, None)
        .unwrap();
    // 先触发缓存填充。
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::Favorites, 50)
            .unwrap()
            .is_empty()
    );

    db.toggle_favorite(id).unwrap();
    let hits = db
        .fuzzy_search("welocme", HistoryFilter::Favorites, 50)
        .unwrap();
    assert_eq!(hits.len(), 1, "收藏后缓存应立即反映");
    assert_eq!(hits[0].id, id);

    db.toggle_favorite(id).unwrap();
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::Favorites, 50)
            .unwrap()
            .is_empty(),
        "取消收藏后也应立即反映"
    );
}

#[test]
fn backfill_pinyin_updates_columns_and_fts_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clipboard.db");
    let db = Db::open(&path).unwrap();

    // 直接插入绕过派生逻辑，模拟老库的 NULL 拼音行。
    let cn = insert_raw(
        &db,
        "2023-01-01 00:00:00",
        "TEXT",
        "你好世界",
        None,
        None,
        "h-cn",
        0,
    );
    let green = insert_raw(
        &db,
        "2023-01-02 00:00:00",
        "TEXT",
        "绿色",
        None,
        None,
        "h-green",
        0,
    );
    let ascii = insert_raw(
        &db,
        "2023-01-03 00:00:00",
        "TEXT",
        "plain ascii",
        None,
        None,
        "h-ascii",
        0,
    );
    let image = insert_raw(
        &db,
        "2023-01-04 00:00:00",
        "IMAGE",
        "images/x.png",
        Some("[Image]"),
        None,
        "h-img",
        0,
    );

    let report = db.backfill_pinyin().unwrap();
    assert_eq!(report.updated, 2);
    assert_eq!(report.skipped, 1, "无 CJK 的 TEXT 行计入跳过");

    let (pinyin, initials): (Option<String>, Option<String>) = db
        .conn
        .query_row(
            "SELECT content_pinyin, content_initials FROM clipboard_history WHERE id = ?",
            [cn],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(pinyin.as_deref(), Some("nihaoshijie"));
    assert_eq!(initials.as_deref(), Some("nhsj"));

    let pinyin: Option<String> = db
        .conn
        .query_row(
            "SELECT content_pinyin FROM clipboard_history WHERE id = ?",
            [ascii],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pinyin.is_none(), "无 CJK 行不变");

    let pinyin: Option<String> = db
        .conn
        .query_row(
            "SELECT content_pinyin FROM clipboard_history WHERE id = ?",
            [image],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pinyin.is_none(), "图片行不变");

    // 回填后 FTS 拼音索引应立即可查（drop+recreate 已重建）。
    let by_pinyin = db
        .get_history(HistoryFilter::All, Some("lvse"), 10, 0)
        .unwrap();
    assert_eq!(by_pinyin.len(), 1);
    assert_eq!(by_pinyin[0].id, green);

    // 二次执行幂等：没有新的可更新行。
    let report = db.backfill_pinyin().unwrap();
    assert_eq!(report.updated, 0);
    assert_eq!(report.skipped, 1);
}

#[test]
fn fuzzy_search_10k_candidates_perf() {
    let (_dir, db) = temp_db();
    {
        let tx = db.conn.unchecked_transaction().unwrap();
        for i in 0..10_000 {
            tx.execute(
                "INSERT INTO clipboard_history (timestamp, data_type, content, content_hash)
                 VALUES ('2023-01-01 00:00:00', 'TEXT', ?, ?)",
                params![
                    format!("第{i}条聊天记录：你好世界 welcome message"),
                    format!("h-{i}")
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let start = std::time::Instant::now();
    let hits = db.fuzzy_search("welcom", HistoryFilter::All, 50).unwrap();
    let elapsed = start.elapsed();
    eprintln!(
        "1 万条 TEXT 候选模糊查询耗时: {elapsed:?}（命中 {} 条）",
        hits.len()
    );
    assert!(!hits.is_empty());
}

#[test]
fn fuzzy_snapshot_allows_concurrent_add_entry_without_blocking() {
    use std::sync::{Arc, Barrier, Mutex};
    use std::thread;

    let (_dir, db) = temp_db();
    for i in 0..200 {
        db.add_entry(
            "TEXT",
            &format!("entry {i}: welcome clipboard item"),
            &format!("h-{i}"),
            None,
            None,
        )
        .unwrap();
    }
    let shared = Arc::new(Mutex::new(db));
    let snapshot = {
        let guard = shared.lock().unwrap();
        guard.fuzzy_candidates_snapshot().unwrap()
    };
    assert_eq!(snapshot.len(), 200);

    // 锁已释放：扫描线程在锁外持有快照的同时，写入线程应能立即拿锁写入新条目。
    let barrier = Arc::new(Barrier::new(2));
    let scan_barrier = Arc::clone(&barrier);
    let scan_snapshot = Arc::clone(&snapshot);
    let scanner = thread::spawn(move || {
        scan_barrier.wait();
        score_fuzzy_candidates(&scan_snapshot, "welocme", HistoryFilter::All, 50)
    });

    barrier.wait();
    let new_id = {
        let guard = shared.lock().unwrap();
        guard
            .add_entry(
                "TEXT",
                "brand new concurrent welcome entry",
                "h-concurrent",
                None,
                None,
            )
            .unwrap()
    };

    let matched_ids = scanner.join().unwrap();
    assert_eq!(matched_ids.len(), 50);
    // 写时复制不应改变已有快照内容，新条目仅出现在后续快照中。
    assert_eq!(snapshot.len(), 200);
    let fresh_snapshot = shared.lock().unwrap().fuzzy_candidates_snapshot().unwrap();
    assert_eq!(fresh_snapshot.len(), 201);
    assert_eq!(fresh_snapshot[0].id, new_id);
}

#[test]
fn fetch_entries_by_ids_omits_rows_deleted_after_snapshot_scoring() {
    let (_dir, db) = temp_db();
    let keep = db
        .add_entry("TEXT", "welcome keeper", "h-keep", None, None)
        .unwrap();
    let gone = db
        .add_entry("TEXT", "welcome deleted", "h-gone", None, None)
        .unwrap();

    let snapshot = db.fuzzy_candidates_snapshot().unwrap();
    let ids = score_fuzzy_candidates(&snapshot, "welocme", HistoryFilter::All, 50);
    assert_eq!(ids.len(), 2);

    // 模拟在快照评分与按 ID 回表之间删除了其中一行。
    db.delete_entry(gone).unwrap();

    let entries = db.fetch_entries_by_ids(&ids).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, keep);
}

#[test]
fn fuzzy_search_10k_realistic_mixed_candidates() {
    let (_dir, db) = temp_db();
    {
        let tx = db.conn.unchecked_transaction().unwrap();
        for i in 0..10_000 {
            let content = if i == 4_242 {
                format!(
                    "项目配置同步日志 #{i}：在客户端启动阶段检查 authentication_config 与本地缓存一致性，确保剪贴板历史记录在后台线程安全写入且不阻塞界面响应。{}",
                    "附加诊断信息 snippet payload ".repeat(4)
                )
            } else {
                // 100~500 字符的中英混合剪贴板条目。
                let repeat = 2 + (i % 6);
                format!(
                    "第{i}条剪贴板记录：这是用于模拟真实日常复制内容的较长文本片段，包含日志、路径 /var/log/app_{i}.log 以及业务描述。{}",
                    "同步状态正常 checked_ok 剪贴板历史条目内容 ".repeat(repeat)
                )
            };
            let pinyin = if i % 5 == 0 {
                Some(format!("di{i}tiaojianqiebanjilu tongbuzhuangtaizhengchang"))
            } else {
                None
            };
            tx.execute(
                "INSERT INTO clipboard_history (timestamp, data_type, content, content_pinyin, content_hash)
                 VALUES ('2023-01-01 00:00:00', 'TEXT', ?, ?, ?)",
                params![content, pinyin, format!("hr-{i}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    // 预热缓存，单独度量纯查询耗时。
    let _ = db.fuzzy_candidates_snapshot().unwrap();
    let start = std::time::Instant::now();
    let hits = db
        .fuzzy_search("authentcaton_c", HistoryFilter::All, 50)
        .unwrap();
    let elapsed = start.elapsed();
    eprintln!(
        "1 万条 100-500 字符中英混合候选模糊查询耗时: {elapsed:?}（命中 {} 条）",
        hits.len()
    );
    assert_eq!(hits.len(), 1);
    assert!(hits[0].content.contains("authentication_config"));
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

#[test]
fn prune_history_enforces_age_limit_and_protects_favorites() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    // 1. 超过 30 天的非收藏文本与图片。
    let old_text = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "welcome expired text",
        Some("welcome expired text"),
        None,
        "h-old-text",
        0,
    );
    let old_rgba = vec![10u8; 4 * 4 * 4];
    let old_img = crate::image::process_image(&db, &store, 4, 4, &old_rgba).unwrap();
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = '2020-01-01 00:00:00' WHERE id = ?",
            [old_img.id],
        )
        .unwrap();

    // 2. 超过 30 天的收藏文本与图片（必须保留）。
    let old_fav_text = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "welcome favorite old text",
        Some("welcome favorite old text"),
        None,
        "h-old-fav-text",
        1,
    );
    let fav_rgba = vec![20u8; 4 * 4 * 4];
    let old_fav_img = crate::image::process_image(&db, &store, 4, 4, &fav_rgba).unwrap();
    db.toggle_favorite(old_fav_img.id).unwrap();
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = '2020-01-01 00:00:00' WHERE id = ?",
            [old_fav_img.id],
        )
        .unwrap();

    // 3. 近期非收藏文本（必须保留）。
    let recent_text = db
        .add_entry(
            "TEXT",
            "welcome recent text",
            "h-recent",
            Some("welcome recent text"),
            None,
        )
        .unwrap();

    // 预热模糊缓存，确保清理后会同步失效。
    let before_fuzzy = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert!(before_fuzzy.iter().any(|e| e.id == old_text));

    let report = db.prune_history(&store).unwrap();
    assert_eq!(report.removed, 2, "应删除两条过期非收藏记录");
    assert_eq!(report.images_removed, 1, "应清理一条过期非收藏图片");

    assert!(db.get_by_id(old_text).unwrap().is_none());
    assert!(db.get_by_id(old_img.id).unwrap().is_none());
    assert!(
        !Path::new(&old_img.content).exists(),
        "过期非收藏原图应删除"
    );
    assert!(
        !Path::new(old_img.thumbnail_path.as_deref().unwrap()).exists(),
        "过期非收藏缩略图应删除"
    );

    assert!(
        db.get_by_id(old_fav_text).unwrap().is_some(),
        "过期收藏文本应保留"
    );
    assert!(
        db.get_by_id(old_fav_img.id).unwrap().is_some(),
        "过期收藏图片应保留"
    );
    assert!(
        Path::new(&old_fav_img.content).exists(),
        "过期收藏原图应保留"
    );
    assert!(
        Path::new(old_fav_img.thumbnail_path.as_deref().unwrap()).exists(),
        "过期收藏缩略图应保留"
    );
    assert!(
        db.get_by_id(recent_text).unwrap().is_some(),
        "近期非收藏文本应保留"
    );

    // 模糊搜索与候选加载不得包含已清理文本。
    let after_fuzzy = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert!(!after_fuzzy.iter().any(|e| e.id == old_text));
    assert!(after_fuzzy.iter().any(|e| e.id == old_fav_text));
    assert!(after_fuzzy.iter().any(|e| e.id == recent_text));
    let candidates = db.load_fuzzy_candidates().unwrap();
    assert!(!candidates.iter().any(|c| c.id == old_text));
}

#[test]
fn prune_history_enforces_count_limit_and_protects_favorites() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    // 先插入 5 条收藏记录。
    let mut fav_ids = Vec::new();
    for i in 0..5 {
        let id = db
            .add_entry(
                "TEXT",
                &format!("favorite item {i}"),
                &format!("h-fav-{i}"),
                None,
                None,
            )
            .unwrap();
        db.toggle_favorite(id).unwrap();
        fav_ids.push(id);
    }

    // 绕过 add_entry 批量写入 505 条近期非收藏记录，模拟历史积累。
    let mut non_fav_ids = Vec::new();
    {
        let tx = db.conn.unchecked_transaction().unwrap();
        for i in 0..505 {
            tx.execute(
                "INSERT INTO clipboard_history (data_type, content, content_hash, is_favorite)
                 VALUES ('TEXT', ?, ?, 0)",
                params![format!("bulk item {i}"), format!("h-bulk-{i}")],
            )
            .unwrap();
            non_fav_ids.push(tx.last_insert_rowid());
        }
        tx.commit().unwrap();
    }

    let report = db.prune_history(&store).unwrap();
    assert_eq!(
        report.removed, 5,
        "超出 500 条的 5 条最旧非收藏记录应被清理"
    );
    assert_eq!(db.history_count().unwrap(), 505, "500 条非收藏 + 5 条收藏");

    // 最旧的 5 条非收藏被删除，最新的 500 条保留，收藏全保留。
    for id in &non_fav_ids[..5] {
        assert!(db.get_by_id(*id).unwrap().is_none());
    }
    for id in &non_fav_ids[5..] {
        assert!(db.get_by_id(*id).unwrap().is_some());
    }
    for id in &fav_ids {
        assert!(db.get_by_id(*id).unwrap().is_some());
    }
}

#[test]
fn add_entry_enforces_500_item_bound_and_cleans_up_image_files() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    // 最早插入一条非收藏图片记录。
    let rgba = vec![42u8; 4 * 4 * 4];
    let oldest_img = crate::image::process_image(&db, &store, 4, 4, &rgba).unwrap();
    assert!(Path::new(&oldest_img.content).exists());
    assert!(Path::new(oldest_img.thumbnail_path.as_deref().unwrap()).exists());

    // 插入一条收藏文本（不计入 500 条非收藏上限）。
    let fav_id = db
        .add_entry("TEXT", "welcome pinned favorite", "h-pin-fav", None, None)
        .unwrap();
    db.toggle_favorite(fav_id).unwrap();

    // 插入第 2 条非收藏文本用于验证模糊缓存淘汰。
    let evicted_text = db
        .add_entry("TEXT", "welcome evicted text", "h-evicted-text", None, None)
        .unwrap();
    // 预热模糊缓存。
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::All, 50)
            .unwrap()
            .iter()
            .any(|e| e.id == evicted_text)
    );

    // 再通过 add_entry 插入 500 条新非收藏文本，应将最旧的两条非收藏（图片 + evicted_text）挤出。
    for i in 0..DEFAULT_MAX_HISTORY_ENTRIES {
        db.add_entry(
            "TEXT",
            &format!("recent entry {i}"),
            &format!("h-recent-{i}"),
            None,
            None,
        )
        .unwrap();
    }

    // 总行数应为 500 非收藏 + 1 收藏 = 501。
    assert_eq!(
        db.history_count().unwrap(),
        (DEFAULT_MAX_HISTORY_ENTRIES + 1) as i64
    );
    assert!(
        db.get_by_id(oldest_img.id).unwrap().is_none(),
        "最旧非收藏图片行应被清理"
    );
    assert!(
        !Path::new(&oldest_img.content).exists(),
        "最旧非收藏原图 PNG 应被删除"
    );
    assert!(
        !Path::new(oldest_img.thumbnail_path.as_deref().unwrap()).exists(),
        "最旧非收藏缩略图 WebP 应被删除"
    );
    assert!(
        db.get_by_id(evicted_text).unwrap().is_none(),
        "最旧非收藏文本应被清理"
    );
    assert!(db.get_by_id(fav_id).unwrap().is_some(), "收藏条目应保留");

    // 模糊搜索与 load_fuzzy_candidates 不得返回被清理的文本。
    let fuzzy_hits = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert!(!fuzzy_hits.iter().any(|e| e.id == evicted_text));
    assert!(fuzzy_hits.iter().any(|e| e.id == fav_id));
    let candidates = db.load_fuzzy_candidates().unwrap();
    assert!(!candidates.iter().any(|c| c.id == evicted_text));
}

#[test]
fn clear_non_favorites_removes_rows_images_and_invalidates_fuzzy_cache() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    let non_fav_text = db
        .add_entry("TEXT", "welcome clearable text", "h-clear-text", None, None)
        .unwrap();
    let fav_text = db
        .add_entry("TEXT", "welcome keep favorite", "h-keep-fav", None, None)
        .unwrap();
    db.toggle_favorite(fav_text).unwrap();

    let non_fav_img = crate::image::process_image(&db, &store, 4, 4, &[99u8; 4 * 4 * 4]).unwrap();
    let fav_img = crate::image::process_image(&db, &store, 4, 4, &[123u8; 4 * 4 * 4]).unwrap();
    db.toggle_favorite(fav_img.id).unwrap();

    // 预热模糊缓存。
    let before = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert_eq!(before.len(), 2);

    let removed = db.clear_non_favorites(&store).unwrap();
    assert_eq!(removed, 2, "应删除两条非收藏记录（1 文本 + 1 图片）");
    assert_eq!(db.history_count().unwrap(), 2, "应仅剩两条收藏记录");

    assert!(db.get_by_id(non_fav_text).unwrap().is_none());
    assert!(db.get_by_id(non_fav_img.id).unwrap().is_none());
    assert!(
        !Path::new(&non_fav_img.content).exists(),
        "非收藏原图应删除"
    );
    assert!(
        !Path::new(non_fav_img.thumbnail_path.as_deref().unwrap()).exists(),
        "非收藏缩略图应删除"
    );

    assert!(db.get_by_id(fav_text).unwrap().is_some());
    assert!(db.get_by_id(fav_img.id).unwrap().is_some());
    assert!(Path::new(&fav_img.content).exists(), "收藏原图应保留");
    assert!(
        Path::new(fav_img.thumbnail_path.as_deref().unwrap()).exists(),
        "收藏缩略图应保留"
    );

    // FTS 与模糊搜索均不再命中已清空文本。
    let fts_hits = db
        .get_history(HistoryFilter::All, Some("clearable"), 10, 0)
        .unwrap();
    assert!(fts_hits.is_empty());

    let after_fuzzy = db.fuzzy_search("welocme", HistoryFilter::All, 50).unwrap();
    assert_eq!(after_fuzzy.len(), 1);
    assert_eq!(after_fuzzy[0].id, fav_text);

    let candidates = db.load_fuzzy_candidates().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].id, fav_text);
}

#[test]
fn update_text_entry_syncs_columns_fts_and_fuzzy_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clipboard.db");
    let id = {
        let db = Db::open(&path).unwrap();
        let id = db
            .add_entry(
                "TEXT",
                "old original snippet",
                "h-orig",
                Some("old original snippet"),
                None,
            )
            .unwrap();
        // 预热模糊缓存。
        assert_eq!(
            db.fuzzy_search("origianl", HistoryFilter::All, 10)
                .unwrap()
                .len(),
            1
        );

        let entry = db
            .update_entry(id, Some("更新后的剪贴板模板"), Some("  部署脚本备注  "))
            .unwrap();
        assert_eq!(entry.content, "更新后的剪贴板模板");
        assert_eq!(entry.preview.as_deref(), Some("更新后的剪贴板模板"));
        assert_eq!(entry.note.as_deref(), Some("部署脚本备注"));

        // 旧文本不再命中 FTS 或模糊搜索。
        assert!(
            db.get_history(HistoryFilter::All, Some("original"), 10, 0)
                .unwrap()
                .is_empty()
        );
        assert!(
            db.fuzzy_search("origianl", HistoryFilter::All, 10)
                .unwrap()
                .is_empty()
        );

        // 新文本、新拼音、新备注均命中 FTS。
        assert_eq!(
            db.get_history(HistoryFilter::All, Some("剪贴板模板"), 10, 0)
                .unwrap()[0]
                .id,
            id
        );
        assert_eq!(
            db.get_history(HistoryFilter::All, Some("gengxinhoude"), 10, 0)
                .unwrap()[0]
                .id,
            id
        );
        assert_eq!(
            db.get_history(HistoryFilter::All, Some("部署脚本"), 10, 0)
                .unwrap()[0]
                .id,
            id
        );

        // 模糊搜索同时命中新拼音和备注。
        assert_eq!(
            db.fuzzy_search("gengxinho", HistoryFilter::All, 10)
                .unwrap()[0]
                .id,
            id
        );
        assert_eq!(
            db.fuzzy_search("部署脚本备", HistoryFilter::All, 10)
                .unwrap()[0]
                .id,
            id
        );
        assert!(!db.fts_health_check().unwrap());
        id
    };

    // 重新打开数据库，验证 FTS 健康且仍可搜索，清空备注也生效。
    let db = Db::open(&path).unwrap();
    assert!(!db.fts_health_check().unwrap());
    assert_eq!(
        db.get_history(HistoryFilter::All, Some("部署脚本"), 10, 0)
            .unwrap()[0]
            .id,
        id
    );

    let cleared = db.update_entry(id, None, Some("   ")).unwrap();
    assert!(cleared.note.is_none());
    assert!(
        db.get_history(HistoryFilter::All, Some("部署脚本"), 10, 0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn retention_policy_serialization_and_validation() {
    let custom = RetentionPolicy {
        max_entries: 1200,
        max_age_days: 14,
        max_image_storage_mb: 250,
        protect_favorites: false,
    };
    let pairs = custom.to_kv_pairs();
    let round_trip = RetentionPolicy::from_kv_pairs(pairs.iter().map(|(k, v)| (*k, v.as_str())));
    assert_eq!(round_trip, custom);

    // 非法或缺失键值应回退到安全默认值，不破坏配置。
    let fallback = RetentionPolicy::from_kv_pairs([
        ("retention.max_entries", "-10"),
        ("retention.max_age_days", "not-a-number"),
        ("retention.max_image_storage_mb", "abc"),
        ("retention.protect_favorites", "maybe"),
    ]);
    assert_eq!(fallback, RetentionPolicy::default());

    // 表单输入校验：合法值通过（含 0 表示关闭该规则），非法/空/负数拒绝。
    let parsed = RetentionPolicy::parse_inputs("0", "7", "128", true).unwrap();
    assert_eq!(
        parsed,
        RetentionPolicy {
            max_entries: 0,
            max_age_days: 7,
            max_image_storage_mb: 128,
            protect_favorites: true,
        }
    );
    assert!(RetentionPolicy::parse_inputs("", "7", "0", true).is_err());
    assert!(RetentionPolicy::parse_inputs("-1", "7", "0", true).is_err());
    assert!(RetentionPolicy::parse_inputs("100", "-5", "0", true).is_err());
    assert!(RetentionPolicy::parse_inputs("100", "7", "-2", true).is_err());
    assert!(RetentionPolicy::parse_inputs("abc", "7", "0", true).is_err());
    assert!(RetentionPolicy::parse_inputs("100", "99999", "0", true).is_err());
}

#[test]
fn retention_policy_persists_across_db_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clipboard.db");

    {
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.get_retention_policy().unwrap(),
            RetentionPolicy::default()
        );

        let updated = RetentionPolicy {
            max_entries: 1000,
            max_age_days: 14,
            max_image_storage_mb: 50,
            protect_favorites: false,
        };
        db.set_retention_policy(updated).unwrap();
        assert_eq!(db.get_retention_policy().unwrap(), updated);
    }

    let reopened = Db::open(&path).unwrap();
    assert_eq!(
        reopened.get_retention_policy().unwrap(),
        RetentionPolicy {
            max_entries: 1000,
            max_age_days: 14,
            max_image_storage_mb: 50,
            protect_favorites: false,
        }
    );
}

#[test]
fn zero_limit_disables_specific_rule_while_enforcing_others() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    // 插入 1 条过期非收藏 + 4 条近期非收藏。
    let old_id = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "very old text",
        None,
        None,
        "h-very-old",
        0,
    );
    let mut recent_ids = Vec::new();
    for i in 0..4 {
        recent_ids.push(
            db.add_entry(
                "TEXT",
                &format!("recent {i}"),
                &format!("h-r-{i}"),
                None,
                None,
            )
            .unwrap(),
        );
    }

    // max_entries = 0（关闭条数限制），仅启用 30 天过期限制：只删过期条目，4 条近期全部保留。
    let report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 0,
                max_age_days: 30,
                max_image_storage_mb: 0,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(report.removed, 1);
    assert!(db.get_by_id(old_id).unwrap().is_none());
    assert_eq!(db.history_count().unwrap(), 4);

    // 全部设为 0：不做任何清理。
    let noop = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 0,
                max_age_days: 0,
                max_image_storage_mb: 0,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(noop.removed, 0);
    assert_eq!(db.history_count().unwrap(), 4);

    // max_entries = 2, max_age_days = 0：仅保留最新的 2 条。
    let count_report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 2,
                max_age_days: 0,
                max_image_storage_mb: 0,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(count_report.removed, 2);
    assert!(db.get_by_id(recent_ids[0]).unwrap().is_none());
    assert!(db.get_by_id(recent_ids[1]).unwrap().is_none());
    assert!(db.get_by_id(recent_ids[2]).unwrap().is_some());
    assert!(db.get_by_id(recent_ids[3]).unwrap().is_some());
}

#[test]
fn prune_history_enforces_image_storage_cap_and_favorite_protection() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());
    store.ensure_dirs().unwrap();

    // 构造 3 张图片：各约 600 KiB（总计 ~1.8 MiB > 1 MiB）。
    // 第 1 张（最旧）为收藏，第 2 张为非收藏，第 3 张（最新）为非收藏。
    let make_sized_image =
        |tag: &str, ts: &str, bytes: usize, fav: bool| -> (i64, PathBuf, PathBuf) {
            let png = store.images_dir().join(format!("img_{tag}.png"));
            let thumb = store.thumbnails_dir().join(format!("thumb_{tag}.webp"));
            std::fs::write(&png, vec![0xABu8; bytes]).unwrap();
            std::fs::write(&thumb, vec![0xCDu8; 4096]).unwrap();
            let id = insert_raw(
                &db,
                ts,
                "IMAGE",
                png.to_str().unwrap(),
                Some("[Image]"),
                Some(thumb.to_str().unwrap()),
                &format!("h-img-{tag}"),
                if fav { 1 } else { 0 },
            );
            (id, png, thumb)
        };

    let (fav_id, fav_png, fav_thumb) =
        make_sized_image("1_fav", "2026-01-01 00:00:01", 600 * 1024, true);
    let (old_id, old_png, old_thumb) =
        make_sized_image("2_old", "2026-01-01 00:00:02", 600 * 1024, false);
    let (new_id, new_png, new_thumb) =
        make_sized_image("3_new", "2026-01-01 00:00:03", 600 * 1024, false);

    // 统计信息应包含 3 张图片且字节数 > 1 MiB。
    let stats_before = db.storage_stats(&store).unwrap();
    assert_eq!(stats_before.total_entries, 3);
    assert_eq!(stats_before.favorite_entries, 1);
    assert_eq!(stats_before.image_entries, 3);
    assert!(stats_before.image_dir_bytes > 1024 * 1024);

    // 上限 1 MB 且开启收藏保护：应跳过最旧的收藏图，先淘汰第 2 张非收藏图，再淘汰第 3 张直至 <= 1 MB。
    let report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 0,
                max_age_days: 0,
                max_image_storage_mb: 1,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(report.removed, 2);
    assert_eq!(report.images_removed, 2);
    assert!(db.get_by_id(fav_id).unwrap().is_some(), "收藏图片必须保留");
    assert!(fav_png.exists() && fav_thumb.exists());
    assert!(db.get_by_id(old_id).unwrap().is_none());
    assert!(!old_png.exists() && !old_thumb.exists());
    assert!(db.get_by_id(new_id).unwrap().is_none());
    assert!(!new_png.exists() && !new_thumb.exists());

    let stats_after = db.storage_stats(&store).unwrap();
    assert_eq!(stats_after.image_entries, 1);
    assert!(stats_after.image_dir_bytes <= 1024 * 1024);
}

#[test]
fn prune_history_can_evict_favorites_when_protection_disabled() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    let fav_old = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "old favorite",
        None,
        None,
        "h-fav-old",
        1,
    );
    let recent = db
        .add_entry("TEXT", "recent item", "h-recent-item", None, None)
        .unwrap();

    let report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 0,
                max_age_days: 30,
                max_image_storage_mb: 0,
                protect_favorites: false,
            },
        )
        .unwrap();
    assert_eq!(report.removed, 1);
    assert!(db.get_by_id(fav_old).unwrap().is_none());
    assert!(db.get_by_id(recent).unwrap().is_some());
}

#[test]
fn tiered_bulk_clear_modes_respect_scope_favorites_and_fuzzy_cache() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());

    // 1. 构造：过期非收藏文本/图片、过期收藏文本、近期非收藏文本、近期收藏图片。
    let old_non_fav = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "welcome old non favorite",
        None,
        None,
        "h-old-nf",
        0,
    );
    let old_fav = insert_raw(
        &db,
        "2020-01-01 00:00:00",
        "TEXT",
        "welcome old favorite",
        None,
        None,
        "h-old-f",
        1,
    );
    let old_img = crate::image::process_image(&db, &store, 4, 4, &[10u8; 4 * 4 * 4]).unwrap();
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = '2020-01-01 00:00:00' WHERE id = ?",
            [old_img.id],
        )
        .unwrap();
    let recent_non_fav = db
        .add_entry(
            "TEXT",
            "welcome recent non favorite",
            "h-rec-nf",
            None,
            None,
        )
        .unwrap();
    let fav_img = crate::image::process_image(&db, &store, 4, 4, &[20u8; 4 * 4 * 4]).unwrap();
    db.toggle_favorite(fav_img.id).unwrap();

    // 预热模糊缓存。
    assert_eq!(
        db.fuzzy_search("welocme", HistoryFilter::All, 50)
            .unwrap()
            .len(),
        3
    );

    // 模式 A：清空超过 30 天的非收藏记录（保留过期收藏、近期非收藏与收藏图片）。
    let removed_old = db
        .clear_history(
            &store,
            ClearMode::OlderThanDays {
                days: 30,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(removed_old, 2);
    assert!(db.get_by_id(old_non_fav).unwrap().is_none());
    assert!(db.get_by_id(old_img.id).unwrap().is_none());
    assert!(!Path::new(&old_img.content).exists());
    assert!(!Path::new(old_img.thumbnail_path.as_deref().unwrap()).exists());
    assert!(db.get_by_id(old_fav).unwrap().is_some());
    assert!(db.get_by_id(recent_non_fav).unwrap().is_some());
    assert!(db.get_by_id(fav_img.id).unwrap().is_some());

    // 模糊缓存应已失效并只命中剩余两条文本。
    assert_eq!(
        db.fuzzy_search("welocme", HistoryFilter::All, 50)
            .unwrap()
            .len(),
        2
    );

    // 模式 B：清空全部非收藏（删除 recent_non_fav，保留 old_fav 与 fav_img）。
    let removed_nf = db.clear_history(&store, ClearMode::NonFavorites).unwrap();
    assert_eq!(removed_nf, 1);
    assert!(db.get_by_id(recent_non_fav).unwrap().is_none());
    assert!(db.get_by_id(old_fav).unwrap().is_some());
    assert!(db.get_by_id(fav_img.id).unwrap().is_some());

    // 模式 C：清空全部（含收藏）——删除所有剩余行与收藏图片文件。
    let removed_all = db
        .clear_history(&store, ClearMode::AllIncludingFavorites)
        .unwrap();
    assert_eq!(removed_all, 2);
    assert_eq!(db.history_count().unwrap(), 0);
    assert!(!Path::new(&fav_img.content).exists());
    assert!(!Path::new(fav_img.thumbnail_path.as_deref().unwrap()).exists());
    assert!(
        db.fuzzy_search("welocme", HistoryFilter::All, 50)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn update_image_entry_updates_note_only_and_makes_it_searchable() {
    let (_dir, db) = temp_db();
    let img_id = db
        .add_entry(
            "IMAGE",
            "images/screenshot.png",
            "h-img-note",
            Some("[Image]"),
            Some("thumbs/screenshot.webp"),
        )
        .unwrap();

    // 即使传入 content，图片条目也只更新 note，绝不改写图片路径。
    let entry = db
        .update_entry(
            img_id,
            Some("should be ignored"),
            Some("architecture diagram"),
        )
        .unwrap();
    assert_eq!(entry.content, "images/screenshot.png");
    assert_eq!(
        entry.thumbnail_path.as_deref(),
        Some("thumbs/screenshot.webp")
    );
    assert_eq!(entry.note.as_deref(), Some("architecture diagram"));

    // FTS5 搜索（All 与 Image 筛选）命中图片备注。
    let hits = db
        .get_history(HistoryFilter::Image, Some("architecture"), 10, 0)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, img_id);

    // 模糊搜索（All 筛选）也能通过备注 typo 命中图片，但不污染 Text 筛选。
    let fuzzy_all = db
        .fuzzy_search("archtecture", HistoryFilter::All, 10)
        .unwrap();
    assert_eq!(fuzzy_all.len(), 1);
    assert_eq!(fuzzy_all[0].id, img_id);
    assert!(
        db.fuzzy_search("archtecture", HistoryFilter::Text, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn update_entry_rejects_empty_text_and_duplicate_content() {
    let (_dir, db) = temp_db();
    let first = db
        .add_entry(
            "TEXT",
            "first clip",
            &crate::clipboard::text_hash("first clip"),
            None,
            None,
        )
        .unwrap();
    let second = db
        .add_entry(
            "TEXT",
            "second clip",
            &crate::clipboard::text_hash("second clip"),
            None,
            None,
        )
        .unwrap();

    // 纯空白文本保存必须被拒绝。
    assert!(matches!(
        db.update_entry(first, Some("   \n\t  "), Some("note")),
        Err(DbError::EmptyContent)
    ));
    assert_eq!(db.get_by_id(first).unwrap().unwrap().content, "first clip");

    // 改为与 second 相同内容时必须拒绝保存，且不覆盖任一记录。
    assert!(matches!(
        db.update_entry(first, Some("second clip"), Some("edited copy")),
        Err(DbError::DuplicateContent)
    ));
    let first_entry = db.get_by_id(first).unwrap().unwrap();
    assert_eq!(first_entry.content, "first clip");
    assert_eq!(first_entry.note, None);
    assert_eq!(db.history_count().unwrap(), 2, "不应删除或新增条目");
    assert_eq!(
        db.get_by_id(second).unwrap().unwrap().content,
        "second clip"
    );

    // 不存在的 id 返回 NotFound。
    assert!(matches!(
        db.update_entry(999_999, Some("x"), None),
        Err(DbError::NotFound(999_999))
    ));
}

#[test]
fn legacy_db_without_note_column_upgrades_fts_once_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");

    // 构造旧版数据库：clipboard_history 无 note 列，clipboard_history_fts 只有 4 列且无 AU 触发器。
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE clipboard_history (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
              data_type TEXT NOT NULL,
              content TEXT NOT NULL,
              preview TEXT,
              preview_base64 TEXT,
              is_favorite INTEGER DEFAULT 0 NOT NULL,
              thumbnail_path TEXT,
              content_hash TEXT,
              content_pinyin TEXT,
              content_initials TEXT
            );
            CREATE VIRTUAL TABLE clipboard_history_fts USING fts5(
              content, preview, content_pinyin, content_initials,
              content='clipboard_history', content_rowid=id, tokenize='trigram'
            );
            CREATE TRIGGER clipboard_history_ai AFTER INSERT ON clipboard_history BEGIN
              INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials)
              VALUES (new.id, new.content, new.preview, new.content_pinyin, new.content_initials);
            END;
            CREATE TRIGGER clipboard_history_ad AFTER DELETE ON clipboard_history BEGIN
              INSERT INTO clipboard_history_fts(clipboard_history_fts, rowid, content, preview, content_pinyin, content_initials)
              VALUES ('delete', old.id, old.content, old.preview, old.content_pinyin, old.content_initials);
            END;
            INSERT INTO clipboard_history (data_type, content, preview, content_hash)
            VALUES ('TEXT', 'legacy snippet', 'legacy snippet', 'h-legacy');
            "#,
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    assert!(db.column_exists("clipboard_history", "note").unwrap());
    assert!(db.column_exists("clipboard_history_fts", "note").unwrap());
    assert!(master_has(&db, "trigger", "clipboard_history_au"));
    assert!(!db.fts_health_check().unwrap());

    let existing = db
        .get_history(HistoryFilter::All, Some("legacy"), 10, 0)
        .unwrap();
    assert_eq!(existing.len(), 1);
    assert!(existing[0].note.is_none());

    // 升级后可以直接添加备注并搜索。
    let id = existing[0].id;
    db.update_entry(id, None, Some("upgraded-memo")).unwrap();
    let by_note = db
        .get_history(HistoryFilter::All, Some("upgraded-memo"), 10, 0)
        .unwrap();
    assert_eq!(by_note.len(), 1);
    assert_eq!(by_note[0].id, id);
    assert!(!db.fts_health_check().unwrap());
}

#[test]
fn files_filter_fts_pinyin_and_fuzzy_search() {
    let (_dir, db) = temp_db();

    let text_id = db
        .add_entry("TEXT", "普通文本 welcome", "h-txt", Some("普通文本"), None)
        .unwrap();
    let img_id = db
        .add_entry(
            "IMAGE",
            "C:\\images\\pic.png",
            "h-img",
            Some("[Image]"),
            None,
        )
        .unwrap();
    let files_content =
        "C:\\Users\\Alice\\项目资料\\季度报告.pdf\nC:\\Users\\Alice\\项目资料\\architecture.md";
    let files_id = db
        .add_entry(
            "FILES",
            files_content,
            &crate::clipboard::files_hash(files_content),
            Some("季度报告.pdf 等 2 项"),
            None,
        )
        .unwrap();

    // HistoryFilter::Files 仅返回 FILES 行。
    let files_only = db.get_history(HistoryFilter::Files, None, 10, 0).unwrap();
    assert_eq!(files_only.len(), 1);
    assert_eq!(files_only[0].id, files_id);
    assert_eq!(files_only[0].data_type, "FILES");

    // 按文件名、父目录、中文全拼与首字母搜索均能命中 FILES 条目。
    for query in ["季度报告", "architecture", "项目资料", "jidubaogao", "jdbg"] {
        let hits = db
            .get_history(HistoryFilter::Files, Some(query), 10, 0)
            .unwrap();
        assert_eq!(hits.len(), 1, "查询 {query:?} 应命中 FILES 条目");
        assert_eq!(hits[0].id, files_id);
    }

    // 模糊搜索应尊重 HistoryFilter::Files 与 HistoryFilter::Text。
    let fuzzy_files = db
        .fuzzy_search("archtecture", HistoryFilter::Files, 10)
        .unwrap();
    assert_eq!(fuzzy_files.len(), 1);
    assert_eq!(fuzzy_files[0].id, files_id);

    let fuzzy_text_miss = db
        .fuzzy_search("archtecture", HistoryFilter::Text, 10)
        .unwrap();
    assert!(
        fuzzy_text_miss.is_empty(),
        "TEXT 筛选不应混入 FILES 模糊结果"
    );

    let fuzzy_files_miss = db
        .fuzzy_search("welocme", HistoryFilter::Files, 10)
        .unwrap();
    assert!(
        fuzzy_files_miss.is_empty(),
        "FILES 筛选不应混入 TEXT 模糊结果"
    );

    assert_ne!(text_id, files_id);
    assert_ne!(img_id, files_id);
}

#[test]
fn app_settings_round_trip_and_delete() {
    let (_dir, db) = temp_db();

    // 不存在的键返回 None。
    assert_eq!(db.get_app_setting("ui.hotkey").unwrap(), None);

    db.set_app_setting("ui.hotkey", Some("Ctrl+Shift+V"))
        .unwrap();
    assert_eq!(
        db.get_app_setting("ui.hotkey").unwrap().as_deref(),
        Some("Ctrl+Shift+V")
    );

    // 覆盖写入保持单行。
    db.set_app_setting("ui.hotkey", Some("Ctrl+Alt+F9"))
        .unwrap();
    assert_eq!(
        db.get_app_setting("ui.hotkey").unwrap().as_deref(),
        Some("Ctrl+Alt+F9")
    );

    // 删除后恢复 None，且不影响其他键。
    db.set_app_setting("ui.launch", Some("1")).unwrap();
    db.set_app_setting("ui.hotkey", None).unwrap();
    assert_eq!(db.get_app_setting("ui.hotkey").unwrap(), None);
    assert_eq!(
        db.get_app_setting("ui.launch").unwrap().as_deref(),
        Some("1")
    );

    // 删除不存在的键不报错。
    db.set_app_setting("ui.hotkey", None).unwrap();
}

#[test]
fn count_lines_handles_all_newline_conventions() {
    use crate::clipboard::count_lines;

    assert_eq!(count_lines(""), 0);
    assert_eq!(count_lines("single"), 1);
    assert_eq!(count_lines("single\n"), 1);
    assert_eq!(count_lines("single\r\n"), 1);
    assert_eq!(count_lines("single\r"), 1);
    assert_eq!(count_lines("a\nb"), 2);
    assert_eq!(count_lines("a\nb\n"), 2);
    assert_eq!(count_lines("a\n\nb"), 3);
    assert_eq!(count_lines("a\r\nb\r\nc"), 3);
    assert_eq!(count_lines("a\rb\rc"), 3);
    assert_eq!(count_lines("\n"), 1);
}

#[test]
fn summary_projection_persists_metrics_and_fetches_content_on_demand() {
    let (_dir, db) = temp_db();
    let text = "first line\r\nsecond line\nthird line\n";
    let text_id = db
        .add_entry("TEXT", text, "h-text-sum", Some("first line"), None)
        .unwrap();
    let files_content = "C:\\Docs\\report.pdf\nC:\\Docs\\slides.pptx";
    let files_id = db
        .add_entry(
            "FILES",
            files_content,
            "h-files-sum",
            Some("report.pdf 等 2 项"),
            None,
        )
        .unwrap();
    let img_id = db
        .add_entry(
            "IMAGE",
            "images/img_1.png",
            "h-img-sum",
            Some("[Image]"),
            Some("images/thumbnails/thumb_1.webp"),
        )
        .unwrap();

    let summaries = db
        .get_history_summaries(HistoryFilter::All, None, 10, 0)
        .unwrap();
    assert_eq!(summaries.len(), 3);

    let text_sum = summaries.iter().find(|s| s.id == text_id).unwrap();
    assert_eq!(text_sum.line_count, Some(3));
    assert_eq!(text_sum.char_count, Some(text.chars().count()));
    assert_eq!(text_sum.image_path, None);
    assert_eq!(text_sum.first_file_path, None);
    assert_eq!(
        db.get_entry_content(text_id).unwrap().as_deref(),
        Some(text)
    );

    let files_sum = summaries.iter().find(|s| s.id == files_id).unwrap();
    assert_eq!(files_sum.line_count, Some(2));
    assert_eq!(files_sum.char_count, Some(files_content.chars().count()));
    assert_eq!(files_sum.image_path, None);
    assert_eq!(
        files_sum.first_file_path.as_deref(),
        Some("C:\\Docs\\report.pdf")
    );
    assert_eq!(
        db.get_entry_content(files_id).unwrap().as_deref(),
        Some(files_content)
    );

    let img_sum = summaries.iter().find(|s| s.id == img_id).unwrap();
    assert_eq!(img_sum.line_count, None);
    assert_eq!(img_sum.char_count, None);
    assert_eq!(img_sum.image_path.as_deref(), Some("images/img_1.png"));
    assert_eq!(img_sum.first_file_path, None);

    // update_entry 同步更新 line_count / char_count。
    db.update_entry(text_id, Some("one\ntwo"), Some("edited"))
        .unwrap();
    let updated = db.get_entry_summary_by_id(text_id).unwrap().unwrap();
    assert_eq!(updated.line_count, Some(2));
    assert_eq!(updated.char_count, Some(7));
    assert_eq!(updated.note.as_deref(), Some("edited"));

    // fetch_entry_summaries_by_ids 按 ID 批量返回摘要。
    let batch = db
        .fetch_entry_summaries_by_ids(&[text_id, img_id, 999_999])
        .unwrap();
    assert_eq!(batch.len(), 2);
}

#[test]
fn legacy_db_upgrades_and_backfills_text_metrics_without_rebuilding_fts() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");

    // 构造不含 line_count / char_count 列的旧库。
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE clipboard_history (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
               data_type TEXT NOT NULL,
               content TEXT NOT NULL,
               preview TEXT,
               is_favorite INTEGER DEFAULT 0 NOT NULL,
               thumbnail_path TEXT,
               content_hash TEXT
             );
             INSERT INTO clipboard_history (data_type, content, preview, content_hash)
             VALUES ('TEXT', 'line1\r\nline2\nline3', 'line1', 'h-legacy-1');
             INSERT INTO clipboard_history (data_type, content, preview, content_hash)
             VALUES ('IMAGE', 'images/old.png', '[Image]', 'h-legacy-img');",
        )
        .unwrap();
    }

    let db = Db::open(&db_path).unwrap();
    assert!(db.column_exists("clipboard_history", "line_count").unwrap());
    assert!(db.column_exists("clipboard_history", "char_count").unwrap());

    // 回填前旧文本行为 NULL。
    let before = db
        .get_history_summaries(HistoryFilter::Text, None, 10, 0)
        .unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].line_count, None);
    assert_eq!(before[0].char_count, None);

    // 首次回填更新 1 条 TEXT 行；第二次幂等更新 0 条。
    assert_eq!(db.backfill_text_metrics().unwrap(), 1);
    assert_eq!(db.backfill_text_metrics().unwrap(), 0);

    let after = db
        .get_history_summaries(HistoryFilter::Text, None, 10, 0)
        .unwrap();
    assert_eq!(after[0].line_count, Some(3));
    assert_eq!(
        after[0].char_count,
        Some("line1\r\nline2\nline3".chars().count())
    );
    // FTS 仍然健康且可搜索。
    assert!(!db.fts_health_check().unwrap());
    assert_eq!(
        db.get_history_summaries(HistoryFilter::Text, Some("line2"), 10, 0)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn prune_queries_use_idx_favorite_ts_id_without_temp_btree() {
    let (_dir, db) = temp_db();
    for i in 0..20 {
        db.add_entry(
            "TEXT",
            &format!("entry {i}"),
            &format!("h-plan-{i}"),
            None,
            None,
        )
        .unwrap();
    }

    let explain = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<String> {
        let mut stmt = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        stmt.query_map(params, |row| row.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    // max_age_days = 0 (count prune, protect_favorites = true)
    let count_plan = explain(Db::count_prune_sql(true), &[&500i64]);
    assert!(
        count_plan
            .iter()
            .any(|line| line.contains("SEARCH clipboard_history USING INDEX idx_favorite_ts_id")),
        "count prune 应使用 idx_favorite_ts_id，实际计划: {count_plan:?}"
    );
    assert!(
        !count_plan
            .iter()
            .any(|line| line.contains("USE TEMP B-TREE")),
        "count prune 不应使用 TEMP B-TREE，实际计划: {count_plan:?}"
    );

    // max_age_days = 30 (age prune, protect_favorites = true)
    let age_plan = explain(Db::age_prune_sql(true), &[&"-30 days"]);
    assert!(
        age_plan
            .iter()
            .any(|line| line.contains("SEARCH clipboard_history USING INDEX idx_favorite_ts_id")),
        "age prune 应使用 idx_favorite_ts_id，实际计划: {age_plan:?}"
    );
    assert!(
        !age_plan.iter().any(|line| line.contains("USE TEMP B-TREE")),
        "age prune 不应使用 TEMP B-TREE，实际计划: {age_plan:?}"
    );
}

#[test]
fn prune_evicts_fuzzy_cache_incrementally_without_invalidation() {
    let (_dir, db) = temp_db();

    // 先插入 500 条非收藏文本，并预热模糊缓存。
    let mut ids = Vec::new();
    for i in 0..DEFAULT_MAX_HISTORY_ENTRIES {
        let ts = format!(
            "2026-01-01 {:02}:{:02}:{:02}",
            i / 3600,
            (i / 60) % 60,
            i % 60
        );
        let id = insert_raw(
            &db,
            &ts,
            "TEXT",
            &format!("welcome item {i}"),
            None,
            None,
            &format!("h-inc-{i}"),
            0,
        );
        ids.push(id);
    }

    let snapshot_before = db.fuzzy_candidates_snapshot().unwrap();
    assert_eq!(snapshot_before.len(), DEFAULT_MAX_HISTORY_ENTRIES);
    assert!(db.fuzzy_cache.borrow().is_some());

    // 继续插入 5 条新记录触发稳态 500 条裁剪：fuzzy_cache 必须保持已加载状态（0 次失效）。
    let mut new_ids = Vec::new();
    for i in 0..5 {
        let id = db
            .add_entry(
                "TEXT",
                &format!("welcome newest {i}"),
                &format!("h-inc-new-{i}"),
                None,
                None,
            )
            .unwrap();
        new_ids.push(id);
        assert!(
            db.fuzzy_cache.borrow().is_some(),
            "稳态插入触发裁剪后 fuzzy_cache 不应被清空"
        );
    }

    let snapshot_after = db.fuzzy_candidates_snapshot().unwrap();
    assert_eq!(snapshot_after.len(), DEFAULT_MAX_HISTORY_ENTRIES);
    let cached_ids: std::collections::HashSet<i64> = snapshot_after.iter().map(|c| c.id).collect();
    // 最旧的 5 条应被增量移除。
    for evicted_id in &ids[..5] {
        assert!(!cached_ids.contains(evicted_id));
    }
    // 新增的 5 条应保留在缓存中。
    for new_id in &new_ids {
        assert!(cached_ids.contains(new_id));
    }
}

#[test]
fn prune_db_only_defers_image_file_unlinking() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());
    let img = crate::image::process_image(&db, &store, 4, 4, &[77u8; 4 * 4 * 4]).unwrap();
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = '2020-01-01 00:00:00' WHERE id = ?",
            [img.id],
        )
        .unwrap();

    let (report, pruned_images) = db.prune_history_db_only(&store).unwrap();
    assert_eq!(report.removed, 1);
    assert_eq!(report.images_removed, 1);
    assert_eq!(pruned_images.len(), 1);
    // DB 行已删，但文件尚未在锁内删除。
    assert!(db.get_by_id(img.id).unwrap().is_none());
    assert!(Path::new(&img.content).exists());
    assert!(Path::new(img.thumbnail_path.as_deref().unwrap()).exists());

    // 调用方在锁外删除文件。
    for (orig, thumb) in &pruned_images {
        store.remove_entry_files(orig.as_deref(), thumb.as_deref());
    }
    assert!(!Path::new(&img.content).exists());
    assert!(!Path::new(img.thumbnail_path.as_deref().unwrap()).exists());
}

#[test]
fn rich_text_storage_duplicate_refresh_search_isolation_and_edit_clearing() {
    let (_dir, db) = temp_db();

    // 1. 先按纯文本插入，确认标志位为 false。
    let plain_hash = text_hash("Styled Heading");
    let id = db
        .add_entry(
            "TEXT",
            "Styled Heading",
            &plain_hash,
            Some("Styled Heading"),
            None,
        )
        .unwrap();
    let entry = db.get_by_id(id).unwrap().unwrap();
    assert!(!entry.has_rich_text);
    assert!(!entry.has_html);
    assert!(!entry.has_rtf);
    assert_eq!(db.get_rich_formats(id).unwrap(), (None, None));

    // 2. 相同纯文本携带 HTML 与 RTF 再次到达：刷新富文本列且复用原 id。
    let html_payload =
        "Version:0.9\r\n<div class=\"secret-markup-token\"><b>Styled Heading</b></div>";
    let rtf_payload = "{\\rtf1\\ansi{\\b Styled Heading}\\par rtfonlytoken}";
    let dup_id = db
        .add_entry_with_rich_formats(
            "TEXT",
            "Styled Heading",
            &plain_hash,
            Some("Styled Heading"),
            None,
            Some(html_payload),
            Some(rtf_payload),
        )
        .unwrap();
    assert_eq!(dup_id, id);
    assert_eq!(db.history_count().unwrap(), 1);

    let upgraded = db.get_by_id(id).unwrap().unwrap();
    assert!(upgraded.has_rich_text);
    assert!(upgraded.has_html);
    assert!(upgraded.has_rtf);

    let summary = db.get_entry_summary_by_id(id).unwrap().unwrap();
    assert!(summary.has_rich_text);
    assert!(summary.has_html);
    assert!(summary.has_rtf);

    let (stored_html, stored_rtf) = db.get_rich_formats(id).unwrap();
    assert_eq!(stored_html.as_deref(), Some(html_payload));
    assert_eq!(stored_rtf.as_deref(), Some(rtf_payload));

    // 3. 再次以纯文本到达：不得抹掉已有富文本。
    let plain_again_id = db
        .add_entry(
            "TEXT",
            "Styled Heading",
            &plain_hash,
            Some("Styled Heading"),
            None,
        )
        .unwrap();
    assert_eq!(plain_again_id, id);
    assert_eq!(
        db.get_rich_formats(id).unwrap(),
        (Some(html_payload.to_owned()), Some(rtf_payload.to_owned()))
    );

    // 4. FTS5 与模糊搜索只索引纯文本，绝不索引原始 HTML/RTF 标记。
    assert_eq!(
        db.get_history(HistoryFilter::Text, Some("Styled Heading"), 10, 0)
            .unwrap()
            .len(),
        1
    );
    assert!(
        db.get_history(HistoryFilter::Text, Some("secret-markup-token"), 10, 0)
            .unwrap()
            .is_empty(),
        "FTS5 不得索引 HTML 原始标签"
    );
    assert!(
        db.get_history(HistoryFilter::Text, Some("rtfonlytoken"), 10, 0)
            .unwrap()
            .is_empty(),
        "FTS5 不得索引 RTF 原始标记"
    );
    assert!(
        db.fuzzy_search("secret-markup-token", HistoryFilter::Text, 10)
            .unwrap()
            .is_empty(),
        "模糊搜索不得匹配 HTML 原始标签"
    );

    // 5. 仅编辑备注（正文未变）应保留富文本格式。
    let note_only = db
        .update_entry(id, Some("Styled Heading"), Some("重要标题"))
        .unwrap();
    assert!(note_only.has_rich_text);
    assert_eq!(note_only.note.as_deref(), Some("重要标题"));
    assert_eq!(
        db.get_rich_formats(id).unwrap(),
        (Some(html_payload.to_owned()), Some(rtf_payload.to_owned()))
    );

    // 6. 编辑正文后必须清空 html_content 与 rtf_content，避免陈旧格式污染后续粘贴。
    let edited = db
        .update_entry(id, Some("Edited Plain Heading"), Some("重要标题"))
        .unwrap();
    assert_eq!(edited.content, "Edited Plain Heading");
    assert!(!edited.has_rich_text);
    assert!(!edited.has_html);
    assert!(!edited.has_rtf);
    assert_eq!(db.get_rich_formats(id).unwrap(), (None, None));
}

#[test]
fn legacy_db_upgrades_with_rich_text_columns_via_apply_column_compat() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy_no_rich.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE clipboard_history (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
              data_type TEXT NOT NULL,
              content TEXT NOT NULL,
              preview TEXT,
              is_favorite INTEGER DEFAULT 0 NOT NULL,
              thumbnail_path TEXT,
              content_hash TEXT
            );
            INSERT INTO clipboard_history (data_type, content, preview, content_hash)
            VALUES ('TEXT', 'legacy clip', 'legacy clip', 'h-legacy');
            "#,
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    assert!(
        db.column_exists("clipboard_history", "html_content")
            .unwrap()
    );
    assert!(
        db.column_exists("clipboard_history", "rtf_content")
            .unwrap()
    );

    let entries = db.get_history(HistoryFilter::All, None, 10, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "legacy clip");
    assert!(!entries[0].has_rich_text);
    assert_eq!(db.get_rich_formats(entries[0].id).unwrap(), (None, None));
}

#[test]
fn legacy_db_upgrades_with_clip_groups_without_rebuilding_fts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy_no_groups.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE clipboard_history (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              timestamp DATETIME DEFAULT CURRENT_TIMESTAMP,
              data_type TEXT NOT NULL,
              content TEXT NOT NULL,
              preview TEXT,
              preview_base64 TEXT,
              is_favorite INTEGER DEFAULT 0 NOT NULL,
              thumbnail_path TEXT,
              content_hash TEXT,
              content_pinyin TEXT,
              content_initials TEXT,
              note TEXT,
              line_count INTEGER,
              char_count INTEGER,
              html_content TEXT,
              rtf_content TEXT
            );
            CREATE VIRTUAL TABLE clipboard_history_fts USING fts5(
              content, preview, content_pinyin, content_initials, note,
              content='clipboard_history', content_rowid=id, tokenize='trigram'
            );
            INSERT INTO clipboard_history (data_type, content, preview, content_hash, note)
            VALUES ('TEXT', 'existing query', 'existing query', 'h-existing', 'keep me');
            INSERT INTO clipboard_history_fts(rowid, content, preview, content_pinyin, content_initials, note)
            SELECT id, content, preview, content_pinyin, content_initials, note FROM clipboard_history;
            -- 写入一条标记行以检测是否被重建覆盖。
            CREATE TABLE app_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            "#,
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    assert!(db.table_exists("clip_groups").unwrap());
    assert!(db.column_exists("clipboard_history", "group_id").unwrap());
    let has_index: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_group_ts'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(has_index, 1);

    let entries = db.get_history(HistoryFilter::All, None, 10, 0).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].content, "existing query");
    assert_eq!(entries[0].group_id, None);
    assert!(!db.fts_health_check().unwrap());
}

#[test]
fn group_crud_enforces_case_insensitive_uniqueness_and_preserves_clips_on_delete() {
    let (_dir, db) = temp_db();

    assert!(matches!(
        db.create_group("   "),
        Err(DbError::EmptyGroupName)
    ));
    let sql_group = db.create_group("  Work SQL  ").unwrap();
    assert_eq!(sql_group.name, "Work SQL");
    assert_eq!(sql_group.sort_order, 0);

    // 忽略大小写重名应被拒绝。
    assert!(matches!(
        db.create_group("work sql"),
        Err(DbError::DuplicateGroupName)
    ));

    let notes_group = db.create_group("日常模板").unwrap();
    assert_eq!(notes_group.sort_order, 1);

    let groups = db.list_groups().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].id, sql_group.id);
    assert_eq!(groups[1].id, notes_group.id);

    // 重命名校验：空名、与其他分组忽略大小写冲突、允许自身调整大小写。
    assert!(matches!(
        db.rename_group(sql_group.id, "  "),
        Err(DbError::EmptyGroupName)
    ));
    assert!(matches!(
        db.rename_group(notes_group.id, "WORK SQL"),
        Err(DbError::DuplicateGroupName)
    ));
    let renamed = db.rename_group(sql_group.id, "work sql").unwrap();
    assert_eq!(renamed.name, "work sql");

    // 分配条目并验证删除分组只清空 group_id，不删除条目。
    let clip_id = db
        .add_entry(
            "TEXT",
            "SELECT * FROM users;",
            "h-sql",
            Some("SELECT * FROM users;"),
            None,
        )
        .unwrap();
    let updated = db.set_entry_group(clip_id, Some(sql_group.id)).unwrap();
    assert_eq!(updated.group_id, Some(sql_group.id));
    assert_eq!(
        db.get_by_id(clip_id).unwrap().unwrap().group_id,
        Some(sql_group.id)
    );

    db.delete_group(sql_group.id).unwrap();
    assert_eq!(db.list_groups().unwrap().len(), 1);
    let intact = db
        .get_by_id(clip_id)
        .unwrap()
        .expect("删除分组不应删除剪贴板条目");
    assert_eq!(intact.group_id, None);
    assert_eq!(intact.content, "SELECT * FROM users;");
}

#[test]
fn group_filter_scopes_list_fts_pinyin_and_fuzzy_search() {
    let (_dir, db) = temp_db();
    let work = db.create_group("Work SQL").unwrap();
    let other = db.create_group("Other").unwrap();

    let id_work_sql = db
        .add_entry(
            "TEXT",
            "welcome production database query",
            "h-w1",
            Some("welcome production database query"),
            None,
        )
        .unwrap();
    let id_work_cn = db
        .add_entry(
            "TEXT",
            "北京研发周报模板",
            "h-w2",
            Some("北京研发周报模板"),
            None,
        )
        .unwrap();
    let id_other = db
        .add_entry(
            "TEXT",
            "welcome other group snippet",
            "h-o1",
            Some("welcome other group snippet"),
            None,
        )
        .unwrap();
    let id_ungrouped = db
        .add_entry(
            "TEXT",
            "welcome ungrouped snippet",
            "h-u1",
            Some("welcome ungrouped snippet"),
            None,
        )
        .unwrap();

    db.set_entry_group(id_work_sql, Some(work.id)).unwrap();
    db.set_entry_group(id_work_cn, Some(work.id)).unwrap();
    db.set_entry_group(id_other, Some(other.id)).unwrap();

    // 1. 普通列表分页按分组过滤。
    let work_list = db
        .get_history(HistoryFilter::Group(work.id), None, 50, 0)
        .unwrap();
    let work_ids: Vec<i64> = work_list.iter().map(|e| e.id).collect();
    assert_eq!(work_ids.len(), 2);
    assert!(work_ids.contains(&id_work_sql));
    assert!(work_ids.contains(&id_work_cn));
    assert!(!work_ids.contains(&id_other));
    assert!(!work_ids.contains(&id_ungrouped));

    let work_summaries = db
        .get_history_summaries(HistoryFilter::Group(work.id), None, 50, 0)
        .unwrap();
    assert_eq!(work_summaries.len(), 2);
    assert!(work_summaries.iter().all(|e| e.group_id == Some(work.id)));

    // 2. FTS5 trigram 搜索按分组过滤。
    let fts_hits = db
        .get_history(HistoryFilter::Group(work.id), Some("welcome"), 50, 0)
        .unwrap();
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].id, id_work_sql);

    // 3. 拼音搜索按分组过滤。
    let pinyin_hits = db
        .get_history(HistoryFilter::Group(work.id), Some("beijing"), 50, 0)
        .unwrap();
    assert_eq!(pinyin_hits.len(), 1);
    assert_eq!(pinyin_hits[0].id, id_work_cn);
    assert!(
        db.get_history(HistoryFilter::Group(other.id), Some("beijing"), 50, 0)
            .unwrap()
            .is_empty()
    );

    // 4. 模糊兜底（容错拼写）按分组过滤，且在缓存已加载时响应 set_entry_group 与 delete_group。
    let fuzzy_work = db
        .fuzzy_search("welocme", HistoryFilter::Group(work.id), 10)
        .unwrap();
    assert_eq!(fuzzy_work.len(), 1);
    assert_eq!(fuzzy_work[0].id, id_work_sql);

    // 把 id_ungrouped 加入 work 后，模糊缓存应立即感知。
    db.set_entry_group(id_ungrouped, Some(work.id)).unwrap();
    let fuzzy_after_assign = db
        .fuzzy_search("welocme", HistoryFilter::Group(work.id), 10)
        .unwrap();
    assert_eq!(fuzzy_after_assign.len(), 2);

    // 删除 work 分组后，缓存中不再匹配该分组。
    db.delete_group(work.id).unwrap();
    let fuzzy_after_delete = db
        .fuzzy_search("welocme", HistoryFilter::Group(work.id), 10)
        .unwrap();
    assert!(fuzzy_after_delete.is_empty());
}

#[test]
fn retention_pruning_and_clear_non_favorites_protect_grouped_clips() {
    let (_dir, db) = temp_db();
    let store = ImageStore::from_db_path(db.path());
    let group = db.create_group("Templates").unwrap();

    let ungrouped_old = db
        .add_entry(
            "TEXT",
            "old ungrouped",
            "h-old-u",
            Some("old ungrouped"),
            None,
        )
        .unwrap();
    let grouped_old = db
        .add_entry("TEXT", "old grouped", "h-old-g", Some("old grouped"), None)
        .unwrap();
    db.set_entry_group(grouped_old, Some(group.id)).unwrap();

    // 将两者都设为 60 天前。
    db.conn
        .execute(
            "UPDATE clipboard_history SET timestamp = datetime('now', '-60 days') WHERE id IN (?1, ?2)",
            rusqlite::params![ungrouped_old, grouped_old],
        )
        .unwrap();

    // 1. 按天数清理（protect_favorites = true）保护已分组条目。
    let age_report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 0,
                max_age_days: 30,
                max_image_storage_mb: 0,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(age_report.removed, 1);
    assert!(db.get_by_id(ungrouped_old).unwrap().is_none());
    assert!(db.get_by_id(grouped_old).unwrap().is_some());

    // 2. 按条数上限清理（protect_favorites = true）保护已分组条目。
    let u1 = db
        .add_entry("TEXT", "u1", "h-u1", Some("u1"), None)
        .unwrap();
    let u2 = db
        .add_entry("TEXT", "u2", "h-u2", Some("u2"), None)
        .unwrap();
    let count_report = db
        .prune_history_with_policy(
            &store,
            RetentionPolicy {
                max_entries: 1,
                max_age_days: 0,
                max_image_storage_mb: 0,
                protect_favorites: true,
            },
        )
        .unwrap();
    assert_eq!(count_report.removed, 1);
    assert!(db.get_by_id(grouped_old).unwrap().is_some());
    assert_eq!(
        [u1, u2]
            .iter()
            .filter(|&&id| db.get_by_id(id).unwrap().is_some())
            .count(),
        1
    );

    // 3. clear_non_favorites 保护已分组条目，仅删除未收藏且未分组的条目。
    let cleared = db.clear_non_favorites(&store).unwrap();
    assert_eq!(cleared, 1);
    assert!(db.get_by_id(grouped_old).unwrap().is_some());

    // 4. ClearMode::AllIncludingFavorites 仍清空全部条目（含收藏与已分组）。
    let cleared_all = db
        .clear_history(&store, ClearMode::AllIncludingFavorites)
        .unwrap();
    assert_eq!(cleared_all, 1);
    assert!(db.get_by_id(grouped_old).unwrap().is_none());
}
