//! 后台轮询监听器。
//!
//! 线程模型：`start` 派生一个捕获线程，按 `interval` 轮询 reader；
//! 启用图片时再派生一个图片工作线程，负责编码/写盘/入库，捕获线程只做
//! 尺寸快路径与任务投递，两者通过 mpsc 通信。
//! `stop` 置位停止标志并 `join`，保证停止后不再产生事件。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;

use crate::db::Db;
use crate::image::{ImageError, ImageStore, finalize_image_deferred_unlink, prepare_image};

use super::files::{FilesCapture, files_hash, files_preview, normalize_file_paths};
use super::privacy::PrivacyConfig;
use super::reader::{CapturePayload, ClipboardReader, default_reader};
use super::{CaptureEvent, text_hash, text_preview};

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
    /// 该记录当前所属的自定义分组 id（重复内容可能早已归属某分组）。
    pub group_id: Option<i64>,
    /// 是否携带任意富文本格式（HTML 或 RTF）。
    pub has_rich_text: bool,
    /// 是否携带 `HTML Format` 富文本负载。
    pub has_html: bool,
    /// 是否携带 `Rich Text Format` 富文本负载。
    pub has_rtf: bool,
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

/// 捕获线程投递给图片工作线程的任务。
struct ImageJob {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// 图片工作线程回传给捕获线程的结果。
type ImageOutcome = Result<crate::image::ImageCapture, ImageError>;

/// 剪贴板监听器。
///
/// 通过 `Arc<Mutex<Db>>` 与数据库共享连接；写入锁只覆盖数据库操作，
/// 重量级的图片编码在锁外完成。
pub struct ClipboardMonitor {
    db: Arc<Mutex<Db>>,
    interval: Duration,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    resync_needed: Arc<AtomicBool>,
    privacy: Arc<RwLock<PrivacyConfig>>,
    images: Option<ImageStore>,
    handle: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardMonitor {
    /// 创建监听器，`interval` 为轮询间隔；默认只监听文本。
    pub fn new(db: Arc<Mutex<Db>>, interval: Duration) -> Self {
        Self {
            db,
            interval,
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            resync_needed: Arc::new(AtomicBool::new(false)),
            privacy: Arc::new(RwLock::new(PrivacyConfig::default())),
            images: None,
            handle: None,
            worker: None,
        }
    }

    /// 启用图片捕获，目录从数据库路径派生后传入。
    pub fn with_images(mut self, images: ImageStore) -> Self {
        self.images = Some(images);
        self
    }

    /// 传入初始隐私配置（隐私格式开关与排除进程列表；暂停状态始终独立管理）。
    pub fn with_privacy_config(self, config: PrivacyConfig) -> Self {
        *self
            .privacy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        self
    }

    /// 在运行期间热更新隐私配置（线程安全，无需重启监听线程；不影响暂停状态）。
    pub fn update_privacy_config(&self, config: PrivacyConfig) {
        *self
            .privacy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
    }

    /// 设置暂停状态（线程安全）。
    ///
    /// 从暂停切换为恢复时，会通知监听线程在下一次轮询推进读取器状态，
    /// 跳过暂停期间停留在剪贴板中的敏感内容，不写入数据库。
    pub fn set_paused(&self, paused: bool) {
        if !paused && self.paused.load(Ordering::Acquire) {
            // 必须先发布 resync 标志，再放开 paused，避免监听线程在这两步之间误捕获暂停期间的内容。
            self.resync_needed.store(true, Ordering::Release);
        }
        self.paused.store(paused, Ordering::Release);
    }

    /// 切换暂停状态并返回切换后的状态（`true` 表示已暂停）。
    pub fn toggle_paused(&self) -> bool {
        let mut current = self.paused.load(Ordering::Acquire);
        loop {
            let next = !current;
            if current && !next {
                // 与 set_paused 相同：先通知同步，再放开 paused。
                self.resync_needed.store(true, Ordering::Release);
            }
            match self.paused.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    /// 当前是否处于暂停捕获状态。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// 使用当前平台默认读取器启动，仅回调文本捕获；图片事件被丢弃。
    pub fn start_with_handler<F>(&mut self, on_capture: F) -> Result<(), MonitorError>
    where
        F: Fn(TextCapture) + Send + 'static,
    {
        self.spawn(
            default_reader,
            move |event| {
                if let CaptureEvent::Text(capture) = event {
                    on_capture(capture);
                }
            },
            false,
        )
    }

    /// 使用当前平台默认读取器启动，回调文本、文件与图片捕获（图片需先 `with_images`）。
    pub fn start_with_events<F>(&mut self, on_capture: F) -> Result<(), MonitorError>
    where
        F: Fn(CaptureEvent) + Send + 'static,
    {
        self.spawn(default_reader, on_capture, true)
    }

    /// 使用自定义读取器启动（测试或特殊平台使用），仅回调文本捕获。
    pub fn start_with_reader<R, F>(&mut self, reader: R, on_capture: F) -> Result<(), MonitorError>
    where
        R: ClipboardReader + Send + 'static,
        F: Fn(TextCapture) + Send + 'static,
    {
        self.spawn(
            move || reader,
            move |event| {
                if let CaptureEvent::Text(capture) = event {
                    on_capture(capture);
                }
            },
            false,
        )
    }

    /// 使用自定义读取器启动并回调完整捕获事件（测试图片/文件捕获与暂停恢复用）。
    #[cfg(test)]
    pub(crate) fn start_with_events_reader<R, F>(
        &mut self,
        reader: R,
        on_capture: F,
    ) -> Result<(), MonitorError>
    where
        R: ClipboardReader + Send + 'static,
        F: Fn(CaptureEvent) + Send + 'static,
    {
        self.spawn(move || reader, on_capture, true)
    }

    /// 派生捕获线程（以及可选的图片工作线程）的公共实现。
    fn spawn<R, M, F>(
        &mut self,
        make_reader: M,
        on_capture: F,
        capture_images: bool,
    ) -> Result<(), MonitorError>
    where
        R: ClipboardReader + 'static,
        M: FnOnce() -> R + Send + 'static,
        F: Fn(CaptureEvent) + Send + 'static,
    {
        if self.handle.is_some() {
            return Err(MonitorError::AlreadyRunning);
        }
        self.stop.store(false, Ordering::Relaxed);

        let stop = Arc::clone(&self.stop);
        let paused = Arc::clone(&self.paused);
        let resync_needed = Arc::clone(&self.resync_needed);
        let privacy = Arc::clone(&self.privacy);
        let db = Arc::clone(&self.db);
        let interval = self.interval;

        // 只有真正的图片工作线程才会持有这对通道。
        let (job_tx, job_rx) = if capture_images && self.images.is_some() {
            let (tx, rx) = mpsc::channel::<ImageJob>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (outcome_tx, outcome_rx) = mpsc::channel::<ImageOutcome>();

        if let (Some(images), Some(job_rx)) = (self.images.clone(), job_rx) {
            let worker_db = Arc::clone(&db);
            let worker = thread::Builder::new()
                .name("pyclip-image-worker".to_string())
                .spawn(move || {
                    while let Ok(job) = job_rx.recv() {
                        // 编码/写盘在锁外完成，只有入库阶段短暂持有数据库锁；
                        // 淘汰/重复图片文件也在释放数据库锁后再删除。
                        let outcome = prepare_image(&images, job.width, job.height, &job.rgba)
                            .and_then(|prepared| {
                                let (capture, pruned_images) = {
                                    let guard = worker_db
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    finalize_image_deferred_unlink(&guard, prepared)?
                                };
                                for (img, thumb) in &pruned_images {
                                    images.remove_entry_files(img.as_deref(), thumb.as_deref());
                                }
                                Ok(capture)
                            });
                        if let Err(err) = &outcome {
                            eprintln!("pyclip: 图片处理失败: {err}");
                        }
                        if outcome_tx.send(outcome).is_err() {
                            break;
                        }
                    }
                })?;
            self.worker = Some(worker);
        }

        let handle = thread::Builder::new()
            .name("pyclip-clipboard".to_string())
            .spawn(move || {
                // reader 在监听线程内构造，避免把平台句柄跨线程移动。
                let mut reader = make_reader();
                let mut last_hash: Option<String> = None;
                let mut last_rich_flags: (bool, bool) = (false, false);
                let mut last_image: Option<(u32, u32, usize)> = None;

                while !stop.load(Ordering::Relaxed) {
                    // 先排空图片工作线程的结果，回调统一在捕获线程执行。
                    while let Ok(outcome) = outcome_rx.try_recv() {
                        if let Ok(capture) = outcome {
                            on_capture(CaptureEvent::Image(capture));
                        }
                    }

                    if paused.load(Ordering::Acquire) {
                        thread::sleep(interval);
                        continue;
                    }

                    if resync_needed.swap(false, Ordering::AcqRel) {
                        sync_after_resume(
                            &mut reader,
                            &mut last_hash,
                            &mut last_rich_flags,
                            &mut last_image,
                        );
                        thread::sleep(interval);
                        continue;
                    }

                    let filter_privacy_formats = privacy
                        .read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .filter_privacy_formats;
                    reader.set_filter_privacy_formats(filter_privacy_formats);

                    if capture_images {
                        if let Some(captured) = reader.read_capture_with_source() {
                            if is_source_excluded(&privacy, captured.source_process.as_deref()) {
                                thread::sleep(interval);
                                continue;
                            }
                            match captured.payload {
                                CapturePayload::Image {
                                    width,
                                    height,
                                    rgba,
                                } => {
                                    let signature = (width, height, rgba.len());
                                    // 与 Electron 一致的快路径：尺寸+字节长度相同则跳过。
                                    if last_image != Some(signature) {
                                        last_image = Some(signature);
                                        if let Some(tx) = &job_tx {
                                            let _ = tx.send(ImageJob {
                                                width,
                                                height,
                                                rgba,
                                            });
                                        }
                                    }
                                }
                                CapturePayload::Text {
                                    text,
                                    html_content,
                                    rtf_content,
                                } => {
                                    handle_text(
                                        &db,
                                        &on_capture,
                                        &mut last_hash,
                                        &mut last_rich_flags,
                                        text,
                                        html_content,
                                        rtf_content,
                                    );
                                }
                                CapturePayload::Files(paths) => {
                                    last_rich_flags = (false, false);
                                    handle_files(&db, &on_capture, &mut last_hash, paths);
                                }
                            }
                        }
                    } else if let Some((text, source_process)) = reader.read_with_source() {
                        if !text.is_empty()
                            && !is_source_excluded(&privacy, source_process.as_deref())
                        {
                            handle_text(
                                &db,
                                &on_capture,
                                &mut last_hash,
                                &mut last_rich_flags,
                                text,
                                None,
                                None,
                            );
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
        // 捕获线程退出后 job_tx 被释放，工作线程随之结束。
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                eprintln!("pyclip: 图片工作线程异常退出");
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

/// 判断来源进程是否命中当前排除规则；来源进程未知时按 fail-open 允许捕获。
fn is_source_excluded(privacy: &Arc<RwLock<PrivacyConfig>>, source_process: Option<&str>) -> bool {
    let Some(process_name) = source_process else {
        return false;
    };
    privacy
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_process_excluded(process_name)
}

/// 恢复监听时推进读取器状态：同步内存去重签名但不写入数据库、不触发回调。
fn sync_after_resume<R: ClipboardReader>(
    reader: &mut R,
    last_hash: &mut Option<String>,
    last_rich_flags: &mut (bool, bool),
    last_image: &mut Option<(u32, u32, usize)>,
) {
    match reader.skip_current() {
        Some(CapturePayload::Text {
            text,
            html_content,
            rtf_content,
        }) if !text.is_empty() => {
            *last_hash = Some(text_hash(&text));
            *last_rich_flags = (
                html_content.as_deref().is_some_and(|s| !s.is_empty()),
                rtf_content.as_deref().is_some_and(|s| !s.is_empty()),
            );
        }
        Some(CapturePayload::Image {
            width,
            height,
            rgba,
        }) => {
            *last_image = Some((width, height, rgba.len()));
        }
        Some(CapturePayload::Files(paths)) => {
            let normalized = normalize_file_paths(&paths);
            if !normalized.is_empty() {
                let content = normalized.join("\n");
                *last_hash = Some(files_hash(&content));
                *last_rich_flags = (false, false);
            }
        }
        Some(CapturePayload::Text { .. }) | None => {}
    }
}

/// 文本路径：内存快速跳过 → 写库 → 回调。
fn handle_text<F>(
    db: &Arc<Mutex<Db>>,
    on_capture: &F,
    last_hash: &mut Option<String>,
    last_rich_flags: &mut (bool, bool),
    text: String,
    html_content: Option<String>,
    rtf_content: Option<String>,
) where
    F: Fn(CaptureEvent),
{
    if text.is_empty() {
        return;
    }
    let html_content = html_content.filter(|s| !s.is_empty());
    let rtf_content = rtf_content.filter(|s| !s.is_empty());
    let incoming_html = html_content.is_some();
    let incoming_rtf = rtf_content.is_some();

    let hash = text_hash(&text);
    // 内存快速跳过：同文本且未新增富文本格式时完全跳过，防止回贴富文本或纯文本产生自捕获循环；
    // 若先前捕获的是纯文本，随后立即复制同文本的富文本版本，则单调升级一次并写库。
    if last_hash.as_deref() == Some(hash.as_str()) {
        let upgrades_rich =
            (incoming_html && !last_rich_flags.0) || (incoming_rtf && !last_rich_flags.1);
        if !upgrades_rich {
            return;
        }
        last_rich_flags.0 |= incoming_html;
        last_rich_flags.1 |= incoming_rtf;
    } else {
        *last_hash = Some(hash.clone());
        *last_rich_flags = (incoming_html, incoming_rtf);
    }

    let preview = text_preview(&text);
    if let Some(capture) = persist_text(
        db,
        &text,
        &hash,
        &preview,
        html_content.as_deref(),
        rtf_content.as_deref(),
    ) {
        on_capture(CaptureEvent::Text(capture));
    }
}

/// 写入文本记录并读取回写记录；锁在删除淘汰图片文件与回调之前释放。
fn persist_text(
    db: &Arc<Mutex<Db>>,
    text: &str,
    hash: &str,
    preview: &str,
    html_content: Option<&str>,
    rtf_content: Option<&str>,
) -> Option<TextCapture> {
    let outcome = {
        let guard = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let db_path = guard.path().to_path_buf();
        guard
            .add_entry_with_rich_formats_returning_pruned_images(
                "TEXT",
                text,
                hash,
                Some(preview),
                None,
                html_content,
                rtf_content,
            )
            .and_then(|(id, pruned_images)| {
                guard
                    .get_by_id(id)
                    .map(|entry| (id, entry, db_path, pruned_images))
            })
    };

    match outcome {
        Ok((id, Some(entry), db_path, pruned_images)) => {
            if !pruned_images.is_empty() {
                let store = ImageStore::from_db_path(&db_path);
                for (img, thumb) in &pruned_images {
                    store.remove_entry_files(img.as_deref(), thumb.as_deref());
                }
            }
            Some(TextCapture {
                id,
                timestamp: entry.timestamp,
                preview: preview.to_string(),
                content_len: text.chars().count(),
                content: text.to_string(),
                is_favorite: entry.is_favorite,
                group_id: entry.group_id,
                has_rich_text: entry.has_rich_text,
                has_html: entry.has_html,
                has_rtf: entry.has_rtf,
            })
        }
        Ok((_id, None, db_path, pruned_images)) => {
            if !pruned_images.is_empty() {
                let store = ImageStore::from_db_path(&db_path);
                for (img, thumb) in &pruned_images {
                    store.remove_entry_files(img.as_deref(), thumb.as_deref());
                }
            }
            None
        }
        Err(err) => {
            eprintln!("pyclip: 写入剪贴板历史失败: {err}");
            None
        }
    }
}

/// 文件路径列表路径：规范化 → 内存快速跳过 → 写库 → 回调。
fn handle_files<F>(
    db: &Arc<Mutex<Db>>,
    on_capture: &F,
    last_hash: &mut Option<String>,
    paths: Vec<String>,
) where
    F: Fn(CaptureEvent),
{
    let normalized = normalize_file_paths(&paths);
    if normalized.is_empty() {
        return;
    }
    let content = normalized.join("\n");
    let hash = files_hash(&content);
    if last_hash.as_deref() == Some(hash.as_str()) {
        return;
    }
    *last_hash = Some(hash.clone());

    let preview = files_preview(&normalized);
    if let Some(capture) = persist_files(db, &content, &hash, &preview, normalized) {
        on_capture(CaptureEvent::Files(capture));
    }
}

/// 写入文件列表记录并读取回写记录；锁在删除淘汰图片文件与回调之前释放。
fn persist_files(
    db: &Arc<Mutex<Db>>,
    content: &str,
    hash: &str,
    preview: &str,
    paths: Vec<String>,
) -> Option<FilesCapture> {
    let outcome = {
        let guard = db.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let db_path = guard.path().to_path_buf();
        guard
            .add_entry_returning_pruned_images("FILES", content, hash, Some(preview), None)
            .and_then(|(id, pruned_images)| {
                guard
                    .get_by_id(id)
                    .map(|entry| (id, entry, db_path, pruned_images))
            })
    };

    match outcome {
        Ok((id, Some(entry), db_path, pruned_images)) => {
            if !pruned_images.is_empty() {
                let store = ImageStore::from_db_path(&db_path);
                for (img, thumb) in &pruned_images {
                    store.remove_entry_files(img.as_deref(), thumb.as_deref());
                }
            }
            Some(FilesCapture {
                id,
                timestamp: entry.timestamp,
                preview: preview.to_string(),
                content: content.to_string(),
                paths,
                is_favorite: entry.is_favorite,
                group_id: entry.group_id,
            })
        }
        Ok((_id, None, db_path, pruned_images)) => {
            if !pruned_images.is_empty() {
                let store = ImageStore::from_db_path(&db_path);
                for (img, thumb) in &pruned_images {
                    store.remove_entry_files(img.as_deref(), thumb.as_deref());
                }
            }
            None
        }
        Err(err) => {
            eprintln!("pyclip: 写入文件剪贴板历史失败: {err}");
            None
        }
    }
}
