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

use pyclip_core::{ClipboardMonitor, Db, HistoryEntry, HistoryFilter, TextCapture};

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
    FavoriteToggled {
        id: i64,
        result: Result<bool, String>,
    },
    Deleted {
        id: i64,
        result: Result<(), String>,
    },
    Captured(TextCapture),
}

/// 一次打开的数据库会话；Drop 时停止监听并等待查询线程退出。
pub struct DbSession {
    request_tx: Option<Sender<DbRequest>>,
    event_rx: Receiver<AppEvent>,
    worker: Option<JoinHandle<()>>,
    monitor: Option<ClipboardMonitor>,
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
        let db = Arc::new(Mutex::new(db));

        let (request_tx, request_rx) = channel::<DbRequest>();
        let (event_tx, event_rx) = channel::<AppEvent>();

        let worker_db = Arc::clone(&db);
        let worker_events = event_tx.clone();
        let worker_ctx = ctx.clone();
        let worker = thread::Builder::new()
            .name("pyclip-db-queries".to_owned())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    let event = handle_request(&worker_db, request);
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
        let mut monitor = ClipboardMonitor::new(monitor_db, MONITOR_INTERVAL);
        if let Err(err) = monitor.start_with_handler(move |capture| {
            let _ = monitor_events.send(AppEvent::Captured(capture));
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
        })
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
}

impl Drop for DbSession {
    fn drop(&mut self) {
        if let Some(mut monitor) = self.monitor.take() {
            monitor.stop();
        }
        // 先关闭请求通道，让查询线程退出循环，再等待其结束。
        self.request_tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 在查询线程内执行一次请求。
fn handle_request(db: &Arc<Mutex<Db>>, request: DbRequest) -> AppEvent {
    let guard = match db.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };

    match request {
        DbRequest::LoadFirst {
            generation,
            filter,
            query,
        } => AppEvent::FirstPage {
            generation,
            result: guard
                .get_history(filter, query.as_deref(), PAGE_SIZE, 0)
                .map_err(|err| err.to_string()),
        },
        DbRequest::LoadMore {
            generation,
            filter,
            query,
            offset,
        } => AppEvent::MorePage {
            generation,
            offset,
            result: guard
                .get_history(filter, query.as_deref(), PAGE_SIZE, offset as i64)
                .map_err(|err| err.to_string()),
        },
        DbRequest::ToggleFavorite { id } => AppEvent::FavoriteToggled {
            id,
            result: guard
                .toggle_favorite(id)
                .and_then(|()| guard.get_by_id(id))
                .map(|entry| entry.map(|entry| entry.is_favorite).unwrap_or(false))
                .map_err(|err| err.to_string()),
        },
        DbRequest::Delete { id } => AppEvent::Deleted {
            id,
            result: guard.delete_entry(id).map_err(|err| err.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{AppEvent, DbRequest, handle_request};
    use pyclip_core::{Db, HistoryFilter};
    use std::sync::{Arc, Mutex};

    fn temp_db() -> (tempfile::TempDir, Arc<Mutex<Db>>) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let db = Db::open(dir.path().join("clipboard.db")).expect("打开数据库失败");
        (dir, Arc::new(Mutex::new(db)))
    }

    fn seed(db: &Arc<Mutex<Db>>, text: &str, hash: &str) -> i64 {
        db.lock()
            .unwrap()
            .add_entry("TEXT", text, hash, Some(text), None)
            .unwrap()
    }

    #[test]
    fn first_page_reads_seeded_rows() {
        let (_dir, db) = temp_db();
        seed(&db, "one", "h1");
        seed(&db, "two", "h2");
        seed(&db, "three", "h3");

        let event = handle_request(
            &db,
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
    fn toggle_and_delete_round_trip() {
        let (_dir, db) = temp_db();
        let id = seed(&db, "hello", "h1");

        let toggled = handle_request(&db, DbRequest::ToggleFavorite { id });
        match toggled {
            AppEvent::FavoriteToggled { id: got, result } => {
                assert_eq!(got, id);
                assert!(result.expect("切换成功"));
            }
            other => panic!("期望 FavoriteToggled，实际 {other:?}"),
        }

        let deleted = handle_request(&db, DbRequest::Delete { id });
        match deleted {
            AppEvent::Deleted { result, .. } => result.expect("删除成功"),
            other => panic!("期望 Deleted，实际 {other:?}"),
        }
        assert!(db.lock().unwrap().get_by_id(id).unwrap().is_none());
    }
}
