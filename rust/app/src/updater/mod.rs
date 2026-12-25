//! 应用内自动更新：签名清单校验、GitHub API 兜底、下载校验与 Inno Setup 安装器静默安装。
//!
//! 调度采用后台线程 + 共享状态：UI 线程每帧读取 [`Updater::state`] 渲染横幅，
//! 后台线程更新状态后调用 `egui::Context::request_repaint()` 唤醒界面。

mod download;
mod feed;
mod install;
mod state;
mod types;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// 启动后多久做第一次后台检查更新。
const STARTUP_CHECK_DELAY_SECS: u64 = 8;
/// 调度线程单次最长休眠时长（秒）；短轮询以便及时发现新安排的失败重试。
const SCHEDULER_MAX_SLEEP_SECS: u64 = 60;
/// 刚完成检查后跳过启动检查的时间窗口（秒）。
const STARTUP_CHECK_DEBOUNCE_SECS: u64 = 300;

use download::sha256_file;
use feed::{UpdateEndpoints, embedded_public_key};
pub use install::launch_installer;
use install::{app_data_dir, state_path, updates_dir};
use state::{PersistedUpdateState, cleanup_old_downloads, part_path, unix_now};
use types::current_version;
pub use types::{CheckTrigger, UpdateInfo, UpdateState};

struct Inner {
    updater_state: Mutex<UpdateState>,
    persisted: Mutex<PersistedUpdateState>,
    endpoints: UpdateEndpoints,
    public_key: [u8; 32],
    current_version: String,
    /// `None` 表示纯内存实例（单元测试），不读写磁盘、也不参与调度。
    data_dir: Option<PathBuf>,
    enabled: bool,
}

/// 更新器句柄：克隆代价很低，可在线程间共享。
#[derive(Clone)]
pub struct Updater {
    inner: Arc<Inner>,
}

impl Updater {
    /// 正式运行时实例：读取持久化状态、清理过期下载并启用后台检查。
    pub fn new() -> Self {
        let current_version = current_version().to_owned();
        let (public_key, key_ok) = match embedded_public_key() {
            Ok(key) => (key, true),
            Err(err) => {
                eprintln!("[update] 内置更新公钥无效，自动更新已禁用: {err}");
                ([0u8; 32], false)
            }
        };
        let enabled = key_ok && !env_flag_enabled("PYCLIP_DISABLE_UPDATE");
        let data_dir = app_data_dir();
        let persisted = PersistedUpdateState::load(&state_path(&data_dir));
        let removed = cleanup_old_downloads(&updates_dir(&data_dir), &current_version, None);
        if removed > 0 {
            println!("[update] 已清理 {removed} 个过期更新文件");
        }
        println!(
            "[update] 当前版本 v{current_version}，自动更新{}",
            if enabled { "已启用" } else { "已禁用" }
        );
        Self {
            inner: Arc::new(Inner {
                updater_state: Mutex::new(UpdateState::Idle),
                persisted: Mutex::new(persisted),
                endpoints: resolve_endpoints(),
                public_key,
                current_version,
                data_dir: Some(data_dir),
                enabled,
            }),
        }
    }

    /// 纯内存实例（单元测试/界面构造），不读写磁盘、不发起网络请求。
    #[cfg(test)]
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Inner {
                updater_state: Mutex::new(UpdateState::Idle),
                persisted: Mutex::new(PersistedUpdateState::default()),
                endpoints: UpdateEndpoints::default(),
                public_key: [0u8; 32],
                current_version: current_version().to_owned(),
                data_dir: None,
                enabled: false,
            }),
        }
    }

    /// 当前 UI 状态的快照。
    pub fn state(&self) -> UpdateState {
        lock_state(&self.inner).clone()
    }

    /// 是否启用自动更新（`PYCLIP_DISABLE_UPDATE=1` 可禁用）。
    pub fn is_enabled(&self) -> bool {
        self.inner.enabled
    }

    /// 是否启用后台调度（纯内存实例不调度）。
    pub fn scheduler_enabled(&self) -> bool {
        self.inner.enabled && self.inner.data_dir.is_some()
    }

    pub fn current_version(&self) -> &str {
        &self.inner.current_version
    }

    /// 某版本横幅是否处于 72 小时忽略期。
    pub fn is_dismissed(&self, version: &str) -> bool {
        lock_persisted(&self.inner).is_dismissed(version, unix_now())
    }

    /// 用户点击忽略：隐藏该版本横幅 72 小时。
    pub fn dismiss(&self, version: &str) {
        let now = unix_now();
        self.update_persisted(|persisted| persisted.dismiss(version, now));
    }

    /// 将“已是最新版本”/失败等提示关闭回空闲态。
    pub fn reset_idle(&self) {
        let mut state = lock_state(&self.inner);
        if !state.is_busy() {
            *state = UpdateState::Idle;
        }
    }

    /// 启动后台调度线程：启动 8 秒后自动检查一次，之后每 6 小时周期检查，
    /// 下载失败后 30 分钟自动重试一次。纯内存实例不启动线程。
    pub fn start_scheduler(&self, ctx: egui::Context) {
        if !self.scheduler_enabled() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let spawned = thread::Builder::new()
            .name("pyclip-update-scheduler".to_owned())
            .spawn(move || scheduler_loop(inner, ctx));
        if let Err(err) = spawned {
            eprintln!("[update] 启动更新调度线程失败（后台检查已停用）: {err}");
        } else {
            println!(
                "[update] 后台调度已启动（启动后 {STARTUP_CHECK_DELAY_SECS} 秒首次检查，之后每 6 小时）"
            );
        }
    }

    /// 在后台线程发起一次更新检查。
    ///
    /// `auto_download` 为 `true`（后台检查）且发现新版本时会遵守 24 小时下载节流与忽略期
    /// 自动开始下载；手动检查始终只展示横幅，由用户点击“下载更新”。
    pub fn spawn_check(&self, ctx: egui::Context, trigger: CheckTrigger, auto_download: bool) {
        if !self.inner.enabled {
            return;
        }
        {
            let mut state = lock_state(&self.inner);
            if state.is_busy() {
                return;
            }
            *state = UpdateState::Checking;
        }
        let now = unix_now();
        self.update_persisted(|persisted| persisted.record_check(now));
        println!("[update] 开始检查更新（{}）", trigger.label());
        ctx.request_repaint();

        let inner = Arc::clone(&self.inner);
        let spawned = thread::Builder::new()
            .name("pyclip-update-check".to_owned())
            .spawn(move || check_worker(inner, ctx, trigger, auto_download));
        if let Err(err) = spawned {
            eprintln!("[update] 启动更新检查线程失败: {err}");
            *lock_state(&self.inner) = UpdateState::Failed(format!("启动检查线程失败: {err}"));
        }
    }

    /// 手动开始下载当前可用的更新。
    pub fn spawn_download(&self, ctx: egui::Context, info: UpdateInfo) {
        if !self.inner.enabled {
            return;
        }
        if info.download_url.is_none() || info.sha256.is_none() {
            println!(
                "[update] 新版本 v{} 缺少可验证的下载信息，请打开发布页手动下载",
                info.version
            );
            return;
        }
        {
            let mut state = lock_state(&self.inner);
            if state.is_busy() {
                return;
            }
            *state = UpdateState::Downloading {
                info: info.clone(),
                downloaded: 0,
                total: info.asset_size,
                speed_bps: 0,
            };
        }
        let now = unix_now();
        self.update_persisted(|persisted| persisted.record_download(now));
        println!("[update] 开始下载新版本 v{}", info.version);
        ctx.request_repaint();
        spawn_download_worker(Arc::clone(&self.inner), info, ctx);
    }

    fn update_persisted(&self, mutate: impl FnOnce(&mut PersistedUpdateState)) {
        let mut persisted = lock_persisted(&self.inner);
        mutate(&mut persisted);
        if let Some(dir) = &self.inner.data_dir {
            if let Err(err) = persisted.save(&state_path(dir)) {
                eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
            }
        }
    }
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

impl CheckTrigger {
    fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动",
            Self::Startup => "启动",
            Self::Scheduled => "定时",
            Self::Retry => "重试",
        }
    }
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// 默认端点；`PYCLIP_UPDATE_BASE` 可覆盖 GitHub 基址（仅测试/诊断用途）。
fn resolve_endpoints() -> UpdateEndpoints {
    match std::env::var("PYCLIP_UPDATE_BASE") {
        Ok(base) if !base.trim().is_empty() => UpdateEndpoints::from_base(base.trim()),
        _ => UpdateEndpoints::default(),
    }
}

fn lock_state(inner: &Inner) -> MutexGuard<'_, UpdateState> {
    inner
        .updater_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_persisted(inner: &Inner) -> MutexGuard<'_, PersistedUpdateState> {
    inner
        .persisted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn check_worker(inner: Arc<Inner>, ctx: egui::Context, trigger: CheckTrigger, auto_download: bool) {
    let result = feed::fetch_update(&inner.endpoints, &inner.public_key, &inner.current_version);
    match result {
        Ok(Some(info)) => {
            println!(
                "[update] 发现新版本 v{}（当前 v{}）",
                info.version, inner.current_version
            );
            *lock_state(&inner) = UpdateState::Available(info.clone());
            ctx.request_repaint();

            let now = unix_now();
            let (allowed, dismissed) = {
                let persisted = lock_persisted(&inner);
                (
                    persisted.download_allowed(now),
                    persisted.is_dismissed(&info.version, now),
                )
            };
            let downloadable = info.download_url.is_some() && info.sha256.is_some();
            if auto_download && downloadable && allowed && !dismissed {
                {
                    let mut persisted = lock_persisted(&inner);
                    persisted.record_download(now);
                    if let Some(dir) = &inner.data_dir {
                        if let Err(err) = persisted.save(&state_path(dir)) {
                            eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
                        }
                    }
                }
                *lock_state(&inner) = UpdateState::Downloading {
                    info: info.clone(),
                    downloaded: 0,
                    total: info.asset_size,
                    speed_bps: 0,
                };
                ctx.request_repaint();
                println!("[update] 后台自动下载新版本 v{}", info.version);
                spawn_download_worker(inner, info, ctx);
            }
        }
        Ok(None) => {
            println!("[update] 当前已是最新版本 v{}", inner.current_version);
            *lock_state(&inner) = if trigger.is_manual() {
                UpdateState::UpToDate
            } else {
                UpdateState::Idle
            };
            ctx.request_repaint();
        }
        Err(err) => {
            eprintln!("[update] 检查更新失败: {err}");
            *lock_state(&inner) = if trigger.is_manual() {
                UpdateState::Failed(err)
            } else {
                UpdateState::Idle
            };
            ctx.request_repaint();
        }
    }
}

fn spawn_download_worker(inner: Arc<Inner>, info: UpdateInfo, ctx: egui::Context) {
    let thread_inner = Arc::clone(&inner);
    let spawned = thread::Builder::new()
        .name("pyclip-update-download".to_owned())
        .spawn(move || download_worker(thread_inner, info, ctx));
    if let Err(err) = spawned {
        eprintln!("[update] 启动下载线程失败: {err}");
        *lock_state(&inner) = UpdateState::Failed(format!("启动下载线程失败: {err}"));
    }
}

fn download_worker(inner: Arc<Inner>, info: UpdateInfo, ctx: egui::Context) {
    let Some(data_dir) = inner.data_dir.clone() else {
        return;
    };
    let fail = |message: String| {
        eprintln!("[update] 下载更新失败: {message}");
        *lock_state(&inner) = UpdateState::Failed(message);
        let now = unix_now();
        {
            let mut persisted = lock_persisted(&inner);
            persisted.schedule_retry(&info.version, now);
            if let Err(err) = persisted.save(&state_path(&data_dir)) {
                eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
            }
        }
        ctx.request_repaint();
    };
    let Some(url) = info.download_url.clone() else {
        fail("更新清单缺少下载地址".to_owned());
        return;
    };
    let Some(expected_sha) = info.sha256.clone() else {
        fail("更新清单缺少 SHA-256".to_owned());
        return;
    };
    let Some(asset_name) = info.asset_name.clone() else {
        fail("更新清单缺少资源文件名".to_owned());
        return;
    };
    let updates = updates_dir(&data_dir);
    let dest = updates.join(&asset_name);
    cleanup_old_downloads(&updates, &inner.current_version, Some(&dest));

    // 复用已经下载并通过校验的同一文件，避免重复下载。
    let existing_ok = dest.is_file()
        && info.asset_size.is_none_or(|size| {
            dest.metadata()
                .map(|meta| meta.len() == size)
                .unwrap_or(false)
        })
        && sha256_file(&dest)
            .map(|hash| hash.eq_ignore_ascii_case(&expected_sha))
            .unwrap_or(false);
    if existing_ok {
        println!("[update] 复用已校验的更新安装器: {}", dest.display());
        *lock_state(&inner) = UpdateState::Ready {
            info,
            installer: dest,
        };
        {
            let mut persisted = lock_persisted(&inner);
            persisted.clear_retry();
            if let Err(err) = persisted.save(&state_path(&data_dir)) {
                eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
            }
        }
        ctx.request_repaint();
        return;
    }

    let result = download::download_and_verify(
        &url,
        &dest,
        &expected_sha,
        info.asset_size,
        |downloaded, total, speed_bps| {
            let mut state = lock_state(&inner);
            if let UpdateState::Downloading {
                info: current,
                downloaded: current_downloaded,
                total: current_total,
                speed_bps: current_speed,
            } = &mut *state
            {
                if current.version == info.version {
                    *current_downloaded = downloaded;
                    *current_total = total;
                    *current_speed = speed_bps;
                }
            }
            drop(state);
            ctx.request_repaint();
        },
    );
    match result {
        Ok(()) => {
            println!(
                "[update] 新版本 v{} 安装器已下载并通过校验: {}",
                info.version,
                dest.display()
            );
            *lock_state(&inner) = UpdateState::Ready {
                info,
                installer: dest,
            };
            let mut persisted = lock_persisted(&inner);
            persisted.clear_retry();
            if let Err(err) = persisted.save(&state_path(&data_dir)) {
                eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
            }
            ctx.request_repaint();
        }
        Err(err) => {
            // 下载失败时清理任何残留 part 文件（download_and_verify 已处理，这里兜底）。
            let _ = std::fs::remove_file(part_path(&dest));
            fail(err);
        }
    }
}

/// 供命令行诊断（`--check-update`）使用：同步检查一次并打印结果。
///
/// 返回进程退出码：0 表示检查成功（有新版本或已是最新），1 表示检查失败。
pub fn run_cli_check() -> i32 {
    let current = current_version();
    let public_key = match embedded_public_key() {
        Ok(key) => key,
        Err(err) => {
            eprintln!("内置更新公钥无效: {err}");
            return 1;
        }
    };
    let endpoints = resolve_endpoints();
    println!("当前版本: v{current}");
    match feed::fetch_update(&endpoints, &public_key, current) {
        Ok(Some(info)) => {
            println!("发现新版本: v{}", info.version);
            println!("发布页: {}", info.html_url);
            if let Some(url) = &info.download_url {
                println!("下载地址: {url}");
            }
            if let Some(size) = info.asset_size {
                println!("大小: {size} 字节");
            }
            if let Some(sha) = &info.sha256 {
                println!("SHA-256: {sha}");
            }
            0
        }
        Ok(None) => {
            println!("已是最新版本");
            0
        }
        Err(err) => {
            eprintln!("检查更新失败: {err}");
            1
        }
    }
}

fn scheduler_loop(inner: Arc<Inner>, ctx: egui::Context) {
    let updater = Updater {
        inner: Arc::clone(&inner),
    };
    thread::sleep(Duration::from_secs(STARTUP_CHECK_DELAY_SECS));
    let now = unix_now();
    let recently_checked = lock_persisted(&inner)
        .last_checked_at
        .is_some_and(|last| now.saturating_sub(last) < STARTUP_CHECK_DEBOUNCE_SECS);
    if recently_checked {
        println!("[update] 启动检查跳过：刚刚已完成过检查");
    } else if !updater.state().is_busy() {
        updater.spawn_check(ctx.clone(), CheckTrigger::Startup, true);
    }

    loop {
        let now = unix_now();
        let busy = updater.state().is_busy();
        let mut retry_due = false;
        let mut periodic_due = false;
        let next_wake = {
            let mut persisted = lock_persisted(&inner);
            let mut changed = false;
            if !busy {
                if persisted.take_due_retry(now).is_some() {
                    retry_due = true;
                    changed = true;
                } else if persisted.periodic_check_due(now) {
                    periodic_due = true;
                }
            }
            if changed {
                if let Some(dir) = &inner.data_dir {
                    if let Err(err) = persisted.save(&state_path(dir)) {
                        eprintln!("[update] 保存 update-state.json 失败（已忽略）: {err}");
                    }
                }
            }
            persisted.next_wakeup_at()
        };
        if retry_due {
            println!("[update] 下载失败后的自动重试到期");
            updater.spawn_check(ctx.clone(), CheckTrigger::Retry, true);
            continue;
        }
        if periodic_due {
            updater.spawn_check(ctx.clone(), CheckTrigger::Scheduled, true);
            continue;
        }
        let sleep_secs = if busy {
            5
        } else {
            match next_wake {
                Some(target) => target
                    .saturating_sub(now)
                    .clamp(1, SCHEDULER_MAX_SLEEP_SECS),
                None => 300,
            }
        };
        thread::sleep(Duration::from_secs(sleep_secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_updater_is_inert() {
        let updater = Updater::in_memory();
        assert!(!updater.is_enabled());
        assert!(!updater.scheduler_enabled());
        assert!(matches!(updater.state(), UpdateState::Idle));
        updater.dismiss("2026.1225.180733");
        assert!(updater.is_dismissed("2026.1225.180733"));
        updater.reset_idle();
    }

    #[test]
    fn env_flag_parsing() {
        assert!(!env_flag_enabled("PYCLIP_TEST_FLAG_NOT_SET_12345"));
    }
}
