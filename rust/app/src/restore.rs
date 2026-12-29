//! 后台剪贴板回贴工作线程（`pyclip-restore-worker`）。
//!
//! 设计要点：
//! - 将 `IMAGE`（PNG 磁盘读取 + RGBA 解码 + `arboard::Clipboard::set_image`）与
//!   `FILES`（按需读取路径列表 + 200 ms 超时预算的存在性检查 + `write_files_to_clipboard`）
//!   从 UI 线程移到持久化单飞后台线程，保持弹窗首帧与交互 < 16.67 ms；
//! - 采用最新覆盖（latest-wins）单槽队列，连续点击不会堆积旧任务或派生无界线程；
//! - UI 与工作线程共享原子代次 `restore_generation: Arc<AtomicU64>`：每次发起新回贴
//!   （含同步 `TEXT` 回贴）、隐藏窗口或关闭数据库时递增；工作线程在真正写入系统剪贴板
//!   前再次校验代次，过期任务直接丢弃且绝不触碰剪贴板；
//! - 完成后通过 `ctx.request_repaint()` 唤醒 UI，由 `poll_restore` 排空并再次校验代次。

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pyclip_core::{Db, ExistingPathsSplit, ImageStore, parse_file_paths, partition_existing_paths};

use crate::platform;

/// 文件路径存在性检查超时预算（防止离线 UNC / 网络盘符阻塞过久）。
pub const FILES_EXISTENCE_TIMEOUT: Duration = Duration::from_millis(200);

/// 投递给后台回贴工作线程的任务负载。
#[derive(Debug, Clone)]
pub enum RestorePayload {
    /// 图片回贴：原图文件路径。
    Image { path: PathBuf },
    /// 文件列表回贴：按条目 ID 从数据库读取规范路径列表（或测试中直接提供内联内容）。
    Files {
        entry_id: i64,
        inline_content: Option<String>,
    },
}

/// 一次异步回贴请求。
#[derive(Debug, Clone)]
pub struct RestoreJob {
    pub generation: u64,
    pub entry_id: i64,
    pub auto_paste: bool,
    pub payload: RestorePayload,
}

/// 后台回贴完成后的结果，回传给 UI 的 `poll_restore`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreResult {
    pub generation: u64,
    pub entry_id: i64,
    pub auto_paste: bool,
    pub outcome: RestoreOutcome,
}

/// 一次回贴操作的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// 写入剪贴板成功；可选附带信息提示（例如部分缺失路径已跳过）。
    Ok { info_notice: Option<String> },
    /// 失败或全部路径缺失时的错误提示。
    Err(String),
}

/// 单槽最新覆盖队列。
struct LatestSlot {
    pending: Option<RestoreJob>,
    closed: bool,
}

/// 可注入的回贴后端（生产实现调用真实磁盘/剪贴板，单测可替换为确定性替身）。
trait RestoreBackend: Send + 'static {
    fn decode_image(&self, path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String>;
    fn write_image(&self, width: u32, height: u32, rgba: Vec<u8>) -> Result<(), String>;
    fn load_entry_content(&self, entry_id: i64) -> Result<Option<String>, String>;
    fn check_existing_paths(&self, paths: &[String], timeout: Duration) -> ExistingPathsSplit;
    fn write_files(&self, paths: &[String]) -> Result<(), String>;
}

/// 生产回贴后端。
struct LiveRestoreBackend {
    store: ImageStore,
    db: Arc<Mutex<Db>>,
}

impl RestoreBackend for LiveRestoreBackend {
    fn decode_image(&self, path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String> {
        self.store
            .decode_original_rgba(path)
            .map_err(|err| format!("读取原图失败：{err}"))
    }

    fn write_image(&self, width: u32, height: u32, rgba: Vec<u8>) -> Result<(), String> {
        let image = arboard::ImageData {
            width: width as usize,
            height: height as usize,
            bytes: Cow::Owned(rgba),
        };
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_image(image))
            .map_err(|err| format!("写入剪贴板图片失败：{err}"))
    }

    fn load_entry_content(&self, entry_id: i64) -> Result<Option<String>, String> {
        let guard = match self.db.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .get_entry_content(entry_id)
            .map_err(|err| format!("读取条目内容失败：{err}"))
    }

    fn check_existing_paths(&self, paths: &[String], timeout: Duration) -> ExistingPathsSplit {
        check_paths_with_timeout(paths, timeout, partition_existing_paths)
    }

    fn write_files(&self, paths: &[String]) -> Result<(), String> {
        platform::write_files_to_clipboard(paths)
            .map_err(|err| format!("写入剪贴板文件失败：{err}"))
    }
}

/// 在限定超时预算内执行路径存在性检查；超时后回退为全部路径（交由粘贴目标判定）。
pub(crate) fn check_paths_with_timeout<F>(
    paths: &[String],
    timeout: Duration,
    partition: F,
) -> ExistingPathsSplit
where
    F: FnOnce(&[String]) -> ExistingPathsSplit + Send + 'static,
{
    let paths_for_check = paths.to_vec();
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("pyclip-path-check".to_owned())
        .spawn(move || {
            let _ = tx.send(partition(&paths_for_check));
        });
    match rx.recv_timeout(timeout) {
        Ok(split) => split,
        Err(_) => ExistingPathsSplit {
            existing: paths.to_vec(),
            missing: Vec::new(),
        },
    }
}

/// 持久化单飞后台回贴工作线程句柄。
pub struct RestoreWorker {
    slot: Arc<(Mutex<LatestSlot>, Condvar)>,
    result_rx: Receiver<RestoreResult>,
    handle: Option<JoinHandle<()>>,
}

impl RestoreWorker {
    /// 启动生产回贴工作线程 `pyclip-restore-worker`。
    pub fn new(
        store: ImageStore,
        db: Arc<Mutex<Db>>,
        generation: Arc<AtomicU64>,
        ctx: egui::Context,
    ) -> Self {
        let backend = LiveRestoreBackend { store, db };
        Self::with_backend(backend, generation, move || ctx.request_repaint())
    }

    /// 内部通用构造器（便于单测注入自定义后端与唤醒回调）。
    fn with_backend<B, W>(backend: B, generation: Arc<AtomicU64>, wake_ui: W) -> Self
    where
        B: RestoreBackend,
        W: Fn() + Send + 'static,
    {
        let slot = Arc::new((
            Mutex::new(LatestSlot {
                pending: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let (result_tx, result_rx) = mpsc::channel::<RestoreResult>();

        let worker_slot = Arc::clone(&slot);
        let handle = thread::Builder::new()
            .name("pyclip-restore-worker".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_slot;
                loop {
                    let job = {
                        let mut guard = match lock.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while guard.pending.is_none() && !guard.closed {
                            guard = match cvar.wait(guard) {
                                Ok(guard) => guard,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                        if guard.closed {
                            break;
                        }
                        guard.pending.take()
                    };

                    let Some(job) = job else {
                        continue;
                    };

                    if let Some(result) = execute_job(&backend, &generation, job) {
                        if result_tx.send(result).is_err() {
                            break;
                        }
                        wake_ui();
                    }
                }
            })
            .ok();

        Self {
            slot,
            result_rx,
            handle,
        }
    }

    /// 提交一个最新回贴任务（覆盖尚未开始执行的旧任务）。
    pub fn submit(&self, job: RestoreJob) {
        let (lock, cvar) = &*self.slot;
        let mut guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !guard.closed {
            guard.pending = Some(job);
            cvar.notify_one();
        }
    }

    /// 非阻塞排空已完成的结果（每帧在 `eframe::App::logic` 的 `poll_restore` 中调用）。
    pub fn try_recv(&self) -> Option<RestoreResult> {
        self.result_rx.try_recv().ok()
    }
}

impl Drop for RestoreWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.slot;
        {
            let mut guard = match lock.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.closed = true;
            guard.pending = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 执行单个回贴任务；在耗时 I/O 之后、真正写剪贴板之前校验 `restore_generation`，
/// 若已过期则跳过剪贴板写入并返回 `None`。
fn execute_job<B: RestoreBackend>(
    backend: &B,
    generation: &AtomicU64,
    job: RestoreJob,
) -> Option<RestoreResult> {
    if generation.load(Ordering::Acquire) != job.generation {
        return None;
    }

    let outcome = match job.payload {
        RestorePayload::Image { path } => match backend.decode_image(&path) {
            Ok((width, height, rgba)) => {
                if generation.load(Ordering::Acquire) != job.generation {
                    return None;
                }
                match backend.write_image(width, height, rgba) {
                    Ok(()) => RestoreOutcome::Ok { info_notice: None },
                    Err(err) => RestoreOutcome::Err(err),
                }
            }
            Err(err) => RestoreOutcome::Err(err),
        },
        RestorePayload::Files {
            entry_id,
            inline_content,
        } => {
            let content = match inline_content {
                Some(content) => content,
                None => match backend.load_entry_content(entry_id) {
                    Ok(Some(content)) => content,
                    Ok(None) => {
                        return Some(RestoreResult {
                            generation: job.generation,
                            entry_id: job.entry_id,
                            auto_paste: job.auto_paste,
                            outcome: RestoreOutcome::Err(
                                "文件条目不存在，无法写入剪贴板".to_owned(),
                            ),
                        });
                    }
                    Err(err) => {
                        return Some(RestoreResult {
                            generation: job.generation,
                            entry_id: job.entry_id,
                            auto_paste: job.auto_paste,
                            outcome: RestoreOutcome::Err(err),
                        });
                    }
                },
            };
            let paths = parse_file_paths(&content);
            if paths.is_empty() {
                RestoreOutcome::Err("文件条目为空，无法写入剪贴板".to_owned())
            } else {
                let split = backend.check_existing_paths(&paths, FILES_EXISTENCE_TIMEOUT);
                if generation.load(Ordering::Acquire) != job.generation {
                    return None;
                }
                if split.existing.is_empty() {
                    RestoreOutcome::Err("原文件或文件夹已不存在，剪贴板未更改".to_owned())
                } else {
                    match backend.write_files(&split.existing) {
                        Ok(()) => {
                            let info_notice = (!split.missing.is_empty()).then(|| {
                                format!(
                                    "已复制 {} 项，跳过 {} 个不存在的路径",
                                    split.existing.len(),
                                    split.missing.len()
                                )
                            });
                            RestoreOutcome::Ok { info_notice }
                        }
                        Err(err) => RestoreOutcome::Err(err),
                    }
                }
            }
        }
    };

    if generation.load(Ordering::Acquire) != job.generation {
        return None;
    }

    Some(RestoreResult {
        generation: job.generation,
        entry_id: job.entry_id,
        auto_paste: job.auto_paste,
        outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeBackend {
        decode_delay: Duration,
        image_writes: Arc<AtomicUsize>,
        file_writes: Arc<Mutex<Vec<Vec<String>>>>,
        partition_mode: PartitionMode,
    }

    #[derive(Clone)]
    enum PartitionMode {
        AllMissing,
        Partial { missing_suffix: &'static str },
        SlowTimeout(Duration),
    }

    impl RestoreBackend for FakeBackend {
        fn decode_image(&self, _path: &std::path::Path) -> Result<(u32, u32, Vec<u8>), String> {
            if !self.decode_delay.is_zero() {
                thread::sleep(self.decode_delay);
            }
            Ok((2, 2, vec![255; 16]))
        }

        fn write_image(&self, _width: u32, _height: u32, _rgba: Vec<u8>) -> Result<(), String> {
            self.image_writes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }

        fn load_entry_content(&self, _entry_id: i64) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn check_existing_paths(&self, paths: &[String], timeout: Duration) -> ExistingPathsSplit {
            match self.partition_mode {
                PartitionMode::AllMissing => ExistingPathsSplit {
                    existing: Vec::new(),
                    missing: paths.to_vec(),
                },
                PartitionMode::Partial { missing_suffix } => {
                    let mut split = ExistingPathsSplit::default();
                    for path in paths {
                        if path.ends_with(missing_suffix) {
                            split.missing.push(path.clone());
                        } else {
                            split.existing.push(path.clone());
                        }
                    }
                    split
                }
                PartitionMode::SlowTimeout(sleep_dur) => {
                    check_paths_with_timeout(paths, timeout, move |p| {
                        thread::sleep(sleep_dur);
                        ExistingPathsSplit {
                            existing: Vec::new(),
                            missing: p.to_vec(),
                        }
                    })
                }
            }
        }

        fn write_files(&self, paths: &[String]) -> Result<(), String> {
            self.file_writes.lock().unwrap().push(paths.to_vec());
            Ok(())
        }
    }

    fn wait_result(worker: &RestoreWorker, timeout: Duration) -> Option<RestoreResult> {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if let Some(res) = worker.try_recv() {
                return Some(res);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn stale_generation_skips_clipboard_write_and_drops_job() {
        let generation = Arc::new(AtomicU64::new(1));
        let writes = Arc::new(AtomicUsize::new(0));
        let wakes = Arc::new(AtomicUsize::new(0));
        let backend = FakeBackend {
            decode_delay: Duration::from_millis(80),
            image_writes: Arc::clone(&writes),
            file_writes: Arc::new(Mutex::new(Vec::new())),
            partition_mode: PartitionMode::AllMissing,
        };
        let wake_counter = Arc::clone(&wakes);
        let worker = RestoreWorker::with_backend(backend, Arc::clone(&generation), move || {
            wake_counter.fetch_add(1, Ordering::AcqRel);
        });

        worker.submit(RestoreJob {
            generation: 1,
            entry_id: 10,
            auto_paste: true,
            payload: RestorePayload::Image {
                path: PathBuf::from("big.png"),
            },
        });
        // 解码进行中时递增代次（例如用户按 Esc 或点了文本条目）。
        thread::sleep(Duration::from_millis(20));
        generation.store(2, Ordering::Release);

        // 等待超过 decode_delay，确认既未写入剪贴板也未回传结果。
        assert!(wait_result(&worker, Duration::from_millis(180)).is_none());
        assert_eq!(writes.load(Ordering::Acquire), 0);
        assert_eq!(wakes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn files_partial_missing_writes_existing_and_returns_info_notice() {
        let generation = Arc::new(AtomicU64::new(5));
        let file_writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeBackend {
            decode_delay: Duration::ZERO,
            image_writes: Arc::new(AtomicUsize::new(0)),
            file_writes: Arc::clone(&file_writes),
            partition_mode: PartitionMode::Partial {
                missing_suffix: ".gone",
            },
        };
        let worker = RestoreWorker::with_backend(backend, Arc::clone(&generation), || {});

        worker.submit(RestoreJob {
            generation: 5,
            entry_id: 42,
            auto_paste: false,
            payload: RestorePayload::Files {
                entry_id: 42,
                inline_content: Some("C:\\a.txt\nC:\\b.gone\nC:\\c.txt".to_owned()),
            },
        });

        let result = wait_result(&worker, Duration::from_secs(2)).expect("应收到结果");
        assert_eq!(result.generation, 5);
        assert_eq!(result.entry_id, 42);
        assert!(!result.auto_paste);
        assert_eq!(
            result.outcome,
            RestoreOutcome::Ok {
                info_notice: Some("已复制 2 项，跳过 1 个不存在的路径".to_owned()),
            }
        );
        let written = file_writes.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0], vec!["C:\\a.txt", "C:\\c.txt"]);
    }

    #[test]
    fn files_all_missing_returns_error_without_writing_clipboard() {
        let generation = Arc::new(AtomicU64::new(6));
        let file_writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeBackend {
            decode_delay: Duration::ZERO,
            image_writes: Arc::new(AtomicUsize::new(0)),
            file_writes: Arc::clone(&file_writes),
            partition_mode: PartitionMode::AllMissing,
        };
        let worker = RestoreWorker::with_backend(backend, Arc::clone(&generation), || {});

        worker.submit(RestoreJob {
            generation: 6,
            entry_id: 43,
            auto_paste: true,
            payload: RestorePayload::Files {
                entry_id: 43,
                inline_content: Some("C:\\missing1.txt\nC:\\missing2.txt".to_owned()),
            },
        });

        let result = wait_result(&worker, Duration::from_secs(2)).expect("应收到结果");
        assert_eq!(
            result.outcome,
            RestoreOutcome::Err("原文件或文件夹已不存在，剪贴板未更改".to_owned())
        );
        assert!(file_writes.lock().unwrap().is_empty());
    }

    #[test]
    fn files_timeout_falls_back_to_all_parsed_paths() {
        let generation = Arc::new(AtomicU64::new(7));
        let file_writes = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeBackend {
            decode_delay: Duration::ZERO,
            image_writes: Arc::new(AtomicUsize::new(0)),
            file_writes: Arc::clone(&file_writes),
            partition_mode: PartitionMode::SlowTimeout(Duration::from_millis(500)),
        };
        let worker = RestoreWorker::with_backend(backend, Arc::clone(&generation), || {});

        worker.submit(RestoreJob {
            generation: 7,
            entry_id: 44,
            auto_paste: true,
            payload: RestorePayload::Files {
                entry_id: 44,
                inline_content: Some("\\\\slow-share\\a.txt\n\\\\slow-share\\b.txt".to_owned()),
            },
        });

        let result = wait_result(&worker, Duration::from_secs(2)).expect("应收到结果");
        assert_eq!(result.outcome, RestoreOutcome::Ok { info_notice: None });
        let written = file_writes.lock().unwrap();
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0],
            vec!["\\\\slow-share\\a.txt", "\\\\slow-share\\b.txt"]
        );
    }
}
