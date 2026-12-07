//! 后台轮询监听器。
//!
//! 线程模型：`start` 派生一个后台线程，按 `interval` 轮询 reader；
//! `stop` 置位停止标志并 `join`，保证停止后不再产生事件。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;

use crate::db::Db;

use super::reader::{ClipboardReader, default_reader};
use super::{text_hash, text_preview};

/// 默认轮询间隔。
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(200);

/// 一次成功写入数据库的文本捕获。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextCapture {
    /// 数据库记录 id（重复内容为原 id）。
    pub id: i64,
    /// 数据库记录的时间戳（`YYYY-MM-DD HH:MM:SS`）。
    pub timestamp: String,
    /// 前 200 个字符的预览。
    pub preview: String,
    /// 文本字符数。
    pub content_len: usize,
    /// 完整文本内容；供 GUI 构造 `HistoryEntry` 并在点击时写回剪贴板。
    pub content: String,
    /// 该记录当前的收藏状态（重复内容可能早已被收藏）。
    pub is_favorite: bool,
}

/// 监听器启动错误。
#[derive(Debug, Error)]
pub enum MonitorError {
    /// 已有线程在运行，需先 `stop`。
    #[error("剪贴板监听器已在运行")]
    AlreadyRunning,
    /// 创建后台线程失败。
    #[error("无法启动监听线程: {0}")]
    Spawn(#[from] std::io::Error),
}

/// 文本剪贴板监听器。
///
/// 通过 `Arc<Mutex<Db>>` 与数据库共享连接；每次写入的锁持有时间仅覆盖
/// `add_entry` 与随后的 `get_by_id`。
pub struct ClipboardMonitor {
    db: Arc<Mutex<Db>>,
    interval: Duration,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ClipboardMonitor {
    /// 创建监听器，`interval` 为轮询间隔。
    pub fn new(db: Arc<Mutex<Db>>, interval: Duration) -> Self {
        Self {
            db,
            interval,
            stop: Arc::new(AtomicBool::new(false)),
            handle: None,
        }
    }

    /// 使用当前平台默认读取器启动，忽略捕获结果。
    pub fn start(&mut self) -> Result<(), MonitorError> {
        self.start_with_handler(|_| {})
    }

    /// 使用当前平台默认读取器启动，每次写入成功后回调。
    pub fn start_with_handler<F>(&mut self, on_capture: F) -> Result<(), MonitorError>
    where
        F: Fn(TextCapture) + Send + 'static,
    {
        self.spawn(default_reader, on_capture)
    }

    /// 使用自定义读取器启动（测试或特殊平台使用），每次写入成功后回调。
    pub fn start_with_reader<R, F>(&mut self, reader: R, on_capture: F) -> Result<(), MonitorError>
    where
        R: ClipboardReader + Send + 'static,
        F: Fn(TextCapture) + Send + 'static,
    {
        self.spawn(move || reader, on_capture)
    }

    /// 派生后台线程的公共实现。
    fn spawn<R, M, F>(&mut self, make_reader: M, on_capture: F) -> Result<(), MonitorError>
    where
        R: ClipboardReader + 'static,
        M: FnOnce() -> R + Send + 'static,
        F: Fn(TextCapture) + Send + 'static,
    {
        if self.handle.is_some() {
            return Err(MonitorError::AlreadyRunning);
        }
        self.stop.store(false, Ordering::Relaxed);

        let stop = Arc::clone(&self.stop);
        let db = Arc::clone(&self.db);
        let interval = self.interval;

        let handle = thread::Builder::new()
            .name("pyclip-clipboard".to_string())
            .spawn(move || {
                // reader 在监听线程内构造，避免把平台句柄跨线程移动。
                let mut reader = make_reader();
                let mut last_hash: Option<String> = None;

                while !stop.load(Ordering::Relaxed) {
                    if let Some(text) = reader.read().filter(|text| !text.is_empty()) {
                        let hash = text_hash(&text);
                        // 内存快速跳过：与上次相同则完全跳过，不写库、不提升 timestamp。
                        if last_hash.as_deref() != Some(hash.as_str()) {
                            last_hash = Some(hash.clone());
                            let preview = text_preview(&text);
                            if let Some(capture) = persist(&db, &text, &hash, &preview) {
                                on_capture(capture);
                            }
                        }
                    }
                    thread::sleep(interval);
                }
            })?;

        self.handle = Some(handle);
        Ok(())
    }

    /// 停止监听并等待线程退出；重复调用安全。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                eprintln!("pyclip: 剪贴板监听线程异常退出");
            }
        }
    }

    /// 是否有监听线程在运行。
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }

    /// 当前轮询间隔。
    pub fn interval(&self) -> Duration {
        self.interval
    }
}

impl Drop for ClipboardMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 写入数据库并读取回写记录；锁在回调之前释放。
fn persist(db: &Arc<Mutex<Db>>, text: &str, hash: &str, preview: &str) -> Option<TextCapture> {
    let outcome = {
        let guard = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .add_entry("TEXT", text, hash, Some(preview), None)
            .and_then(|id| guard.get_by_id(id).map(|entry| (id, entry)))
    };

    match outcome {
        Ok((id, Some(entry))) => Some(TextCapture {
            id,
            timestamp: entry.timestamp,
            preview: preview.to_string(),
            content_len: text.chars().count(),
            content: text.to_string(),
            is_favorite: entry.is_favorite,
        }),
        Ok((_id, None)) => None,
        Err(err) => {
            eprintln!("pyclip: 写入剪贴板历史失败: {err}");
            None
        }
    }
}
