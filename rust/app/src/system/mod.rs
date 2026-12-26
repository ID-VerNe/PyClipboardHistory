//! 系统集成：单实例、托盘、全局快捷键与窗口显示/隐藏。
//!
//! 设计要点：
//! - 托盘、菜单与快捷键的事件处理器只把 [`SystemEvent`] 放进队列并唤醒 egui，
//!   真正的窗口操作在 UI 线程的 `App::logic` 中执行，避免在第三方 WndProc 里
//!   直接操作窗口。
//! - `WindowController` 使用 `Arc` 共享给事件处理器与单实例激活窗口；内部只含
//!   原子量与互斥队列，满足 `Send + Sync`。
//! - Windows 专属实现位于 `system/windows.rs`，其他平台使用 `system/stub.rs`。

#[cfg(not(windows))]
mod stub;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
use self::stub as imp;
#[cfg(windows)]
use self::windows as imp;

pub use imp::{SingleInstanceGuard, signal_existing_instance};

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use egui::{Context, ViewportCommand};
use global_hotkey::hotkey::HotKey;

/// 默认全局快捷键（与 Electron 版一致）。
pub const DEFAULT_HOTKEY: &str = "ctrl+alt+v";
/// 覆盖全局快捷键的环境变量（仅测试/诊断用途）。
pub const HOTKEY_ENV: &str = "PYCLIP_HOTKEY";

/// 托盘菜单项 id。
pub(crate) const MENU_SHOW: &str = "show";
#[cfg(windows)]
pub(crate) const MENU_SETTINGS: &str = "settings";
pub(crate) const MENU_CLEAR_HISTORY: &str = "clear_history";
pub(crate) const MENU_TOGGLE_PAUSE: &str = "toggle_pause";
pub(crate) const MENU_CHECK_UPDATES: &str = "check_updates";
pub(crate) const MENU_QUIT: &str = "quit";

/// 托盘悬停提示文本（正常监听与暂停捕获）。
pub const TRAY_TOOLTIP_ACTIVE: &str = "剪贴板历史 (PyClipboardHistory)";
pub const TRAY_TOOLTIP_PAUSED: &str = "剪贴板历史 (PyClipboardHistory) · 已暂停捕获";

/// 根据暂停状态返回托盘悬停提示文本。
pub const fn tray_tooltip(paused: bool) -> &'static str {
    if paused {
        TRAY_TOOLTIP_PAUSED
    } else {
        TRAY_TOOLTIP_ACTIVE
    }
}

/// 根据暂停状态返回托盘暂停菜单项文案。
pub const fn pause_menu_label(paused: bool) -> &'static str {
    if paused {
        "Resume capture"
    } else {
        "Pause capture"
    }
}

/// 触发窗口行为的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    /// 全局快捷键被按下。
    HotkeyPressed,
    /// 托盘左键单击/双击，或菜单 Show。
    TrayActivate,
    /// 托盘菜单 Clear History：唤起窗口并打开分级批量清空面板。
    ClearHistory,
    /// 托盘菜单 Settings：唤起窗口并打开内联保留策略与存储设置页。
    OpenSettings,
    /// 第二个实例请求唤起窗口。
    SecondInstance,
    /// 托盘菜单暂停/恢复捕获切换。
    TogglePause,
    /// 托盘菜单 Check for Updates：唤起窗口并手动检查更新。
    CheckUpdates,
    /// 托盘菜单 Quit。
    Quit,
}

impl SystemEvent {
    /// 日志中使用的来源描述。
    pub fn label(self) -> &'static str {
        match self {
            Self::HotkeyPressed => "全局快捷键",
            Self::TrayActivate => "托盘",
            Self::ClearHistory => "托盘清空历史",
            Self::OpenSettings => "托盘设置",
            Self::SecondInstance => "第二实例",
            Self::TogglePause => "托盘暂停切换",
            Self::CheckUpdates => "托盘检查更新",
            Self::Quit => "托盘退出",
        }
    }
}

/// 根据事件与当前可见状态计算要执行的动作。
///
/// 这是显示/隐藏状态机的纯逻辑部分，便于单元测试。
pub fn plan_action(event: SystemEvent, visible: bool) -> SystemAction {
    match event {
        SystemEvent::HotkeyPressed => {
            if visible {
                SystemAction::HideWindow
            } else {
                SystemAction::ShowWindow
            }
        }
        SystemEvent::TrayActivate | SystemEvent::SecondInstance => SystemAction::ShowWindow,
        SystemEvent::ClearHistory => SystemAction::ShowClearConfirm,
        SystemEvent::OpenSettings => SystemAction::ShowSettings,
        SystemEvent::TogglePause => SystemAction::TogglePause,
        SystemEvent::CheckUpdates => SystemAction::ShowCheckUpdates,
        SystemEvent::Quit => SystemAction::RequestClose,
    }
}

/// 需要执行的窗口动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemAction {
    ShowWindow,
    HideWindow,
    ShowClearConfirm,
    ShowSettings,
    TogglePause,
    ShowCheckUpdates,
    RequestClose,
}

/// 退出清理步骤（顺序即执行顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownStep {
    /// 停止剪贴板监听线程。
    StopMonitor,
    /// 关闭查询线程。
    CloseSession,
    /// 对数据库执行 WAL checkpoint。
    CheckpointDb,
    /// 注销全局快捷键。
    UnregisterHotkey,
    /// 移除托盘图标。
    RemoveTray,
    /// 销毁单实例激活窗口。
    DestroyActivator,
}

/// 退出清理的固定顺序：先停写，再 checkpoint，最后释放系统资源。
pub const fn shutdown_plan() -> [ShutdownStep; 6] {
    [
        ShutdownStep::StopMonitor,
        ShutdownStep::CloseSession,
        ShutdownStep::CheckpointDb,
        ShutdownStep::UnregisterHotkey,
        ShutdownStep::RemoveTray,
        ShutdownStep::DestroyActivator,
    ]
}

/// 解析后的快捷键配置。
#[derive(Debug, Clone)]
pub struct ResolvedHotkey {
    /// 用于日志与 UI 的原始配置文本。
    pub spec: String,
    /// 解析后的快捷键。
    pub hotkey: HotKey,
    /// 环境变量非法时的警告（已回退默认值）。
    pub warning: Option<String>,
}

/// 解析快捷键字符串；空白或非法格式返回错误。
pub fn parse_hotkey(spec: &str) -> Result<HotKey, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("快捷键为空".to_owned());
    }
    trimmed
        .parse::<HotKey>()
        .map_err(|err| format!("无法解析快捷键 {trimmed:?}: {err}"))
}

/// 读取环境变量覆盖并解析；非法覆盖回退到默认 `Ctrl+Alt+V`。
pub fn resolve_hotkey(env_value: Option<&str>) -> ResolvedHotkey {
    if let Some(value) = env_value.map(str::trim).filter(|value| !value.is_empty()) {
        return match parse_hotkey(value) {
            Ok(hotkey) => ResolvedHotkey {
                spec: value.to_owned(),
                hotkey,
                warning: None,
            },
            Err(err) => ResolvedHotkey {
                spec: DEFAULT_HOTKEY.to_owned(),
                hotkey: parse_hotkey(DEFAULT_HOTKEY).expect("默认快捷键必须可解析"),
                warning: Some(format!(
                    "{HOTKEY_ENV}={value} 无效（{err}），已回退默认 {DEFAULT_HOTKEY}"
                )),
            },
        };
    }
    ResolvedHotkey {
        spec: DEFAULT_HOTKEY.to_owned(),
        hotkey: parse_hotkey(DEFAULT_HOTKEY).expect("默认快捷键必须可解析"),
        warning: None,
    }
}

/// 读取环境变量中的快捷键覆盖。
pub fn hotkey_from_env() -> ResolvedHotkey {
    resolve_hotkey(std::env::var(HOTKEY_ENV).ok().as_deref())
}

/// 窗口控制器：事件处理器与激活窗口共享的轻量状态。
pub struct WindowController {
    ctx: OnceLock<Context>,
    main_hwnd: AtomicIsize,
    /// 面板弹出前的前台外部窗口句柄，用于回车/快捷键回贴后恢复焦点并自动粘贴。
    previous_foreground_hwnd: AtomicIsize,
    events: Mutex<Vec<SystemEvent>>,
    activation_pending: AtomicBool,
    quit_requested: AtomicBool,
    /// 按键释放用于去重：RegisterHotKey 关闭了重复，但不同版本行为可能不同。
    hotkey_id: AtomicU32,
}

impl WindowController {
    fn new(ctx: Context) -> Self {
        let controller = Self {
            ctx: OnceLock::new(),
            main_hwnd: AtomicIsize::new(0),
            previous_foreground_hwnd: AtomicIsize::new(0),
            events: Mutex::new(Vec::new()),
            activation_pending: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            hotkey_id: AtomicU32::new(0),
        };
        let _ = controller.ctx.set(ctx);
        controller
    }

    /// 记录主窗口句柄（首帧之后才有值）。
    pub fn set_main_hwnd(&self, hwnd: isize) {
        if hwnd != 0 {
            self.main_hwnd.store(hwnd, Ordering::Relaxed);
        }
    }

    /// 当前主窗口句柄，0 表示尚未就绪。
    pub fn main_hwnd(&self) -> isize {
        self.main_hwnd.load(Ordering::Relaxed)
    }

    /// 窗口当前是否可见（以 Win32 状态为准）。
    pub fn is_window_visible(&self) -> bool {
        crate::platform::is_window_visible(self.main_hwnd())
    }

    /// 记录快捷键 id，用于过滤事件。
    pub(crate) fn set_hotkey_id(&self, id: u32) {
        self.hotkey_id.store(id, Ordering::Relaxed);
    }

    /// 事件处理器调用：入队并唤醒 UI 线程。
    pub(crate) fn push(&self, event: SystemEvent) {
        match self.events.lock() {
            Ok(mut queue) => queue.push(event),
            Err(poisoned) => poisoned.into_inner().push(event),
        }
        if let Some(ctx) = self.ctx.get() {
            ctx.request_repaint();
        }
    }

    /// 取出待处理事件。
    pub fn drain_events(&self) -> Vec<SystemEvent> {
        match self.events.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        }
    }

    /// 是否需要在窗口显示后重置搜索/筛选。
    pub fn take_activation(&self) -> bool {
        self.activation_pending.swap(false, Ordering::SeqCst)
    }

    /// 取出并清空面板弹出前记录的外部前台窗口句柄。
    pub fn take_previous_foreground_hwnd(&self) -> Option<isize> {
        let hwnd = self.previous_foreground_hwnd.swap(0, Ordering::SeqCst);
        (hwnd != 0).then_some(hwnd)
    }

    /// 清空已记录的外部前台窗口句柄（例如仅复制不粘贴时）。
    pub fn clear_previous_foreground_hwnd(&self) {
        self.previous_foreground_hwnd.store(0, Ordering::SeqCst);
    }

    /// 显示窗口：先记录外部前台窗口，再光标附近定位、置顶、聚焦并同步 winit 可见状态。
    pub fn show_window(&self, reason: &str) {
        let hwnd = self.main_hwnd();
        if hwnd == 0 {
            self.activation_pending.store(true, Ordering::SeqCst);
            println!("[system] 收到显示请求（{reason}），窗口句柄尚未就绪");
            return;
        }
        // 在 Visible(true) / Focus 之前抓取外部前台窗口句柄，并忽略本应用主窗口自身。
        let captured = crate::platform::capture_foreground_window(hwnd);
        if !crate::platform::is_window_visible(hwnd) {
            self.previous_foreground_hwnd
                .store(captured.unwrap_or(0), Ordering::SeqCst);
        } else if let Some(prev) = captured {
            self.previous_foreground_hwnd.store(prev, Ordering::SeqCst);
        }
        match crate::platform::position_near_cursor(hwnd) {
            Ok((x, y)) => println!("[system] 显示窗口（{reason}），位置=({x}, {y})"),
            Err(err) => eprintln!("[system] 定位窗口失败（{reason}）: {err}"),
        }
        if let Some(ctx) = self.ctx.get() {
            ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            ctx.request_repaint();
        }
        self.activation_pending.store(true, Ordering::SeqCst);
    }

    /// 隐藏窗口（与失焦/Esc 隐藏走同一条路径）。
    pub fn hide_window(&self, reason: &str) {
        if let Some(ctx) = self.ctx.get() {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            ctx.request_repaint();
        }
        println!("[system] 隐藏窗口（{reason}）");
    }

    /// 请求退出：关闭根视口，由 eframe 触发 `on_exit` 完成清理。
    pub fn request_quit(&self, reason: &str) {
        if self.quit_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        println!("[system] 收到退出请求（{reason}），关闭窗口并清理资源");
        if let Some(ctx) = self.ctx.get() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            ctx.request_repaint();
        }
    }
}

/// 托盘、快捷键与单实例激活窗口的聚合体。
pub struct SystemIntegration {
    controller: Arc<WindowController>,
    tray: Option<imp::TrayHandle>,
    hotkey: Option<imp::HotkeyHandle>,
    activator: Option<imp::ActivatorHandle>,
    hotkey_label: String,
}

impl SystemIntegration {
    /// 安装系统集成；任一组件失败只记录日志，不影响 GUI 启动。
    pub fn install(ctx: &Context) -> Self {
        let controller = Arc::new(WindowController::new(ctx.clone()));

        let resolved = hotkey_from_env();
        if let Some(warning) = &resolved.warning {
            eprintln!("[hotkey] {warning}");
        }

        let activator = match imp::create_activator(Arc::downgrade(&controller)) {
            Ok(handle) => {
                println!("[instance] 单实例激活窗口已创建");
                Some(handle)
            }
            Err(err) => {
                eprintln!("[instance] 创建单实例激活窗口失败（第二实例将无法唤起窗口）: {err}");
                None
            }
        };

        let tray = match imp::install_tray(Arc::clone(&controller)) {
            Ok(handle) => {
                println!(
                    "[tray] 托盘图标与菜单已创建（Show / Pause capture / Settings / Clear History / Check for Updates / Quit）"
                );
                Some(handle)
            }
            Err(err) => {
                eprintln!("[tray] 创建托盘失败: {err}");
                None
            }
        };

        let hotkey = match imp::install_hotkey(Arc::clone(&controller), &resolved.hotkey) {
            Ok(handle) => {
                controller.set_hotkey_id(resolved.hotkey.id());
                println!("[hotkey] 已注册全局快捷键 {}", resolved.spec);
                Some(handle)
            }
            Err(err) => {
                eprintln!(
                    "[hotkey] 注册 {} 失败: {err}（可能被其他程序占用，例如 Electron 版）；\
                     可通过 {HOTKEY_ENV} 覆盖，仅测试/诊断用途",
                    resolved.spec
                );
                None
            }
        };

        Self {
            controller,
            tray,
            hotkey,
            activator,
            hotkey_label: resolved.spec,
        }
    }

    /// 记录主窗口句柄。
    pub fn set_main_hwnd(&self, hwnd: isize) {
        self.controller.set_main_hwnd(hwnd);
    }

    /// 窗口当前是否可见。
    pub fn is_window_visible(&self) -> bool {
        self.controller.is_window_visible()
    }

    /// 取出待处理事件。
    pub fn drain_events(&self) -> Vec<SystemEvent> {
        self.controller.drain_events()
    }

    /// 显示窗口并标记需要重置列表状态。
    pub fn show_window(&self, reason: &str) {
        self.controller.show_window(reason);
    }

    /// 隐藏窗口。
    pub fn hide_window(&self, reason: &str) {
        self.controller.hide_window(reason);
    }

    /// 请求退出。
    pub fn request_quit(&self, reason: &str) {
        self.controller.request_quit(reason);
    }

    /// 是否需要在窗口显示后重置搜索/筛选。
    pub fn take_activation(&self) -> bool {
        self.controller.take_activation()
    }

    /// 取出面板弹出前记录的外部前台窗口句柄。
    pub fn take_previous_foreground_hwnd(&self) -> Option<isize> {
        self.controller.take_previous_foreground_hwnd()
    }

    /// 清空面板弹出前记录的外部前台窗口句柄。
    pub fn clear_previous_foreground_hwnd(&self) {
        self.controller.clear_previous_foreground_hwnd();
    }

    /// 用于 UI 展示的快捷键文本。
    pub fn hotkey_label(&self) -> &str {
        &self.hotkey_label
    }

    /// 快捷键是否注册成功。
    pub fn hotkey_registered(&self) -> bool {
        self.hotkey.is_some()
    }

    /// 注销全局快捷键。
    pub fn unregister_hotkey(&mut self) {
        if let Some(handle) = self.hotkey.take() {
            handle.unregister();
            println!("[hotkey] 已注销全局快捷键 {}", self.hotkey_label);
        }
    }

    /// 更新托盘菜单的暂停状态与悬停提示。
    pub fn set_paused(&self, paused: bool) {
        if let Some(tray) = &self.tray {
            tray.set_paused(paused);
        }
    }

    /// 移除托盘图标。
    pub fn remove_tray(&mut self) {
        if self.tray.take().is_some() {
            println!("[tray] 已移除托盘图标");
        }
    }

    /// 销毁单实例激活窗口。
    pub fn destroy_activator(&mut self) {
        if self.activator.take().is_some() {
            println!("[instance] 已销毁单实例激活窗口");
        }
    }
}

impl Drop for SystemIntegration {
    fn drop(&mut self) {
        self.unregister_hotkey();
        self.remove_tray();
        self.destroy_activator();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use global_hotkey::hotkey::{Code, Modifiers};

    #[test]
    fn parses_default_hotkey() {
        let hotkey = parse_hotkey(DEFAULT_HOTKEY).expect("默认快捷键应可解析");
        assert_eq!(hotkey.key, Code::KeyV);
        assert!(hotkey.mods.contains(Modifiers::CONTROL));
        assert!(hotkey.mods.contains(Modifiers::ALT));
        assert!(!hotkey.mods.contains(Modifiers::SHIFT));
    }

    #[test]
    fn parses_case_and_whitespace_insensitive_spec() {
        let hotkey = parse_hotkey("  Ctrl + Alt + Shift + V  ").expect("合法组合应可解析");
        assert_eq!(hotkey.key, Code::KeyV);
        assert!(hotkey.mods.contains(Modifiers::CONTROL));
        assert!(hotkey.mods.contains(Modifiers::ALT));
        assert!(hotkey.mods.contains(Modifiers::SHIFT));
    }

    #[test]
    fn rejects_invalid_specs() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("   ").is_err());
        assert!(parse_hotkey("ctrl+").is_err());
        assert!(parse_hotkey("hyper+x").is_err());
        assert!(parse_hotkey("ctrl+v+alt").is_err());
    }

    #[test]
    fn env_override_wins_and_invalid_falls_back() {
        let resolved = resolve_hotkey(Some("ctrl+alt+shift+f9"));
        assert_eq!(resolved.spec, "ctrl+alt+shift+f9");
        assert!(resolved.warning.is_none());

        let fallback = resolve_hotkey(Some("not-a-hotkey"));
        assert_eq!(fallback.spec, DEFAULT_HOTKEY);
        assert!(fallback.warning.is_some());

        let empty = resolve_hotkey(Some("   "));
        assert_eq!(empty.spec, DEFAULT_HOTKEY);
        assert!(empty.warning.is_none());
    }

    #[test]
    fn hotkey_toggles_and_tray_always_shows() {
        assert_eq!(
            plan_action(SystemEvent::HotkeyPressed, true),
            SystemAction::HideWindow
        );
        assert_eq!(
            plan_action(SystemEvent::HotkeyPressed, false),
            SystemAction::ShowWindow
        );
        assert_eq!(
            plan_action(SystemEvent::TrayActivate, true),
            SystemAction::ShowWindow
        );
        assert_eq!(
            plan_action(SystemEvent::SecondInstance, false),
            SystemAction::ShowWindow
        );
        assert_eq!(
            plan_action(SystemEvent::ClearHistory, false),
            SystemAction::ShowClearConfirm
        );
        assert_eq!(
            plan_action(SystemEvent::ClearHistory, true),
            SystemAction::ShowClearConfirm
        );
        assert_eq!(
            plan_action(SystemEvent::OpenSettings, false),
            SystemAction::ShowSettings
        );
        assert_eq!(
            plan_action(SystemEvent::OpenSettings, true),
            SystemAction::ShowSettings
        );
        assert_eq!(
            plan_action(SystemEvent::TogglePause, true),
            SystemAction::TogglePause
        );
        assert_eq!(
            plan_action(SystemEvent::TogglePause, false),
            SystemAction::TogglePause
        );
        assert_eq!(
            plan_action(SystemEvent::CheckUpdates, false),
            SystemAction::ShowCheckUpdates
        );
        assert_eq!(
            plan_action(SystemEvent::CheckUpdates, true),
            SystemAction::ShowCheckUpdates
        );
        assert_eq!(
            plan_action(SystemEvent::Quit, true),
            SystemAction::RequestClose
        );
        assert_eq!(pause_menu_label(false), "Pause capture");
        assert_eq!(pause_menu_label(true), "Resume capture");
        assert_eq!(tray_tooltip(false), TRAY_TOOLTIP_ACTIVE);
        assert_eq!(tray_tooltip(true), TRAY_TOOLTIP_PAUSED);
    }

    #[test]
    fn shutdown_order_stops_writers_before_checkpoint() {
        let plan = shutdown_plan();
        assert_eq!(plan[0], ShutdownStep::StopMonitor);
        assert_eq!(plan[1], ShutdownStep::CloseSession);
        assert_eq!(plan[2], ShutdownStep::CheckpointDb);
        assert_eq!(plan[3], ShutdownStep::UnregisterHotkey);
        assert_eq!(plan[4], ShutdownStep::RemoveTray);
        assert_eq!(plan[5], ShutdownStep::DestroyActivator);
    }

    #[test]
    fn controller_drains_events_in_order() {
        let ctx = Context::default();
        let controller = WindowController::new(ctx);
        controller.push(SystemEvent::TrayActivate);
        controller.push(SystemEvent::HotkeyPressed);
        assert_eq!(
            controller.drain_events(),
            vec![SystemEvent::TrayActivate, SystemEvent::HotkeyPressed]
        );
        assert!(controller.drain_events().is_empty());
    }

    #[test]
    fn controller_takes_and_clears_previous_foreground_hwnd() {
        let ctx = Context::default();
        let controller = WindowController::new(ctx);
        assert_eq!(controller.take_previous_foreground_hwnd(), None);

        controller
            .previous_foreground_hwnd
            .store(0x1234, Ordering::SeqCst);
        assert_eq!(controller.take_previous_foreground_hwnd(), Some(0x1234));
        assert_eq!(controller.take_previous_foreground_hwnd(), None);

        controller
            .previous_foreground_hwnd
            .store(0x5678, Ordering::SeqCst);
        controller.clear_previous_foreground_hwnd();
        assert_eq!(controller.take_previous_foreground_hwnd(), None);
    }
}
