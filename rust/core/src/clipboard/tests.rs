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

/// 模拟带序号的剪贴板（近似 Windows `GetClipboardSequenceNumber` 行为）。
struct SequencedClipboardState {
    sequence: u32,
    payload: Option<CapturePayload>,
}

struct SequencedFakeReader {
    state: Arc<Mutex<SequencedClipboardState>>,
    last_sequence: Option<u32>,
    skip_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl SequencedFakeReader {
    fn new(
        state: Arc<Mutex<SequencedClipboardState>>,
        skip_calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            state,
            last_sequence: None,
            skip_calls,
        }
    }
}

impl ClipboardReader for SequencedFakeReader {
    fn read(&mut self) -> Option<String> {
        match self.read_capture() {
            Some(CapturePayload::Text { text, .. }) => Some(text),
            _ => None,
        }
    }

    fn read_capture(&mut self) -> Option<CapturePayload> {
        let guard = self.state.lock().unwrap();
        if self.last_sequence == Some(guard.sequence) {
            return None;
        }
        self.last_sequence = Some(guard.sequence);
        guard.payload.clone()
    }

    fn skip_current(&mut self) -> Option<CapturePayload> {
        let guard = self.state.lock().unwrap();
        self.last_sequence = Some(guard.sequence);
        self.skip_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        None
    }
}

#[test]
fn privacy_markers_decision_logic_matches_windows_rules() {
    // 无任何隐私标记：正常捕获。
    assert!(!PrivacyMarkers::default().should_skip());

    // ExcludeClipboardContentFromMonitorProcessing 存在即跳过。
    assert!(
        PrivacyMarkers {
            exclude_from_monitor: true,
            ..Default::default()
        }
        .should_skip()
    );

    // Clipboard Viewer Ignore 存在即跳过。
    assert!(
        PrivacyMarkers {
            clipboard_viewer_ignore: true,
            ..Default::default()
        }
        .should_skip()
    );

    // CanIncludeInClipboardHistory == 0 跳过；非 0 允许。
    assert!(
        PrivacyMarkers {
            can_include_in_history: Some(0),
            ..Default::default()
        }
        .should_skip()
    );
    assert!(
        !PrivacyMarkers {
            can_include_in_history: Some(1),
            ..Default::default()
        }
        .should_skip()
    );

    // CanUploadToCloudClipboard == 0 跳过；非 0 允许。
    assert!(
        PrivacyMarkers {
            can_upload_to_cloud: Some(0),
            ..Default::default()
        }
        .should_skip()
    );
    assert!(
        !PrivacyMarkers {
            can_upload_to_cloud: Some(1),
            ..Default::default()
        }
        .should_skip()
    );

    // 任一 DWORD 为 0 即跳过，即使另一项为 1。
    assert!(
        PrivacyMarkers {
            can_include_in_history: Some(1),
            can_upload_to_cloud: Some(0),
            ..Default::default()
        }
        .should_skip()
    );
    assert!(
        !PrivacyMarkers {
            can_include_in_history: Some(1),
            can_upload_to_cloud: Some(1),
            ..Default::default()
        }
        .should_skip()
    );

    // DWORD 解析：4 字节小端正常解析，不足 4 字节返回 None。
    assert_eq!(parse_dword(&[0, 0, 0, 0]), Some(0));
    assert_eq!(parse_dword(&[1, 0, 0, 0]), Some(1));
    assert_eq!(
        parse_dword(&[0x78, 0x56, 0x34, 0x12, 0x99]),
        Some(0x1234_5678)
    );
    assert_eq!(parse_dword(&[0, 0, 0]), None);
    assert_eq!(parse_dword(&[]), None);
}

#[test]
fn pause_gates_text_and_resume_skips_paused_secret_via_sequence() {
    let (_dir, db) = temp_db();
    let state = Arc::new(Mutex::new(SequencedClipboardState {
        sequence: 1,
        payload: Some(CapturePayload::plain_text("before-pause")),
    }));
    let skip_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    assert!(!monitor.is_paused());
    monitor
        .start_with_reader(
            SequencedFakeReader::new(Arc::clone(&state), Arc::clone(&skip_calls)),
            move |capture| {
                let _ = tx.send(capture);
            },
        )
        .expect("启动监听失败");

    // 暂停前正常捕获。
    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获暂停前内容");
    assert_eq!(first.content, "before-pause");

    // 暂停后复制敏感内容：不得入库也不得回调。
    assert!(monitor.toggle_paused());
    assert!(monitor.is_paused());
    std::thread::sleep(Duration::from_millis(20));

    {
        let mut guard = state.lock().unwrap();
        guard.sequence = 2;
        guard.payload = Some(CapturePayload::plain_text("super-secret-api-key"));
    }
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "暂停期间不得捕获剪贴板"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 1);

    // 恢复监听：仍在剪贴板中的敏感内容应被跳过，不入库。
    assert!(!monitor.toggle_paused());
    assert!(!monitor.is_paused());
    assert!(
        rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "恢复时停留在剪贴板中的敏感内容不得被捕获"
    );
    assert_eq!(
        skip_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "恢复时应调用一次 skip_current 推进序号"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 1);

    // 恢复后复制的新普通内容应正常捕获。
    {
        let mut guard = state.lock().unwrap();
        guard.sequence = 3;
        guard.payload = Some(CapturePayload::plain_text("after-resume"));
    }
    let second = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("恢复后的新复制内容应正常捕获");
    assert_eq!(second.content, "after-resume");

    monitor.stop();
    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 2);
    let rows = guard
        .get_history(HistoryFilter::Text, Some("super-secret"), 10, 0)
        .unwrap();
    assert!(rows.is_empty(), "敏感内容不得出现在数据库或 FTS5 索引中");
}

#[test]
fn pause_gates_images_and_default_skip_current_skips_repeating_reader() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("clipboard.db");
    let db = Arc::new(Mutex::new(Db::open(&db_path).expect("打开数据库失败")));
    let images = crate::image::ImageStore::from_db_path(&db_path);

    // 模拟非 Windows 平台：每次 read_capture 都返回当前剪贴板内容（无序号）。
    struct RepeatingReader {
        current: Arc<Mutex<Option<CapturePayload>>>,
    }
    impl ClipboardReader for RepeatingReader {
        fn read(&mut self) -> Option<String> {
            match self.current.lock().unwrap().clone() {
                Some(CapturePayload::Text { text, .. }) => Some(text),
                _ => None,
            }
        }
        fn read_capture(&mut self) -> Option<CapturePayload> {
            self.current.lock().unwrap().clone()
        }
    }

    let current = Arc::new(Mutex::new(None));
    let (tx, rx) = channel();
    let mut monitor =
        ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5)).with_images(images);
    monitor.set_paused(true);
    monitor
        .start_with_events_reader(
            RepeatingReader {
                current: Arc::clone(&current),
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .expect("启动监听失败");

    // 暂停期间复制图片：不得提交图片任务也不得入库。
    *current.lock().unwrap() = Some(CapturePayload::Image {
        width: 2,
        height: 2,
        rgba: vec![255u8; 2 * 2 * 4],
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "暂停期间不得捕获图片"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 0);

    // 恢复监听：仍在剪贴板中的图片应被默认 skip_current 跳过。
    monitor.set_paused(false);
    assert!(
        rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "恢复时停留在剪贴板中的图片不得被捕获"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 0);

    // 随后复制的新文本应正常捕获。
    *current.lock().unwrap() = Some(CapturePayload::plain_text("fresh-text"));
    let event = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("恢复后的新文本应正常捕获");
    match event {
        CaptureEvent::Text(capture) => assert_eq!(capture.content, "fresh-text"),
        other => panic!("期望 Text 事件，实际: {other:?}"),
    }
    monitor.stop();
}

#[test]
fn captures_files_deduplicates_in_memory_and_bumps_existing_row() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let path = dir.path().join("clipboard.db");
    let db = Arc::new(Mutex::new(Db::open(&path).expect("打开数据库失败")));

    struct ScriptedPayloadReader {
        items: Arc<Mutex<VecDeque<Option<CapturePayload>>>>,
    }
    impl ClipboardReader for ScriptedPayloadReader {
        fn read(&mut self) -> Option<String> {
            None
        }
        fn read_capture(&mut self) -> Option<CapturePayload> {
            self.items.lock().unwrap().pop_front().flatten()
        }
    }

    let first_files = vec![
        r"C:\Users\Alice\文档\季度报告.pdf".to_owned(),
        r"C:\Users\Alice\文档\附件\".to_owned(),
    ];
    let items = Arc::new(Mutex::new(VecDeque::from([
        Some(CapturePayload::Files(first_files.clone())),
        // 连续相同列表（含尾斜杠规范化后一致）：应在内存中直接跳过。
        Some(CapturePayload::Files(vec![
            r"C:\Users\Alice\文档\季度报告.pdf".to_owned(),
            r"C:\Users\Alice\文档\附件".to_owned(),
        ])),
    ])));

    let (tx, rx) = channel();
    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_events_reader(
            ScriptedPayloadReader {
                items: Arc::clone(&items),
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .expect("启动监听失败");

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获第一条 FILES 记录");
    let first_id = match first {
        CaptureEvent::Files(capture) => {
            assert_eq!(capture.preview, "季度报告.pdf 等 2 项");
            assert_eq!(
                capture.paths,
                vec![
                    r"C:\Users\Alice\文档\季度报告.pdf",
                    r"C:\Users\Alice\文档\附件",
                ]
            );
            capture.id
        }
        other => panic!("期望 Files 事件，实际: {other:?}"),
    };

    assert!(
        rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "连续相同文件列表应在内存中去重"
    );

    // 将原记录时间戳改到过去，再先复制一段文本后重新复制相同文件列表，验证 DB 去重并提升时间戳。
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE clipboard_history SET timestamp = '2000-01-01 00:00:00' WHERE id = ?",
            [first_id],
        )
        .unwrap();
    }
    {
        let mut queue = items.lock().unwrap();
        queue.push_back(Some(CapturePayload::plain_text("interlude")));
        queue.push_back(Some(CapturePayload::Files(first_files)));
    }

    let text_event = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获插曲文本");
    assert!(matches!(text_event, CaptureEvent::Text(_)));

    let bumped = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("再次复制相同文件列表应命中 DB 去重");
    match bumped {
        CaptureEvent::Files(capture) => {
            assert_eq!(capture.id, first_id, "重复文件列表应复用原 id");
            assert_ne!(
                capture.timestamp, "2000-01-01 00:00:00",
                "重复文件列表应提升 timestamp"
            );
        }
        other => panic!("期望 Files 事件，实际: {other:?}"),
    }

    monitor.stop();
    assert_eq!(
        db.lock().unwrap().history_count().unwrap(),
        2,
        "应仅存 1 条 FILES + 1 条 TEXT"
    );
}

#[test]
fn pause_gates_files_and_resume_skips_paused_files() {
    let (_dir, db) = temp_db();

    struct RepeatingFilesReader {
        current: Arc<Mutex<Option<CapturePayload>>>,
    }
    impl ClipboardReader for RepeatingFilesReader {
        fn read(&mut self) -> Option<String> {
            None
        }
        fn read_capture(&mut self) -> Option<CapturePayload> {
            self.current.lock().unwrap().clone()
        }
    }

    let current = Arc::new(Mutex::new(None));
    let (tx, rx) = channel();
    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor.set_paused(true);
    monitor
        .start_with_events_reader(
            RepeatingFilesReader {
                current: Arc::clone(&current),
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .expect("启动监听失败");

    *current.lock().unwrap() = Some(CapturePayload::Files(vec![
        r"C:\secret\keys.txt".to_owned(),
    ]));
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "暂停期间不得捕获文件"
    );

    monitor.set_paused(false);
    assert!(
        rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "恢复时停留在剪贴板中的文件不得被捕获"
    );
    assert_eq!(db.lock().unwrap().history_count().unwrap(), 0);

    *current.lock().unwrap() = Some(CapturePayload::Files(vec![
        r"C:\public\readme.md".to_owned(),
    ]));
    let event = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("恢复后新复制的文件应正常捕获");
    match event {
        CaptureEvent::Files(capture) => assert_eq!(capture.preview, "readme.md"),
        other => panic!("期望 Files 事件，实际: {other:?}"),
    }
    monitor.stop();
}

#[test]
fn extract_executable_name_handles_windows_unix_and_bare_names() {
    assert_eq!(
        extract_executable_name(r"C:\Program Files\KeePassXC\KeePassXC.exe"),
        Some("KeePassXC.exe".to_owned())
    );
    assert_eq!(
        extract_executable_name("/usr/bin/keepassxc"),
        Some("keepassxc".to_owned())
    );
    assert_eq!(
        extract_executable_name("  putty.exe  "),
        Some("putty.exe".to_owned())
    );
    assert_eq!(extract_executable_name(""), None);
    assert_eq!(extract_executable_name("   "), None);
    assert_eq!(extract_executable_name(r"\\\"), None);
}

#[test]
fn wildcard_process_matching_handles_exact_wildcards_case_and_paths() {
    assert!(matches_process_pattern("KeePass.exe", "keepass.exe"));
    assert!(matches_process_pattern(
        r"C:\Program Files\KeePass\KeePass.exe",
        "KEEPASS.EXE"
    ));
    assert!(!matches_process_pattern("notepad.exe", "keepass.exe"));

    assert!(matches_process_pattern("KeePassXC.exe", "keepass*"));
    assert!(matches_process_pattern("KeePass.exe", "keepass*"));
    assert!(matches_process_pattern("1Password.exe", "*pass*"));
    assert!(matches_process_pattern("Bitwarden.exe", "*.exe"));
    assert!(matches_process_pattern("putty-64bit.exe", "putty*bit*.exe"));
    assert!(matches_process_pattern("anything.exe", "***"));
    assert!(!matches_process_pattern("putty.exe", "keepass*"));
    assert!(!matches_process_pattern("keepass.exe", ""));
    assert!(!matches_process_pattern("", "keepass*"));

    // 线性复杂度回归：大量连续星号不产生指数回溯。
    let long_name = format!("{}.exe", "a".repeat(200));
    assert!(!matches_process_pattern(&long_name, "a*a*a*a*a*a*a*b"));
}

#[test]
fn privacy_config_json_round_trip_ignores_unknown_and_legacy_fields() {
    // 默认配置包含常见密码管理器。
    let defaults = PrivacyConfig::default();
    assert!(defaults.filter_privacy_formats);
    assert!(defaults.is_process_excluded("KeePass.exe"));
    assert!(defaults.is_process_excluded("1Password.exe"));
    assert!(defaults.is_process_excluded("Bitwarden.exe"));

    // 添加/去重/移除与 JSON 往返（不再落盘，持久化由 app_settings 负责）。
    let mut custom = PrivacyConfig {
        filter_privacy_formats: false,
        excluded_processes: vec!["putty*".to_owned()],
    };
    assert!(custom.add_excluded_process("  MyApp\\Special.exe "));
    assert!(!custom.add_excluded_process("PUTTY*"), "大小写不敏感去重");
    assert!(!custom.add_excluded_process("   "), "空白规则应拒绝");

    let loaded = PrivacyConfig::from_json(&custom.to_json()).expect("JSON 往返应成功");
    assert_eq!(loaded, custom);

    // 未知字段忽略；旧版本遗留的 paused 字段可读但不持久化。
    let with_unknown = r#"{
        "filter_privacy_formats": false,
        "paused": true,
        "future_flag": 123,
        "future_obj": {"nested": [true, null, "ok"]},
        "excluded_processes": ["keepass.exe", "ssh*.exe"]
    }"#;
    let parsed = PrivacyConfig::from_json(with_unknown).expect("含未知字段应兼容解析");
    assert!(!parsed.filter_privacy_formats);
    assert_eq!(
        parsed.excluded_processes,
        vec!["keepass.exe".to_owned(), "ssh*.exe".to_owned()]
    );
    assert!(!parsed.to_json().contains("paused"), "暂停状态不得被持久化");

    assert!(PrivacyConfig::from_json("not-json").is_err());
    assert!(PrivacyConfig::from_json(r#"{"paused": 123}"#).is_err());
}

struct SourceQueuedReader {
    items: Arc<Mutex<VecDeque<CapturedItem>>>,
    last_filter_privacy: Arc<std::sync::atomic::AtomicBool>,
}

impl ClipboardReader for SourceQueuedReader {
    fn read(&mut self) -> Option<String> {
        match self.read_capture() {
            Some(CapturePayload::Text { text, .. }) => Some(text),
            _ => None,
        }
    }

    fn read_capture(&mut self) -> Option<CapturePayload> {
        self.read_capture_with_source().map(|item| item.payload)
    }

    fn set_filter_privacy_formats(&mut self, enabled: bool) {
        self.last_filter_privacy
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
    }

    fn read_with_source(&mut self) -> Option<(String, Option<String>)> {
        let item = self.read_capture_with_source()?;
        match item.payload {
            CapturePayload::Text { text, .. } => Some((text, item.source_process)),
            CapturePayload::Image { .. } | CapturePayload::Files(_) => None,
        }
    }

    fn read_capture_with_source(&mut self) -> Option<CapturedItem> {
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
    }
}

#[test]
fn monitor_excludes_text_and_images_from_excluded_processes_and_fails_open() {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("clipboard.db");
    let db = Arc::new(Mutex::new(Db::open(&db_path).expect("打开数据库失败")));
    let images = crate::image::ImageStore::from_db_path(&db_path);

    let items = Arc::new(Mutex::new(VecDeque::from([
        CapturedItem {
            payload: CapturePayload::plain_text("keepass-master-password"),
            source_process: Some("KeePass.exe".to_owned()),
        },
        CapturedItem {
            payload: CapturePayload::Image {
                width: 2,
                height: 2,
                rgba: vec![99u8; 2 * 2 * 4],
            },
            source_process: Some("PuTTY-portable.exe".to_owned()),
        },
        CapturedItem {
            payload: CapturePayload::plain_text("elevated-but-allowed"),
            source_process: None,
        },
        CapturedItem {
            payload: CapturePayload::plain_text("normal-note"),
            source_process: Some("notepad.exe".to_owned()),
        },
        CapturedItem {
            payload: CapturePayload::Image {
                width: 2,
                height: 2,
                rgba: vec![123u8; 2 * 2 * 4],
            },
            source_process: Some("mspaint.exe".to_owned()),
        },
    ])));
    let filter_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = channel();

    let privacy = PrivacyConfig {
        filter_privacy_formats: true,
        excluded_processes: vec!["keepass.exe".to_owned(), "putty*".to_owned()],
    };

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5))
        .with_images(images)
        .with_privacy_config(privacy);
    monitor
        .start_with_events_reader(
            SourceQueuedReader {
                items,
                last_filter_privacy: Arc::clone(&filter_flag),
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .expect("启动监听失败");

    let mut captured_texts = Vec::new();
    let mut captured_images = 0usize;
    for _ in 0..3 {
        match rx
            .recv_timeout(Duration::from_secs(2))
            .expect("应收到 3 条允许的捕获事件")
        {
            CaptureEvent::Text(text) => captured_texts.push(text.content),
            CaptureEvent::Image(_) => captured_images += 1,
            CaptureEvent::Files(_) => panic!("不应出现文件事件"),
        }
    }
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "被排除的文本和图片不得触发事件"
    );
    monitor.stop();

    assert_eq!(
        captured_texts,
        vec!["elevated-but-allowed".to_owned(), "normal-note".to_owned()]
    );
    assert_eq!(captured_images, 1);
    assert!(filter_flag.load(std::sync::atomic::Ordering::SeqCst));

    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 3);
    let leaked = guard
        .get_history(HistoryFilter::All, Some("keepass-master-password"), 10, 0)
        .unwrap();
    assert!(leaked.is_empty(), "被排除进程的秘密不得进入数据库或 FTS5");
}

#[test]
fn monitor_runtime_privacy_config_update_takes_effect_immediately() {
    let (_dir, db) = temp_db();
    let items = Arc::new(Mutex::new(VecDeque::new()));
    let filter_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_reader(
            SourceQueuedReader {
                items: Arc::clone(&items),
                last_filter_privacy: Arc::clone(&filter_flag),
            },
            move |capture| {
                let _ = tx.send(capture);
            },
        )
        .expect("启动监听失败");

    items.lock().unwrap().push_back(CapturedItem {
        payload: CapturePayload::plain_text("before-rule"),
        source_process: Some("custom-vault.exe".to_owned()),
    });
    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("更新规则前应捕获");
    assert_eq!(first.content, "before-rule");

    monitor.update_privacy_config(PrivacyConfig {
        filter_privacy_formats: false,
        excluded_processes: vec!["custom-vault*".to_owned()],
    });
    std::thread::sleep(Duration::from_millis(25));

    items.lock().unwrap().push_back(CapturedItem {
        payload: CapturePayload::plain_text("secret-after-rule"),
        source_process: Some("Custom-Vault.exe".to_owned()),
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "热更新规则后应立即排除匹配进程"
    );
    assert!(
        !filter_flag.load(std::sync::atomic::Ordering::SeqCst),
        "隐私格式过滤开关应实时同步给读取器"
    );

    monitor.stop();
    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 1);
    assert!(
        guard
            .get_history(HistoryFilter::Text, Some("secret-after-rule"), 10, 0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn captures_rich_text_upgrades_duplicate_and_avoids_self_capture_loop() {
    let (_dir, db) = temp_db();
    let items = Arc::new(Mutex::new(VecDeque::from([
        // 1. 先捕获纯文本。
        CapturedItem {
            payload: CapturePayload::plain_text("Formatted Link"),
            source_process: None,
        },
        // 2. 紧接着捕获同文本的 HTML 富文本版本：应单调升级该行，不新建记录。
        CapturedItem {
            payload: CapturePayload::Text {
                text: "Formatted Link".to_owned(),
                html_content: Some(
                    "Version:0.9\r\n<a href=\"https://example.com\">Formatted Link</a>".to_owned(),
                ),
                rtf_content: None,
            },
            source_process: None,
        },
        // 3. 回贴该富文本条目（完全相同的文本与 HTML）：内存中直接跳过，无自捕获循环。
        CapturedItem {
            payload: CapturePayload::Text {
                text: "Formatted Link".to_owned(),
                html_content: Some(
                    "Version:0.9\r\n<a href=\"https://example.com\">Formatted Link</a>".to_owned(),
                ),
                rtf_content: None,
            },
            source_process: None,
        },
        // 4. 以纯文本方式回贴该条目（仅 CF_UNICODETEXT）：同样跳过且不抹掉已存 HTML。
        CapturedItem {
            payload: CapturePayload::plain_text("Formatted Link"),
            source_process: None,
        },
    ])));
    let filter_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (tx, rx) = channel();

    let mut monitor = ClipboardMonitor::new(Arc::clone(&db), Duration::from_millis(5));
    monitor
        .start_with_events_reader(
            SourceQueuedReader {
                items,
                last_filter_privacy: filter_flag,
            },
            move |event| {
                let _ = tx.send(event);
            },
        )
        .expect("启动监听失败");

    let first = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("应捕获纯文本")
    {
        CaptureEvent::Text(capture) => capture,
        other => panic!("期望 Text 事件，实际: {other:?}"),
    };
    assert!(!first.has_rich_text);
    assert!(!first.has_html);
    assert!(!first.has_rtf);

    let upgraded = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("同文本富文本升级应触发刷新事件")
    {
        CaptureEvent::Text(capture) => capture,
        other => panic!("期望 Text 事件，实际: {other:?}"),
    };
    assert_eq!(upgraded.id, first.id, "升级应复用原记录 id");
    assert!(upgraded.has_rich_text);
    assert!(upgraded.has_html);
    assert!(!upgraded.has_rtf);

    assert!(
        rx.recv_timeout(Duration::from_millis(120)).is_err(),
        "重复回贴富文本或纯文本不应再次触发自捕获事件"
    );
    monitor.stop();

    let guard = db.lock().unwrap();
    assert_eq!(guard.history_count().unwrap(), 1);
    let (html, rtf) = guard.get_rich_formats(first.id).unwrap();
    assert!(
        html.as_deref()
            .is_some_and(|s| s.contains("https://example.com"))
    );
    assert_eq!(rtf, None);
}
