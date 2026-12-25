//! 更新器核心数据类型与版本比较辅助。

use std::path::PathBuf;

/// 当前二进制编译进来的版本号。
///
/// 自动发布构建由工作流通过 `PYCLIP_RELEASE_VERSION` 注入时间戳版本
/// （`yyyy.MMdd.HHmmss`，UTC+8）；本地构建回退到 workspace 包版本。
pub fn current_version() -> &'static str {
    pyclip_core::version()
}

/// 三段数值版本（`year.MMdd.HHmmss`，也兼容旧式 `major.minor.patch`）。
///
/// 各字段零填充，`Ord` 与时间先后一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// 解析 `v2026.1225.180733`、`2026.1225.180733`、`1.2.3`、`1.2.3-beta` 或 `1.2`。
pub fn parse_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some(Version {
        major,
        minor,
        patch,
    })
}

/// `candidate` 是否严格新于 `current`。
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    matches!(
        (parse_version(candidate), parse_version(current)),
        (Some(candidate), Some(current)) if candidate > current
    )
}

/// 发现的新版本信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// 不带前导 `v` 的版本号，如 `2026.1225.180733`。
    pub version: String,
    pub html_url: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub asset_size: Option<u64>,
    /// 签名清单 / 已签名 SHA256SUMS 中的小写十六进制 SHA-256。
    pub sha256: Option<String>,
    /// 发布说明（Markdown）。
    pub notes: String,
}

/// 运行时更新状态（UI 与后台线程共享）。
#[derive(Debug, Clone, Default)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    /// 手动检查确认已是最新版本（仅在用户主动检查后短暂展示）。
    UpToDate,
    Available(UpdateInfo),
    Downloading {
        info: UpdateInfo,
        downloaded: u64,
        total: Option<u64>,
        speed_bps: u64,
    },
    Ready {
        info: UpdateInfo,
        installer: PathBuf,
    },
    Failed(String),
}

impl UpdateState {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Downloading { .. })
    }
}

/// 触发更新检查的来源，决定节流与失败提示行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckTrigger {
    /// 用户点击托盘“检查更新”或横幅“重试”。
    Manual,
    /// 启动后延迟执行的后台检查。
    Startup,
    /// 每 6 小时一次的后台检查。
    Scheduled,
    /// 自动下载失败 30 分钟后的单次自动重试。
    Retry,
}

impl CheckTrigger {
    pub fn is_manual(self) -> bool {
        matches!(self, Self::Manual)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_versions_order_chronologically() {
        assert!(is_newer_version("2026.1225.180733", "2026.1225.180732"));
        assert!(is_newer_version("2026.1226.000001", "2026.1225.235959"));
        assert!(is_newer_version("2027.0101.000000", "2026.1225.180733"));
        assert!(!is_newer_version("2026.1225.180733", "2026.1225.180733"));
        assert!(!is_newer_version("2026.1225.180733", "2026.1225.180734"));
        assert!(is_newer_version("v2026.1225.180733", "2026.1225.180732"));
    }

    #[test]
    fn parses_legacy_and_prefixed_versions() {
        assert_eq!(
            parse_version("v1.2.3-beta"),
            Some(Version {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            parse_version("2.5"),
            Some(Version {
                major: 2,
                minor: 5,
                patch: 0
            })
        );
        assert_eq!(parse_version("not-a-version"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn busy_states_are_detected() {
        assert!(UpdateState::Checking.is_busy());
        assert!(!UpdateState::Idle.is_busy());
        assert!(!UpdateState::UpToDate.is_busy());
    }

    #[test]
    fn current_version_is_not_empty() {
        assert!(!current_version().is_empty());
    }
}
