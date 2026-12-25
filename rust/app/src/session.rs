//! 数据库会话：后台查询线程 + 剪贴板监听。
//!
//! 线程模型：
//! - UI 线程通过 `Sender<DbRequest>` 提交查询/变更；
//! - 查询线程持 `Arc<Mutex<Db>>` 执行，结果经 `Sender<AppEvent>` 回传，并调用
//!   `egui::Context::request_repaint()` 唤醒 UI；
//! - `ClipboardMonitor` 在独立线程写入数据库，捕获结果同样经事件通道回传，
//!   回调线程不直接触碰任何 UI 对象。

use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pyclip_core::{
    CaptureEvent, ClipboardMonitor, Db, FUZZY_RESULT_LIMIT, HistoryEntry, HistoryFilter,
    ImageStore, MIN_FUZZY_QUERY_CHARS, run_one_shot_cleanup, score_fuzzy_candidates,
};

use crate::list::PAGE_SIZE;

/// 默认剪贴板轮询间隔。
const MONITOR_INTERVAL: Duration = Duration::from_millis(200);

/// UI 发给查询线程的请求。
#[derive(Debug, Clone)]
pub enum DbRequest {
    LoadFirst {
        generation: u64,
        filter: HistoryFilter,
        query: Option<String>,
    },
    LoadMore {
        generation: u64,
        filter: HistoryFilter,
        query: Option<String>,
        offset: usize,
    },
    /// 首屏 SQL 结果过少时的模糊兜底（仅第一页）。
    FuzzyFallback {
        generation: u64,
        filter: HistoryFilter,
        query: String,
    },
    ToggleFavorite {
        id: i64,
    },
    Delete {
        id: i64,
    },
}

/// 查询线程 / 监听线程发回 UI 的事件。
#[derive(Debug)]
pub enum AppEvent {
    FirstPage {
        generation: u64,
        result: Result<Vec<HistoryEntry>, String>,
    },
    MorePage {
        generation: u64,
        offset: usize,
        result: Result<Vec<HistoryEntry>, String>,
    },
    /// 模糊兜底结果；`generation` 用于丢弃过期响应。
    FuzzyResults {
        generation: u64,
        result: Result<Vec<HistoryEntry>, String>,
    },
    FavoriteToggled {
        id: i64,
        result: Result<bool, String>,
    },
    Deleted {
        id: i64,
        result: Result<(), String>,
    },
    Captured(CaptureEvent),
}

/// 一次打开的数据库会话；Drop 时停止监听并等待查询线程退出。
pub struct DbSession {
    request_tx: Option<Sender<DbRequest>>,
    event_rx: Receiver<AppEvent>,
    worker: Option<JoinHandle<()>>,
    monitor: Option<ClipboardMonitor>,
    images: ImageStore,
    /// 与查询线程共享的连接句柄，退出时用于 WAL checkpoint。
    db: Arc<Mutex<Db>>,
    /// 是否已完成清理，避免 Drop 重复执行。
    shutdown_done: bool,
}

impl DbSession {
    /// 打开数据库并启动查询线程与剪贴板监听。
    pub fn open(path: &Path, ctx: &egui::Context) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("无法创建数据库目录 {}: {err}", parent.display()))?;
            }
        }

        let db = Db::open(path).map_err(|err| err.to_string())?;
        // 图片目录从数据库路径派生；一次性孤儿清理失败只记录日志，不阻塞启动。
        let images = ImageStore::from_db_path(path);
        match run_one_shot_cleanup(&db, &images) {
            Ok(report) if !report.skipped => println!(
                "[image] 一次性清理完成：删除 {} 个孤儿文件",
                report.orphans_removed
            ),
            Ok(_) => {}
            Err(err) => eprintln!("[image] 一次性清理失败（下次启动重试）: {err}"),
        }
        let db = Arc::new(Mutex::new(db));
        let session_db = Arc::clone(&db);

        let (request_tx, request_rx) = channel::<DbRequest>();
        let (event_tx, event_rx) = channel::<AppEvent>();

        let worker_db = Arc::clone(&db);
        let worker_images = images.clone();
        let worker_events = event_tx.clone();
        let worker_ctx = ctx.clone();
        let worker = thread::Builder::new()
            .name("pyclip-db-queries".to_owned())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    let event = handle_request(&worker_db, &worker_images, request);
                    if worker_events.send(event).is_err() {
                        break;
                    }
                    worker_ctx.request_repaint();
                }
            })
            .map_err(|err| format!("无法启动数据库查询线程: {err}"))?;

        let monitor_db = Arc::clone(&db);
        let monitor_events = event_tx.clone();
        let monitor_ctx = ctx.clone();
        let mut monitor =
            ClipboardMonitor::new(monitor_db, MONITOR_INTERVAL).with_images(images.clone());
        if let Err(err) = monitor.start_with_events(move |event| {
            let _ = monitor_events.send(AppEvent::Captured(event));
            monitor_ctx.request_repaint();
        }) {
            drop(request_tx);
            let _ = worker.join();
            return Err(format!("无法启动剪贴板监听: {err}"));
        }

        Ok(Self {
            request_tx: Some(request_tx),
            event_rx,
            worker: Some(worker),
            monitor: Some(monitor),
            images,
            db: session_db,
            shutdown_done: false,
        })
    }

    /// 图片目录（供 GUI 回贴时校验与读取原图）。
    pub fn image_store(&self) -> &ImageStore {
        &self.images
    }

    /// 提交一个请求；会话关闭后返回错误。
    pub fn send(&self, request: DbRequest) -> Result<(), String> {
        self.request_tx
            .as_ref()
            .ok_or_else(|| "数据库会话已关闭".to_owned())?
            .send(request)
            .map_err(|_| "数据库查询线程已退出".to_owned())
    }

    /// 非阻塞取出一个事件。
    pub fn try_recv(&self) -> Option<AppEvent> {
        self.event_rx.try_recv().ok()
    }

    /// 停止剪贴板监听线程（幂等）。
    pub fn stop_monitor(&mut self) {
        if let Some(mut monitor) = self.monitor.take() {
            monitor.stop();
            println!("[monitor] 已停止剪贴板监听");
        }
    }

    /// 关闭查询线程并等待其退出（幂等）。
    pub fn close(&mut self) {
        self.request_tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
            println!("[db] 数据库查询线程已退出");
        }
    }

    /// 对数据库执行 WAL checkpoint（所有写入者停止后调用）。
    pub fn checkpoint(&self) {
        let guard = match self.db.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.checkpoint() {
            Ok(()) => println!("[db] WAL checkpoint 完成"),
            Err(err) => eprintln!("[db] WAL checkpoint 失败: {err}"),
        }
    }

    /// 标记清理已完成，避免 Drop 重复 checkpoint。
    pub fn mark_shutdown_done(&mut self) {
        self.shutdown_done = true;
    }

    /// 按固定顺序清理：停监听 → 关查询线程 → checkpoint。
    pub fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        self.stop_monitor();
        self.close();
        self.checkpoint();
    }
}

impl Drop for DbSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 获取数据库互斥锁（容忍毒化）。
fn lock_db(db: &Arc<Mutex<Db>>) -> std::sync::MutexGuard<'_, Db> {
    match db.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 在查询线程内执行一次请求。
fn handle_request(db: &Arc<Mutex<Db>>, images: &ImageStore, request: DbRequest) -> AppEvent {
    match request {
        DbRequest::FuzzyFallback {
            generation,
            filter,
            query,
        } => {
            let trimmed = query.trim();
            if filter == HistoryFilter::Image || trimmed.chars().count() < MIN_FUZZY_QUERY_CHARS {
                return AppEvent::FuzzyResults {
                    generation,
                    result: Ok(Vec::new()),
                };
            }

            // 仅在取快照时短暂持锁，随后立即释放锁再执行候选扫描评分。
            let snapshot = {
                let guard = lock_db(db);
                guard.fuzzy_candidates_snapshot()
            };
            let result = match snapshot {
                Ok(candidates) => {
                    let ids =
                        score_fuzzy_candidates(&candidates, trimmed, filter, FUZZY_RESULT_LIMIT);
                    if ids.is_empty() {
                        Ok(Vec::new())
                    } else {
                        let guard = lock_db(db);
                        guard
                            .fetch_entries_by_ids(&ids)
                            .map_err(|err| err.to_string())
                    }
                }
                Err(err) => Err(err.to_string()),
            };
            AppEvent::FuzzyResults { generation, result }
        }
        DbRequest::LoadFirst {
            generation,
            filter,
            query,
        } => {
            let guard = lock_db(db);
            AppEvent::FirstPage {
                generation,
                result: guard
                    .get_history(filter, query.as_deref(), PAGE_SIZE, 0)
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::LoadMore {
            generation,
            filter,
            query,
            offset,
        } => {
            let guard = lock_db(db);
            AppEvent::MorePage {
                generation,
                offset,
                result: guard
                    .get_history(filter, query.as_deref(), PAGE_SIZE, offset as i64)
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::ToggleFavorite { id } => {
            let guard = lock_db(db);
            AppEvent::FavoriteToggled {
                id,
                result: guard
                    .toggle_favorite(id)
                    .and_then(|()| guard.get_by_id(id))
                    .map(|entry| entry.map(|entry| entry.is_favorite).unwrap_or(false))
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::Delete { id } => {
            let guard = lock_db(db);
            AppEvent::Deleted {
                id,
                result: (|| {
                    let entry = guard.get_by_id(id).map_err(|err| err.to_string())?;
                    if let Some(entry) = entry {
                        if entry.data_type == "IMAGE" {
                            // 与 Electron 一致：先删原图与缩略图（失败容忍），再删 DB 行。
                            images.remove_entry_files(
                                Some(&entry.content),
                                entry.thumbnail_path.as_deref(),
                            );
                        }
                    }
                    guard.delete_entry(id).map_err(|err| err.to_string())
                })(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppEvent, DbRequest, handle_request};
    use pyclip_core::{Db, HistoryFilter, ImageStore};
    use std::sync::{Arc, Mutex};

    fn temp_db() -> (tempfile::TempDir, Arc<Mutex<Db>>, ImageStore) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("clipboard.db");
        let db = Db::open(&path).expect("打开数据库失败");
        let images = ImageStore::from_db_path(&path);
        (dir, Arc::new(Mutex::new(db)), images)
    }

    fn seed(db: &Arc<Mutex<Db>>, text: &str, hash: &str) -> i64 {
        db.lock()
            .unwrap()
            .add_entry("TEXT", text, hash, Some(text), None)
            .unwrap()
    }

    #[test]
    fn first_page_reads_seeded_rows() {
        let (_dir, db, images) = temp_db();
        seed(&db, "one", "h1");
        seed(&db, "two", "h2");
        seed(&db, "three", "h3");

        let event = handle_request(
            &db,
            &images,
            DbRequest::LoadFirst {
                generation: 7,
                filter: HistoryFilter::All,
                query: None,
            },
        );

        match event {
            AppEvent::FirstPage { generation, result } => {
                assert_eq!(generation, 7);
                assert_eq!(result.expect("查询成功").len(), 3);
            }
            other => panic!("期望 FirstPage，实际 {other:?}"),
        }
    }

    #[test]
    fn fuzzy_fallback_returns_typo_matches() {
        let (_dir, db, images) = temp_db();
        let id = seed(&db, "welcome to the app", "h-welcome");

        let event = handle_request(
            &db,
            &images,
            DbRequest::FuzzyFallback {
                generation: 3,
                filter: HistoryFilter::All,
                query: "welocme".to_owned(),
            },
        );
        match event {
            AppEvent::FuzzyResults { generation, result } => {
                assert_eq!(generation, 3);
                let entries = result.expect("模糊查询成功");
                assert!(entries.iter().any(|entry| entry.id == id));
            }
            other => panic!("期望 FuzzyResults，实际 {other:?}"),
        }
    }

    #[test]
    fn fuzzy_fallback_short_query_and_image_filter_skip_db_lock() {
        let (_dir, db, images) = temp_db();
        seed(&db, "welcome to the app", "h-welcome");

        // 持锁期间，过短查询与 IMAGE 筛选应直接返回空列表，不会阻塞等待 Mutex<Db>。
        let _held = db.lock().unwrap();

        let short = handle_request(
            &db,
            &images,
            DbRequest::FuzzyFallback {
                generation: 4,
                filter: HistoryFilter::All,
                query: "abc".to_owned(),
            },
        );
        match short {
            AppEvent::FuzzyResults { generation, result } => {
                assert_eq!(generation, 4);
                assert!(result.expect("短查询成功").is_empty());
            }
            other => panic!("期望 FuzzyResults，实际 {other:?}"),
        }

        let image = handle_request(
            &db,
            &images,
            DbRequest::FuzzyFallback {
                generation: 5,
                filter: HistoryFilter::Image,
                query: "welocme".to_owned(),
            },
        );
        match image {
            AppEvent::FuzzyResults { generation, result } => {
                assert_eq!(generation, 5);
                assert!(result.expect("图片筛选成功").is_empty());
            }
            other => panic!("期望 FuzzyResults，实际 {other:?}"),
        }
    }

    #[test]
    fn toggle_and_delete_round_trip() {
        let (_dir, db, images) = temp_db();
        let id = seed(&db, "hello", "h1");

        let toggled = handle_request(&db, &images, DbRequest::ToggleFavorite { id });
        match toggled {
            AppEvent::FavoriteToggled { id: got, result } => {
                assert_eq!(got, id);
                assert!(result.expect("切换成功"));
            }
            other => panic!("期望 FavoriteToggled，实际 {other:?}"),
        }

        let deleted = handle_request(&db, &images, DbRequest::Delete { id });
        match deleted {
            AppEvent::Deleted { result, .. } => result.expect("删除成功"),
            other => panic!("期望 Deleted，实际 {other:?}"),
        }
        assert!(db.lock().unwrap().get_by_id(id).unwrap().is_none());
    }

    #[test]
    fn deleting_image_removes_files_and_row() {
        let (_dir, db, images) = temp_db();
        let rgba = vec![255u8; 4 * 4 * 4];
        let capture = pyclip_core::image::process_image(&db.lock().unwrap(), &images, 4, 4, &rgba)
            .expect("图片处理应成功");
        let content = capture.content.clone();
        let thumbnail = capture.thumbnail_path.clone().unwrap();
        assert!(std::path::Path::new(&content).exists());
        assert!(std::path::Path::new(&thumbnail).exists());

        let event = handle_request(&db, &images, DbRequest::Delete { id: capture.id });
        match event {
            AppEvent::Deleted { result, .. } => result.expect("删除成功"),
            other => panic!("期望 Deleted，实际 {other:?}"),
        }
        assert!(!std::path::Path::new(&content).exists(), "原图应删除");
        assert!(!std::path::Path::new(&thumbnail).exists(), "缩略图应删除");
        assert!(db.lock().unwrap().get_by_id(capture.id).unwrap().is_none());
    }
}
