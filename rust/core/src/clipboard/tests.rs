//! 剪贴板模块单元测试。
//!
//! 全部使用 fake reader 与临时数据库，不依赖真实剪贴板，也不触碰用户数据库。

use std::collections::VecDeque;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::db::{Db, HistoryFilter};

type Queue = Arc<Mutex<VecDeque<Option<String>>>>;

/// 由测试控制的假读取器：从共享队列取内容，队列为空时返回 `None`。
struct FakeReader {
    queue: Queue,
}

impl ClipboardReader for FakeReader {
    fn read(&mut self) -> Option<String> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .flatten()
    }
}

/// 创建共享队列；`items` 依次作为每次 `read` 的返回值。
fn queue(items: impl IntoIterator<Item = Option<String>>) -> Queue {
    Arc::new(Mutex::new(items.into_iter().collect()))
}

/// 在临时目录中打开数据库并包装为共享句柄。
fn temp_db() -> (TempDir, Arc<Mutex<Db>>) {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db = Db::open(dir.path().join("clipboard.db")).expect("打开数据库失败");
    (dir, Arc::new(Mutex::new(db)))
}

#[test]
fn captures_new_text_and_skips_memory_duplicate() {
    let (_dir, db) = temp_db();
    let queue = queue([Some("hello".to_string()), Some("hello".to_string())]);
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_reader(FakeReader { queue }, move |capture| {
            let _ = tx.send(capture);
        })
        .expect("启动监听失败");

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获第一条");
    assert_eq!(first.preview, "hello");
    assert_eq!(first.content_len, 5);
    assert!(first.id > 0);
    assert!(!first.timestamp.is_empty());

    // 相同内容连续出现只应产生一次事件。
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "重复内容不应再次产生事件"
    );

    monitor.stop();
    assert!(!monitor.is_running());

    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 1);
    let rows = guard.get_history(HistoryFilter::Text, None, 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content, "hello");
    assert_eq!(rows[0].data_type, "TEXT");
    assert_eq!(rows[0].preview.as_deref(), Some("hello"));
}

#[test]
fn ignores_empty_text() {
    let (_dir, db) = temp_db();
    let queue = queue([Some(String::new()), Some("real".to_string())]);
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_reader(FakeReader { queue }, move |capture| {
            let _ = tx.send(capture);
        })
        .expect("启动监听失败");

    let capture = rx.recv_timeout(Duration::from_secs(2)).expect("应捕获文本");
    assert_eq!(capture.preview, "real");
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    monitor.stop();

    assert_eq!(db.lock().unwrap().history_count().unwrap(), 1);
}

#[test]
fn stop_prevents_further_captures() {
    let (_dir, db) = temp_db();
    let queue = queue(Vec::<Option<String>>::new());
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_reader(
            FakeReader {
                queue: Arc::clone(&queue),
            },
            move |capture| {
                let _ = tx.send(capture);
            },
        )
        .expect("启动监听失败");

    // 让线程进入轮询循环后再停止。
    std::thread::sleep(Duration::from_millis(30));
    monitor.stop();
    assert!(!monitor.is_running());

    // 停止后即使有内容也不应被捕获。
    queue
        .lock()
        .unwrap()
        .push_back(Some("after-stop".to_string()));

    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "停止后不应再产生事件"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 0);
}

#[test]
fn duplicate_content_bumps_timestamp_without_new_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clipboard.db");
    let db = Db::open(&path).unwrap();

    // 先写入 "dup"，再把时间戳改到过去，便于观察提升。
    let hash = text_hash("dup");
    let id = db
        .add_entry("TEXT", "dup", &hash, Some("dup"), None)
        .unwrap();
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE clipboard_history SET timestamp = '2000-01-01 00:00:00' WHERE id = ?",
            [id],
        )
        .unwrap();
    }

    let db = Arc::new(Mutex::new(db));
    // 内存 last_hash 先经过 "other"，再回到 "dup"，从而触发数据库层去重。
    let queue = queue([Some("other".to_string()), Some("dup".to_string())]);
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_reader(FakeReader { queue }, move |capture| {
            let _ = tx.send(capture);
        })
        .expect("启动监听失败");

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获 other");
    assert_eq!(first.preview, "other");
    let second = rx.recv_timeout(Duration::from_secs(2)).expect("应捕获 dup");
    assert_eq!(second.preview, "dup");
    assert_eq!(second.id, id, "重复内容应返回原 id");
    monitor.stop();

    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 2, "重复内容不应新增行");
    let entry = guard.get_by_id(id).unwrap().expect("记录应存在");
    assert_ne!(
        entry.timestamp, "2000-01-01 00:00:00",
        "重复内容应提升 timestamp"
    );
}

#[test]
fn hash_and_preview_helpers_match_electron() {
    // 与 Node crypto.createHash('md5').update('abc').digest('hex') 一致。
    assert_eq!(text_hash("abc"), "900150983cd24fb0d6963f7d28e17f72");

    let long = "字".repeat(201);
    assert_eq!(text_preview(&long).chars().count(), 200);
    assert_eq!(text_preview("short"), "short");
}

#[test]
fn starting_twice_returns_already_running() {
    let (_dir, db) = temp_db();
    let queue = queue(Vec::<Option<String>>::new());
    let mut monitor = ClipboardMonitor::new(db, Duration::from_millis(5));
    monitor
        .start_with_reader(
            FakeReader {
                queue: Arc::clone(&queue),
            },
            |_| {},
        )
        .expect("首次启动应成功");

    match monitor.start_with_reader(
        FakeReader {
            queue: Arc::clone(&queue),
        },
        |_| {},
    ) {
        Err(MonitorError::AlreadyRunning) => {}
        other => panic!("重复启动应返回 AlreadyRunning，实际: {other:?}"),
    }
    monitor.stop();
}
