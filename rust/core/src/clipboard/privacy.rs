//! Windows 剪贴板隐私格式判定逻辑（平台无关，便于跨平台单元测试）。
//!
//! 对齐 CopyQ（`docs/security.rst`）、Ditto 与微软剪贴板历史规范：
//! - 存在 `ExcludeClipboardContentFromMonitorProcessing` 或 `Clipboard Viewer Ignore` 时跳过；
//! - 存在 `CanIncludeInClipboardHistory` 且 32 位 DWORD 值为 `0` 时跳过；
//! - 存在 `CanUploadToCloudClipboard` 且 32 位 DWORD 值为 `0` 时跳过。

/// 微软标准：禁止剪贴板监听程序处理当前内容。
pub const FORMAT_EXCLUDE_FROM_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
/// 传统密码管理器（KeePass 等）使用的忽略标记。
pub const FORMAT_CLIPBOARD_VIEWER_IGNORE: &str = "Clipboard Viewer Ignore";
/// 微软标准：DWORD 为 0 表示不得加入剪贴板历史。
pub const FORMAT_CAN_INCLUDE_IN_HISTORY: &str = "CanIncludeInClipboardHistory";
/// 微软标准：DWORD 为 0 表示不得上传到云剪贴板。
pub const FORMAT_CAN_UPLOAD_TO_CLOUD: &str = "CanUploadToCloudClipboard";

/// 从剪贴板检查到的隐私标记集合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrivacyMarkers {
    /// 是否存在 `ExcludeClipboardContentFromMonitorProcessing`。
    pub exclude_from_monitor: bool,
    /// 是否存在 `Clipboard Viewer Ignore`。
    pub clipboard_viewer_ignore: bool,
    /// `CanIncludeInClipboardHistory` 的 32 位 DWORD 值（不存在时为 `None`）。
    pub can_include_in_history: Option<u32>,
    /// `CanUploadToCloudClipboard` 的 32 位 DWORD 值（不存在时为 `None`）。
    pub can_upload_to_cloud: Option<u32>,
}

impl PrivacyMarkers {
    /// 根据隐私标记判断是否应跳过本次剪贴板捕获。
    pub const fn should_skip(self) -> bool {
        self.exclude_from_monitor
            || self.clipboard_viewer_ignore
            || matches!(self.can_include_in_history, Some(0))
            || matches!(self.can_upload_to_cloud, Some(0))
    }
}

/// 解析 Windows 剪贴板中的小端 32 位 DWORD；字节不足 4 字节返回 `None`。
pub fn parse_dword(bytes: &[u8]) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}
