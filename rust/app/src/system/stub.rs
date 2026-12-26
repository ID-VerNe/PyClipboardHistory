//! 非 Windows 平台的系统集成占位实现。
//!
//! 托盘、全局快捷键与单实例激活窗口目前只在 Windows 上实现；其他平台保持
//! 可编译，GUI 与数据层功能不受影响。

// 非 Windows 下这些句柄永远不会被构造（`install_*` 直接返回 Err），
// 但类型仍被 `SystemIntegration` 引用；显式豁免 dead_code 以保证跨平台 clippy 全绿。
#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Weak};

use global_hotkey::hotkey::HotKey;

use super::{AutostartOutcome, AutostartState, RebindError, WindowController};

/// 非 Windows：单实例不启用，始终视作首实例。
pub struct SingleInstanceGuard;

impl SingleInstanceGuard {
    pub fn acquire() -> Result<Option<Self>, String> {
        Ok(Some(Self))
    }
}

/// 非 Windows：没有激活窗口可通知。
pub fn signal_existing_instance() -> bool {
    false
}

/// 非 Windows：激活窗口占位。
pub struct ActivatorHandle;

/// 非 Windows：不创建激活窗口。
pub fn create_activator(_controller: Weak<WindowController>) -> Result<ActivatorHandle, String> {
    Err("单实例激活窗口仅支持 Windows".to_owned())
}

/// 非 Windows：托盘占位。
pub struct TrayHandle;

impl TrayHandle {
    pub fn set_paused(&self, _paused: bool) {}
}

/// 非 Windows：不创建托盘。
pub fn install_tray(_controller: Arc<WindowController>) -> Result<TrayHandle, String> {
    Err("托盘仅支持 Windows".to_owned())
}

/// 非 Windows：快捷键占位。
pub struct HotkeyHandle;

impl HotkeyHandle {
    pub fn rebind(&mut self, _hotkey: HotKey) -> Result<(), RebindError> {
        Err(RebindError {
            message: "全局快捷键仅支持 Windows".to_owned(),
            rolled_back: false,
        })
    }

    pub fn unregister(self) {}
}

/// 非 Windows：不注册全局快捷键。
pub fn install_hotkey(
    _controller: Arc<WindowController>,
    _hotkey: &HotKey,
) -> Result<(HotkeyHandle, Result<(), String>), String> {
    Err("全局快捷键仅支持 Windows".to_owned())
}

/// 非 Windows：开机自启状态恒为关闭。
pub fn autostart_state(_exe_path: &Path) -> Result<AutostartState, String> {
    Ok(AutostartState::default())
}

/// 非 Windows：开机自启不支持，必须返回明确错误而不是假成功。
pub fn set_autostart(_enabled: bool, _exe_path: &Path) -> Result<AutostartOutcome, String> {
    Err("开机自启仅支持 Windows".to_owned())
}

/// 非 Windows：开机自启校验无操作。
pub fn reconcile_autostart(_exe_path: &Path) -> Result<bool, String> {
    Ok(false)
}
