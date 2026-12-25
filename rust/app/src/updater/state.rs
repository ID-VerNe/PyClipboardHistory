//! 更新调度持久化状态（`update-state.json`）与过期下载文件清理。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::types::parse_version;

/// 自动后台下载的最小间隔（24 小时）。
pub const DOWNLOAD_THROTTLE_SECS: u64 = 24 * 60 * 60;
/// 下载失败后单次自动重试的延迟（30 分钟）。
pub const RETRY_DELAY_SECS: u64 = 30 * 60;
/// 用户忽略某个版本横幅后的隐藏时长（72 小时）。
pub const DISMISS_SECS: u64 = 72 * 60 * 60;
/// 自动后台检查间隔（6 小时）。
pub const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;

/// 当前 Unix 时间（秒），时钟早于 epoch 时饱和为 0。
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetryState {
    pub version: String,
    pub due_at: u64,
    #[serde(default)]
    pub attempted: bool,
}

/// `%LOCALAPPDATA%\PyClipboardHistory\update-state.json` 的内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PersistedUpdateState {
    pub last_checked_at: Option<u64>,
    pub last_download_at: Option<u64>,
    pub dismissed_version: Option<String>,
    pub dismissed_at: Option<u64>,
    pub retry: Option<RetryState>,
}

impl PersistedUpdateState {
    /// 读取持久化状态；文件缺失或损坏时回退默认值。
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(state) => state,
                Err(err) => {
                    eprintln!("[update] 忽略损坏的 update-state.json: {err}");
                    Self::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                eprintln!("[update] 读取 update-state.json 失败: {err}");
                Self::default()
            }
        }
    }

    /// 原子写入（临时文件 + 重命名）。
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    }

    pub fn record_check(&mut self, now: u64) {
        self.last_checked_at = Some(now);
    }

    pub fn download_allowed(&self, now: u64) -> bool {
        self.download_allowed_with(now, DOWNLOAD_THROTTLE_SECS)
    }

    pub fn download_allowed_with(&self, now: u64, throttle_secs: u64) -> bool {
        self.last_download_at
            .is_none_or(|last| now.saturating_sub(last) >= throttle_secs.max(1))
    }

    pub fn record_download(&mut self, now: u64) {
        self.last_download_at = Some(now);
    }

    pub fn dismiss(&mut self, version: &str, now: u64) {
        self.dismissed_version = Some(version.to_owned());
        self.dismissed_at = Some(now);
    }

    pub fn is_dismissed(&self, version: &str, now: u64) -> bool {
        self.dismissed_version.as_deref() == Some(version)
            && self
                .dismissed_at
                .is_some_and(|at| now.saturating_sub(at) < DISMISS_SECS)
    }

    /// 下载失败后安排一次 30 分钟后的自动重试（同一版本最多一次）。
    pub fn schedule_retry(&mut self, version: &str, now: u64) {
        if let Some(existing) = &self.retry {
            if existing.version == version {
                return;
            }
        }
        self.retry = Some(RetryState {
            version: version.to_owned(),
            due_at: now.saturating_add(RETRY_DELAY_SECS),
            attempted: false,
        });
    }

    pub fn clear_retry(&mut self) {
        self.retry = None;
    }

    /// 到期时返回重试版本，并标记为已尝试（每次失败最多重试一次）。
    pub fn take_due_retry(&mut self, now: u64) -> Option<String> {
        let retry = self.retry.as_mut()?;
        if retry.attempted || now < retry.due_at {
            return None;
        }
        retry.attempted = true;
        Some(retry.version.clone())
    }

    pub fn periodic_check_due(&self, now: u64) -> bool {
        self.periodic_check_due_with(now, CHECK_INTERVAL_SECS)
    }

    pub fn periodic_check_due_with(&self, now: u64, interval_secs: u64) -> bool {
        self.last_checked_at
            .is_some_and(|last| now.saturating_sub(last) >= interval_secs.max(1))
    }

    /// 下一次需要唤醒调度器的时间点（Unix 秒）：周期检查到期或未尝试的重试。
    pub fn next_wakeup_at(&self) -> Option<u64> {
        let periodic = self
            .last_checked_at
            .map(|last| last.saturating_add(CHECK_INTERVAL_SECS));
        let retry = self
            .retry
            .as_ref()
            .filter(|retry| !retry.attempted)
            .map(|retry| retry.due_at);
        match (periodic, retry) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// 清理过期下载：仅删除 `.part` 残留以及版本不高于当前版本的已下载安装器
///（含旧便携自替换方案遗留的 `*-x64.exe`）。
///
/// `keep` 保护刚刚暂存（准备安装）的更新文件。返回删除的文件数量。
pub fn cleanup_old_downloads(dir: &Path, current_version: &str, keep: Option<&Path>) -> usize {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "[update] 读取更新目录 {} 失败（清理跳过）: {err}",
                    dir.display()
                );
            }
            return 0;
        }
    };
    let current = parse_version(current_version);
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || keep.is_some_and(|keep_path| keep_path == path) {
            continue;
        }
        let is_part = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"));
        let stale_download = if is_part {
            true
        } else {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("PyClipboardHistory-"))
                .and_then(|rest| {
                    rest.strip_suffix("-setup.exe")
                        .or_else(|| rest.strip_suffix("-x64.exe"))
                })
                .and_then(parse_version)
                .zip(current)
                .is_some_and(|(candidate, current)| candidate <= current)
        };
        if stale_download {
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => eprintln!("[update] 删除过期更新文件 {} 失败: {err}", path.display()),
            }
        }
    }
    removed
}

/// 构造下载暂存文件名 `<asset>.part`。
pub fn part_path(final_path: &Path) -> PathBuf {
    let mut name = final_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    final_path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_respects_last_download_time() {
        let mut state = PersistedUpdateState::default();
        assert!(state.download_allowed(1_000));
        state.record_download(1_000);
        assert!(!state.download_allowed(1_000 + DOWNLOAD_THROTTLE_SECS - 1));
        assert!(state.download_allowed(1_000 + DOWNLOAD_THROTTLE_SECS));
    }

    #[test]
    fn dismissal_expires_after_72_hours() {
        let mut state = PersistedUpdateState::default();
        state.dismiss("2026.1225.180733", 5_000);
        assert!(state.is_dismissed("2026.1225.180733", 5_000 + DISMISS_SECS - 1));
        assert!(!state.is_dismissed("2026.1225.180733", 5_000 + DISMISS_SECS));
        assert!(!state.is_dismissed("2026.1225.180734", 5_000));
    }

    #[test]
    fn retry_runs_once_when_due() {
        let mut state = PersistedUpdateState::default();
        state.schedule_retry("2026.1225.180733", 10_000);
        state.schedule_retry("2026.1225.180733", 11_000);
        assert_eq!(state.take_due_retry(10_000 + RETRY_DELAY_SECS - 1), None);
        assert_eq!(
            state.take_due_retry(10_000 + RETRY_DELAY_SECS).as_deref(),
            Some("2026.1225.180733")
        );
        assert_eq!(state.take_due_retry(u64::MAX), None);
    }

    #[test]
    fn periodic_check_due_and_wakeup() {
        let mut state = PersistedUpdateState::default();
        assert_eq!(state.next_wakeup_at(), None);
        state.record_check(50_000);
        assert!(!state.periodic_check_due(50_000 + CHECK_INTERVAL_SECS - 1));
        assert!(state.periodic_check_due(50_000 + CHECK_INTERVAL_SECS));
        assert_eq!(state.next_wakeup_at(), Some(50_000 + CHECK_INTERVAL_SECS));
        state.schedule_retry("2026.1225.180733", 50_100);
        assert_eq!(state.next_wakeup_at(), Some(50_100 + RETRY_DELAY_SECS));
    }

    #[test]
    fn state_round_trips_through_disk() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("update-state.json");
        let mut state = PersistedUpdateState::load(&path);
        assert_eq!(state, PersistedUpdateState::default());
        state.record_check(123);
        state.record_download(456);
        state.dismiss("2026.1225.180733", 789);
        state.save(&path).expect("写入状态失败");
        assert_eq!(PersistedUpdateState::load(&path), state);
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(
            PersistedUpdateState::load(&path),
            PersistedUpdateState::default()
        );
    }

    #[test]
    fn cleanup_removes_stale_parts_and_old_installers_but_keeps_newer_and_protected() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let stale = dir
            .path()
            .join("PyClipboardHistory-2026.1225.120000-setup.exe");
        let current = dir
            .path()
            .join("PyClipboardHistory-2026.1225.130000-setup.exe");
        let legacy = dir
            .path()
            .join("PyClipboardHistory-2026.1225.120000-x64.exe");
        let newer = dir
            .path()
            .join("PyClipboardHistory-2026.1226.010000-setup.exe");
        let part = dir
            .path()
            .join("PyClipboardHistory-2026.1226.010000-setup.exe.part");
        let kept = dir
            .path()
            .join("PyClipboardHistory-2026.1225.110000-setup.exe");
        for file in [&stale, &current, &legacy, &newer, &part, &kept] {
            std::fs::write(file, b"x").unwrap();
        }
        let removed = cleanup_old_downloads(dir.path(), "2026.1225.130000", Some(kept.as_path()));
        assert_eq!(removed, 4);
        assert!(!stale.exists());
        assert!(!current.exists());
        assert!(!legacy.exists());
        assert!(!part.exists());
        assert!(newer.exists());
        assert!(kept.exists());
    }
}
