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
    CaptureEvent, ClearMode, ClipGroup, ClipboardMonitor, Db, FUZZY_RESULT_LIMIT,
    HistoryEntrySummary, HistoryFilter, ImageStore, MIN_FUZZY_QUERY_CHARS, PrivacyConfig,
    PruneReport, RetentionPolicy, StorageStats, run_one_shot_cleanup, score_fuzzy_candidates,
};

use crate::list::PAGE_SIZE;

/// 默认剪贴板轮询间隔。
const MONITOR_INTERVAL: Duration = Duration::from_millis(200);

/// `app_settings` 表中隐私配置（JSON）的设置键。
pub const PRIVACY_SETTING_KEY: &str = "privacy.config";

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
    /// 编辑已有条目的内容（仅 TEXT）与/或备注（任意类型）。
    UpdateEntry {
        id: i64,
        content: Option<String>,
        note: Option<String>,
        copy_after_save: bool,
    },
    /// 读取持久化保留策略与实时存储统计。
    LoadRetentionState,
    /// 保存保留策略并在后台立即执行一次清理，返回清理结果与最新统计。
    SaveRetentionPolicy {
        policy: RetentionPolicy,
    },
    /// 按分级模式批量清空历史，返回删除条数与最新统计。
    BulkClear {
        mode: ClearMode,
    },
    /// 按需读取单条记录的完整文本/文件路径内容（供 300 ms 悬停预览使用）。
    FetchHoverContent {
        id: i64,
    },
    /// 读取全部自定义分组。
    LoadGroups,
    /// 新建自定义分组。
    CreateGroup {
        name: String,
    },
    /// 重命名自定义分组。
    RenameGroup {
        id: i64,
        name: String,
    },
    /// 删除自定义分组（保留组内条目，仅置空 `group_id`）。
    DeleteGroup {
        id: i64,
    },
    /// 设置或清空单条记录的自定义分组归属。
    SetEntryGroup {
        id: i64,
        group_id: Option<i64>,
    },
}

/// 查询线程 / 监听线程发回 UI 的事件。
#[derive(Debug)]
pub enum AppEvent {
    FirstPage {
        generation: u64,
        result: Result<Vec<HistoryEntrySummary>, String>,
    },
    MorePage {
        generation: u64,
        offset: usize,
        result: Result<Vec<HistoryEntrySummary>, String>,
    },
    /// 模糊兜底结果；`generation` 用于丢弃过期响应。
    FuzzyResults {
        generation: u64,
        result: Result<Vec<HistoryEntrySummary>, String>,
    },
    FavoriteToggled {
        id: i64,
        result: Result<bool, String>,
    },
    Deleted {
        id: i64,
        result: Result<(), String>,
    },
    EntryUpdated {
        id: i64,
        copy_after_save: bool,
        result: Result<HistoryEntrySummary, String>,
    },
    RetentionStateLoaded {
        result: Result<(RetentionPolicy, StorageStats), String>,
    },
    RetentionPolicySaved {
        result: Result<(RetentionPolicy, PruneReport, StorageStats), String>,
    },
    BulkCleared {
        mode: ClearMode,
        result: Result<(usize, StorageStats), String>,
    },
    HoverContentLoaded {
        id: i64,
        result: Result<Option<String>, String>,
    },
    GroupsLoaded {
        result: Result<Vec<ClipGroup>, String>,
    },
    GroupCreated {
        result: Result<ClipGroup, String>,
    },
    GroupRenamed {
        id: i64,
        result: Result<ClipGroup, String>,
    },
    GroupDeleted {
        id: i64,
        result: Result<(), String>,
    },
    EntryGroupUpdated {
        id: i64,
        result: Result<HistoryEntrySummary, String>,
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
    /// 当前生效的隐私配置（与监听器、数据库保持一致）。
    privacy: PrivacyConfig,
    /// 与查询线程共享的连接句柄，退出时用于 WAL checkpoint。
    db: Arc<Mutex<Db>>,
    /// 是否已完成清理，避免 Drop 重复执行。
    shutdown_done: bool,
}

impl DbSession {
    /// 打开数据库并启动查询线程与剪贴板监听；隐私配置从数据库 `app_settings` 恢复。
    pub fn open(path: &Path, ctx: &egui::Context) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("无法创建数据库目录 {}: {err}", parent.display()))?;
            }
        }

        let db = Db::open(path).map_err(|err| err.to_string())?;
        let privacy = load_privacy_config(&db);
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
                // 启动自动保留策略清理与旧库行数/字符数回填放在后台工作线程首步执行：
                // 既不阻塞 UI 线程，又能保证首屏 LoadFirst 读到已清理且带统计列的数据。
                run_startup_prune(&worker_db, &worker_images);
                run_startup_backfill_metrics(&worker_db);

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
        let mut monitor = ClipboardMonitor::new(monitor_db, MONITOR_INTERVAL)
            .with_images(images.clone())
            .with_privacy_config(privacy.clone());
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
            privacy,
            db: session_db,
            shutdown_done: false,
        })
    }

    /// 当前生效的隐私配置。
    pub fn privacy_config(&self) -> &PrivacyConfig {
        &self.privacy
    }

    /// 图片目录（供 GUI 回贴时校验与读取原图）。
    pub fn image_store(&self) -> &ImageStore {
        &self.images
    }

    /// 共享数据库连接句柄（供后台回贴工作线程按需读取单条内容）。
    pub fn db_handle(&self) -> Arc<Mutex<Db>> {
        Arc::clone(&self.db)
    }

    /// 同步读取单条记录的完整 `content`（单行主键查询，供文本粘贴与编辑器按需加载）。
    pub fn get_entry_content(&self, id: i64) -> Result<Option<String>, String> {
        lock_db(&self.db)
            .get_entry_content(id)
            .map_err(|err| err.to_string())
    }

    /// 同步按需读取单条记录的 `(html_content, rtf_content)`（仅在粘贴/复制富文本条目时调用）。
    pub fn get_rich_formats(&self, id: i64) -> Result<(Option<String>, Option<String>), String> {
        lock_db(&self.db)
            .get_rich_formats(id)
            .map_err(|err| err.to_string())
    }

    /// 同步读取单个应用设置项（单行查询，供启动时恢复快捷键等轻量配置）。
    pub fn get_app_setting(&self, key: &str) -> Result<Option<String>, String> {
        lock_db(&self.db)
            .get_app_setting(key)
            .map_err(|err| err.to_string())
    }

    /// 同步写入（`Some`）或删除（`None`）单个应用设置项。
    pub fn set_app_setting(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        lock_db(&self.db)
            .set_app_setting(key, value)
            .map_err(|err| err.to_string())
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

    /// 设置剪贴板监听的暂停状态（线程安全）。
    pub fn set_paused(&self, paused: bool) {
        if let Some(monitor) = &self.monitor {
            monitor.set_paused(paused);
        }
    }

    /// 热更新剪贴板监听器的隐私配置（线程安全，无需重启监听线程）。
    pub fn update_privacy_config(&self, config: PrivacyConfig) {
        if let Some(monitor) = &self.monitor {
            monitor.update_privacy_config(config);
        }
    }

    /// 持久化隐私配置到 `app_settings` 并立即热更新监听器。
    pub fn save_privacy_config(&mut self, config: PrivacyConfig) -> Result<(), String> {
        self.set_app_setting(PRIVACY_SETTING_KEY, Some(&config.to_json()))?;
        self.update_privacy_config(config.clone());
        self.privacy = config;
        Ok(())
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

/// 从 `app_settings` 读取隐私配置；缺失或损坏时回退默认值（默认过滤隐私格式）。
fn load_privacy_config(db: &Db) -> PrivacyConfig {
    match db.get_app_setting(PRIVACY_SETTING_KEY) {
        Ok(Some(raw)) => PrivacyConfig::from_json(&raw).unwrap_or_else(|err| {
            eprintln!("[privacy] 隐私配置解析失败，已回退默认值: {err}");
            PrivacyConfig::default()
        }),
        Ok(None) => PrivacyConfig::default(),
        Err(err) => {
            eprintln!("[privacy] 读取隐私配置失败，已回退默认值: {err}");
            PrivacyConfig::default()
        }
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
                            .fetch_entry_summaries_by_ids(&ids)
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
                    .get_history_summaries(filter, query.as_deref(), PAGE_SIZE, 0)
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
                    .get_history_summaries(filter, query.as_deref(), PAGE_SIZE, offset as i64)
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::ToggleFavorite { id } => {
            let guard = lock_db(db);
            AppEvent::FavoriteToggled {
                id,
                result: guard
                    .toggle_favorite(id)
                    .and_then(|()| guard.get_entry_summary_by_id(id))
                    .map(|entry| entry.map(|entry| entry.is_favorite).unwrap_or(false))
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::Delete { id } => {
            let image_to_remove = {
                let guard = lock_db(db);
                match guard.get_entry_summary_by_id(id) {
                    Ok(Some(entry)) if entry.data_type == "IMAGE" => {
                        let pair = (entry.image_path, entry.thumbnail_path);
                        match guard.delete_entry(id) {
                            Ok(()) => Ok(Some(pair)),
                            Err(err) => Err(err.to_string()),
                        }
                    }
                    Ok(_) => guard
                        .delete_entry(id)
                        .map(|()| None)
                        .map_err(|err| err.to_string()),
                    Err(err) => Err(err.to_string()),
                }
            };
            let result = match image_to_remove {
                Ok(Some((orig, thumb))) => {
                    images.remove_entry_files(orig.as_deref(), thumb.as_deref());
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(err) => Err(err),
            };
            AppEvent::Deleted { id, result }
        }
        DbRequest::UpdateEntry {
            id,
            content,
            note,
            copy_after_save,
        } => {
            let guard = lock_db(db);
            AppEvent::EntryUpdated {
                id,
                copy_after_save,
                result: guard
                    .update_entry(id, content.as_deref(), note.as_deref())
                    .map(|entry| HistoryEntrySummary::from_entry(&entry))
                    .map_err(|err| err.to_string()),
            }
        }
        DbRequest::LoadRetentionState => {
            let guard = lock_db(db);
            AppEvent::RetentionStateLoaded {
                result: (|| {
                    let policy = guard
                        .get_retention_policy()
                        .map_err(|err| err.to_string())?;
                    let stats = guard.storage_stats(images).map_err(|err| err.to_string())?;
                    Ok((policy, stats))
                })(),
            }
        }
        DbRequest::SaveRetentionPolicy { policy } => {
            let step = {
                let guard = lock_db(db);
                (|| {
                    guard
                        .set_retention_policy(policy)
                        .map_err(|err| err.to_string())?;
                    let (report, pruned_images) = guard
                        .prune_history_with_policy_db_only(images, policy)
                        .map_err(|err| err.to_string())?;
                    let saved = guard
                        .get_retention_policy()
                        .map_err(|err| err.to_string())?;
                    Ok((saved, report, pruned_images))
                })()
            };
            let result = step.and_then(|(saved, report, pruned_images)| {
                for (orig, thumb) in &pruned_images {
                    images.remove_entry_files(orig.as_deref(), thumb.as_deref());
                }
                let guard = lock_db(db);
                let stats = guard.storage_stats(images).map_err(|err| err.to_string())?;
                Ok((saved, report, stats))
            });
            AppEvent::RetentionPolicySaved { result }
        }
        DbRequest::BulkClear { mode } => {
            let guard = lock_db(db);
            AppEvent::BulkCleared {
                mode,
                result: (|| {
                    let removed = guard
                        .clear_history(images, mode)
                        .map_err(|err| err.to_string())?;
                    let stats = guard.storage_stats(images).map_err(|err| err.to_string())?;
                    Ok((removed, stats))
                })(),
            }
        }
        DbRequest::FetchHoverContent { id } => {
            let guard = lock_db(db);
            AppEvent::HoverContentLoaded {
                id,
                result: guard.get_entry_content(id).map_err(|err| err.to_string()),
            }
        }
        DbRequest::LoadGroups => {
            let guard = lock_db(db);
            AppEvent::GroupsLoaded {
                result: guard.list_groups().map_err(|err| err.to_string()),
            }
        }
        DbRequest::CreateGroup { name } => {
            let guard = lock_db(db);
            AppEvent::GroupCreated {
                result: guard.create_group(&name).map_err(|err| err.to_string()),
            }
        }
        DbRequest::RenameGroup { id, name } => {
            let guard = lock_db(db);
            AppEvent::GroupRenamed {
                id,
                result: guard.rename_group(id, &name).map_err(|err| err.to_string()),
            }
        }
        DbRequest::DeleteGroup { id } => {
            let guard = lock_db(db);
            AppEvent::GroupDeleted {
                id,
                result: guard.delete_group(id).map_err(|err| err.to_string()),
            }
        }
        DbRequest::SetEntryGroup { id, group_id } => {
            let guard = lock_db(db);
            AppEvent::EntryGroupUpdated {
                id,
                result: guard
                    .set_entry_group(id, group_id)
                    .map_err(|err| err.to_string()),
            }
        }
    }
}

/// 启动时在后台工作线程执行保留策略清理：数据库删行后先释放 `Mutex<Db>`，再在锁外删图片文件。
fn run_startup_prune(db: &Arc<Mutex<Db>>, images: &ImageStore) {
    let outcome = {
        let guard = lock_db(db);
        guard.prune_history_db_only(images)
    };
    match outcome {
        Ok((report, pruned_images)) => {
            for (orig, thumb) in &pruned_images {
                images.remove_entry_files(orig.as_deref(), thumb.as_deref());
            }
            if report.removed > 0 {
                println!(
                    "[retention] 启动清理完成：删除 {} 条非收藏记录（含 {} 条图片）",
                    report.removed, report.images_removed
                );
            }
        }
        Err(err) => eprintln!("[retention] 启动清理失败（已忽略）: {err}"),
    }
}

/// 启动时在后台工作线程幂等回填旧库缺失的 `line_count` / `char_count`（失败仅记日志）。
fn run_startup_backfill_metrics(db: &Arc<Mutex<Db>>) {
    let outcome = {
        let guard = lock_db(db);
        guard.backfill_text_metrics()
    };
    match outcome {
        Ok(updated) if updated > 0 => {
            println!("[db] 已回填 {updated} 条历史记录的行数与字符数元数据");
        }
        Ok(_) => {}
        Err(err) => eprintln!("[db] 行数/字符数回填失败（已忽略）: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{AppEvent, DbRequest, DbSession, handle_request};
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

    #[test]
    fn clear_non_favorites_request_preserves_favorites_and_cleans_images() {
        let (_dir, db, images) = temp_db();
        let non_fav_text = seed(&db, "temporary snippet", "h-temp");
        let fav_text = seed(&db, "important favorite", "h-fav");
        db.lock().unwrap().toggle_favorite(fav_text).unwrap();

        let non_fav_img = pyclip_core::image::process_image(
            &db.lock().unwrap(),
            &images,
            4,
            4,
            &[11u8; 4 * 4 * 4],
        )
        .unwrap();
        let fav_img = pyclip_core::image::process_image(
            &db.lock().unwrap(),
            &images,
            4,
            4,
            &[22u8; 4 * 4 * 4],
        )
        .unwrap();
        db.lock().unwrap().toggle_favorite(fav_img.id).unwrap();

        let event = handle_request(
            &db,
            &images,
            DbRequest::BulkClear {
                mode: pyclip_core::ClearMode::NonFavorites,
            },
        );
        match event {
            AppEvent::BulkCleared { result, .. } => {
                let (removed, _) = result.expect("批量清空应成功");
                assert_eq!(removed, 2);
            }
            other => panic!("期望 BulkCleared，实际 {other:?}"),
        }

        let guard = db.lock().unwrap();
        assert!(guard.get_by_id(non_fav_text).unwrap().is_none());
        assert!(guard.get_by_id(non_fav_img.id).unwrap().is_none());
        assert!(!std::path::Path::new(&non_fav_img.content).exists());
        assert!(!std::path::Path::new(non_fav_img.thumbnail_path.as_deref().unwrap()).exists());

        assert!(guard.get_by_id(fav_text).unwrap().is_some());
        assert!(guard.get_by_id(fav_img.id).unwrap().is_some());
        assert!(std::path::Path::new(&fav_img.content).exists());
        assert!(std::path::Path::new(fav_img.thumbnail_path.as_deref().unwrap()).exists());
    }

    #[test]
    fn startup_prune_in_open_removes_expired_and_overflow_entries() {
        use super::DbSession;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("clipboard.db");
        let images = ImageStore::from_db_path(&path);

        let (old_img_content, old_img_thumb, fav_img_content, fav_img_thumb, old_fav_id) = {
            let db = Db::open(&path).expect("打开数据库失败");
            let old_img =
                pyclip_core::image::process_image(&db, &images, 4, 4, &[33u8; 4 * 4 * 4]).unwrap();
            let fav_img =
                pyclip_core::image::process_image(&db, &images, 4, 4, &[44u8; 4 * 4 * 4]).unwrap();
            db.toggle_favorite(fav_img.id).unwrap();
            let old_fav_id = db
                .add_entry(
                    "TEXT",
                    "old favorite",
                    "h-old-fav",
                    Some("old favorite"),
                    None,
                )
                .unwrap();
            db.toggle_favorite(old_fav_id).unwrap();

            // 用独立 SQLite 连接构造过期时间戳和超限历史（505 条近期非收藏 + 1 条过期非收藏文本）。
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE clipboard_history SET timestamp = '2020-01-01 00:00:00' WHERE id IN (?, ?, ?)",
                rusqlite::params![old_img.id, fav_img.id, old_fav_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO clipboard_history (timestamp, data_type, content, content_hash, is_favorite)
                 VALUES ('2020-01-01 00:00:00', 'TEXT', 'expired text', 'h-expired-text', 0)",
                [],
            )
            .unwrap();
            for i in 0..505 {
                conn.execute(
                    "INSERT INTO clipboard_history (data_type, content, content_hash, is_favorite)
                     VALUES ('TEXT', ?, ?, 0)",
                    rusqlite::params![format!("recent {i}"), format!("h-recent-{i}")],
                )
                .unwrap();
            }

            (
                old_img.content,
                old_img.thumbnail_path.unwrap(),
                fav_img.content,
                fav_img.thumbnail_path.unwrap(),
                old_fav_id,
            )
        };

        let ctx = egui::Context::default();
        let mut session = DbSession::open(&path, &ctx).expect("打开会话失败");
        // 发送一次首屏请求，等待后台线程完成启动清理并处理完该请求。
        session
            .send(DbRequest::LoadFirst {
                generation: 1,
                filter: HistoryFilter::All,
                query: None,
            })
            .expect("发送请求失败");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_first_page = false;
        while Instant::now() < deadline {
            if let Some(AppEvent::FirstPage {
                generation: 1,
                result,
            }) = session.try_recv()
            {
                result.expect("首屏查询应成功");
                got_first_page = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(got_first_page, "应在超时前收到首屏响应");
        session.shutdown();

        let db = Db::open(&path).expect("重新打开数据库失败");
        assert_eq!(
            db.history_count().unwrap(),
            (pyclip_core::DEFAULT_MAX_HISTORY_ENTRIES + 2) as i64,
            "应保留 500 条非收藏 + 2 条收藏"
        );
        assert!(
            db.get_by_id(old_fav_id).unwrap().is_some(),
            "过期收藏文本应保留"
        );
        assert!(
            !std::path::Path::new(&old_img_content).exists(),
            "过期非收藏原图应删除"
        );
        assert!(
            !std::path::Path::new(&old_img_thumb).exists(),
            "过期非收藏缩略图应删除"
        );
        assert!(
            std::path::Path::new(&fav_img_content).exists(),
            "过期收藏原图应保留"
        );
        assert!(
            std::path::Path::new(&fav_img_thumb).exists(),
            "过期收藏缩略图应保留"
        );
    }

    #[test]
    fn update_entry_request_updates_text_and_note_on_worker() {
        let (_dir, db, images) = temp_db();
        let id = seed(&db, "original command", "h-orig-cmd");

        let event = handle_request(
            &db,
            &images,
            DbRequest::UpdateEntry {
                id,
                content: Some("fixed command".to_owned()),
                note: Some("deploy memo".to_owned()),
                copy_after_save: true,
            },
        );
        match event {
            AppEvent::EntryUpdated {
                id: got_id,
                copy_after_save,
                result,
            } => {
                assert_eq!(got_id, id);
                assert!(copy_after_save);
                let entry = result.expect("更新应成功");
                assert_eq!(entry.preview.as_deref(), Some("fixed command"));
                assert_eq!(entry.note.as_deref(), Some("deploy memo"));
                assert_eq!(entry.line_count, Some(1));
                assert_eq!(entry.char_count, Some("fixed command".chars().count()));
                assert_eq!(
                    db.lock().unwrap().get_entry_content(id).unwrap().as_deref(),
                    Some("fixed command")
                );
            }
            other => panic!("期望 EntryUpdated，实际 {other:?}"),
        }
    }

    #[test]
    fn fetch_hover_content_returns_full_content_on_worker() {
        let (_dir, db, images) = temp_db();
        let long_text = "line1\nline2\n".repeat(30);
        let id = seed(&db, &long_text, "h-hover-long");

        let event = handle_request(&db, &images, DbRequest::FetchHoverContent { id });
        match event {
            AppEvent::HoverContentLoaded { id: got_id, result } => {
                assert_eq!(got_id, id);
                assert_eq!(result.expect("读取正文应成功"), Some(long_text));
            }
            other => panic!("期望 HoverContentLoaded，实际 {other:?}"),
        }
    }

    #[test]
    fn startup_backfill_metrics_populates_legacy_null_rows() {
        let (_dir, db, _images) = temp_db();
        let id = {
            let guard = db.lock().unwrap();
            let conn = rusqlite::Connection::open(guard.path()).unwrap();
            conn.execute(
                "INSERT INTO clipboard_history (timestamp, data_type, content, content_hash, preview)
                 VALUES ('2026-12-01 10:00:00', 'TEXT', 'alpha\nbeta', 'h-legacy-bf', 'alpha\nbeta')",
                [],
            )
            .unwrap();
            conn.last_insert_rowid()
        };

        super::run_startup_backfill_metrics(&db);

        let summary = db
            .lock()
            .unwrap()
            .get_entry_summary_by_id(id)
            .unwrap()
            .expect("应存在历史记录");
        assert_eq!(summary.line_count, Some(2));
        assert_eq!(summary.char_count, Some(10));
    }

    #[test]
    fn save_retention_policy_prunes_and_updates_storage_stats() {
        let (_dir, db, images) = temp_db();
        for i in 0..5 {
            seed(&db, &format!("item {i}"), &format!("h-ret-{i}"));
        }
        let fav = seed(&db, "fav item", "h-ret-fav");
        db.lock().unwrap().toggle_favorite(fav).unwrap();

        let loaded = handle_request(&db, &images, DbRequest::LoadRetentionState);
        match loaded {
            AppEvent::RetentionStateLoaded { result } => {
                let (policy, stats) = result.expect("读取配置应成功");
                assert_eq!(policy, pyclip_core::RetentionPolicy::default());
                assert_eq!(stats.total_entries, 6);
                assert_eq!(stats.favorite_entries, 1);
            }
            other => panic!("期望 RetentionStateLoaded，实际 {other:?}"),
        }

        let strict = pyclip_core::RetentionPolicy {
            max_entries: 2,
            max_age_days: 30,
            max_image_storage_mb: 0,
            protect_favorites: true,
        };
        let saved = handle_request(
            &db,
            &images,
            DbRequest::SaveRetentionPolicy { policy: strict },
        );
        match saved {
            AppEvent::RetentionPolicySaved { result } => {
                let (policy, report, stats) = result.expect("保存并清理应成功");
                assert_eq!(policy, strict);
                assert_eq!(report.removed, 3);
                assert_eq!(stats.total_entries, 3);
                assert_eq!(stats.favorite_entries, 1);
            }
            other => panic!("期望 RetentionPolicySaved，实际 {other:?}"),
        }
    }

    #[test]
    fn bulk_clear_request_handles_all_modes_and_returns_stats() {
        let (_dir, db, images) = temp_db();
        let recent = seed(&db, "recent text", "h-bc-rec");
        let fav = seed(&db, "fav text", "h-bc-fav");
        db.lock().unwrap().toggle_favorite(fav).unwrap();

        // 写一条过期非收藏记录。
        {
            let conn = rusqlite::Connection::open(db.lock().unwrap().path()).unwrap();
            conn.execute(
                "INSERT INTO clipboard_history (timestamp, data_type, content, content_hash, is_favorite)
                 VALUES ('2020-01-01 00:00:00', 'TEXT', 'expired', 'h-bc-old', 0)",
                [],
            )
            .unwrap();
        }

        let old_clear = handle_request(
            &db,
            &images,
            DbRequest::BulkClear {
                mode: pyclip_core::ClearMode::OlderThanDays {
                    days: 7,
                    protect_favorites: true,
                },
            },
        );
        match old_clear {
            AppEvent::BulkCleared { result, .. } => {
                let (removed, stats) = result.expect("按天数清空应成功");
                assert_eq!(removed, 1);
                assert_eq!(stats.total_entries, 2);
            }
            other => panic!("期望 BulkCleared，实际 {other:?}"),
        }
        assert!(db.lock().unwrap().get_by_id(recent).unwrap().is_some());

        let all_clear = handle_request(
            &db,
            &images,
            DbRequest::BulkClear {
                mode: pyclip_core::ClearMode::AllIncludingFavorites,
            },
        );
        match all_clear {
            AppEvent::BulkCleared { result, .. } => {
                let (removed, stats) = result.expect("清空全部应成功");
                assert_eq!(removed, 2);
                assert_eq!(stats.total_entries, 0);
                assert_eq!(stats.favorite_entries, 0);
            }
            other => panic!("期望 BulkCleared，实际 {other:?}"),
        }
    }

    #[test]
    fn privacy_config_persists_in_app_settings_and_reloads() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("clipboard.db");
        let ctx = egui::Context::default();

        {
            let mut session = DbSession::open(&path, &ctx).expect("打开会话失败");
            // 默认开启隐私格式过滤并预置常见密码管理器。
            assert!(session.privacy_config().filter_privacy_formats);
            assert!(session.privacy_config().is_process_excluded("KeePass.exe"));

            let mut config = session.privacy_config().clone();
            config.filter_privacy_formats = false;
            assert!(config.add_excluded_process("vault*"));
            session
                .save_privacy_config(config.clone())
                .expect("保存隐私配置应成功");
            assert_eq!(session.privacy_config(), &config);
            session.shutdown();
        }

        // 重新打开后应从 app_settings 恢复，而不是回退默认值。
        let mut session = DbSession::open(&path, &ctx).expect("重新打开会话失败");
        assert!(!session.privacy_config().filter_privacy_formats);
        assert!(session.privacy_config().is_process_excluded("Vault.exe"));
        session.shutdown();
    }

    #[test]
    fn group_crud_membership_and_fuzzy_requests_round_trip() {
        let (_dir, db, images) = temp_db();
        let id_in_group = seed(&db, "welcome sql template", "h-sql");
        let id_outside = seed(&db, "welcome ungrouped text", "h-out");

        let created = handle_request(
            &db,
            &images,
            DbRequest::CreateGroup {
                name: "Work SQL".to_owned(),
            },
        );
        let group = match created {
            AppEvent::GroupCreated { result } => result.expect("创建分组应成功"),
            other => panic!("期望 GroupCreated，实际 {other:?}"),
        };
        assert_eq!(group.name, "Work SQL");

        let renamed = handle_request(
            &db,
            &images,
            DbRequest::RenameGroup {
                id: group.id,
                name: "SQL 模板".to_owned(),
            },
        );
        match renamed {
            AppEvent::GroupRenamed { id, result } => {
                assert_eq!(id, group.id);
                assert_eq!(result.expect("重命名应成功").name, "SQL 模板");
            }
            other => panic!("期望 GroupRenamed，实际 {other:?}"),
        }

        let loaded = handle_request(&db, &images, DbRequest::LoadGroups);
        match loaded {
            AppEvent::GroupsLoaded { result } => {
                let groups = result.expect("加载分组应成功");
                assert_eq!(groups.len(), 1);
                assert_eq!(groups[0].name, "SQL 模板");
            }
            other => panic!("期望 GroupsLoaded，实际 {other:?}"),
        }

        let assigned = handle_request(
            &db,
            &images,
            DbRequest::SetEntryGroup {
                id: id_in_group,
                group_id: Some(group.id),
            },
        );
        match assigned {
            AppEvent::EntryGroupUpdated { id, result } => {
                assert_eq!(id, id_in_group);
                assert_eq!(result.expect("归组应成功").group_id, Some(group.id));
            }
            other => panic!("期望 EntryGroupUpdated，实际 {other:?}"),
        }

        let fuzzy = handle_request(
            &db,
            &images,
            DbRequest::FuzzyFallback {
                generation: 9,
                filter: HistoryFilter::Group(group.id),
                query: "welocme".to_owned(),
            },
        );
        match fuzzy {
            AppEvent::FuzzyResults { generation, result } => {
                assert_eq!(generation, 9);
                let entries = result.expect("分组模糊查询应成功");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].id, id_in_group);
                assert_ne!(entries[0].id, id_outside);
            }
            other => panic!("期望 FuzzyResults，实际 {other:?}"),
        }

        let deleted = handle_request(&db, &images, DbRequest::DeleteGroup { id: group.id });
        match deleted {
            AppEvent::GroupDeleted { id, result } => {
                assert_eq!(id, group.id);
                result.expect("删除分组应成功");
            }
            other => panic!("期望 GroupDeleted，实际 {other:?}"),
        }
        assert_eq!(
            db.lock()
                .unwrap()
                .get_by_id(id_in_group)
                .unwrap()
                .unwrap()
                .group_id,
            None
        );
    }
}
