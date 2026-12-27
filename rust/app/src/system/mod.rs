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

use std::path::Path;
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
        "恢复捕获"
    } else {
        "暂停捕获"
    }
}

/// 将快捷键配置字符串格式化为统一的 Title Case 展示文案（如 `ctrl+alt+v` -> `Ctrl+Alt+V`）。
pub fn format_hotkey_display(spec: &str) -> String {
    let parts: Vec<String> = spec
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(format_hotkey_token)
        .collect();
    if parts.is_empty() {
        spec.trim().to_owned()
    } else {
        parts.join("+")
    }
}

fn format_hotkey_token(token: &str) -> String {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "ctrl" | "control" => "Ctrl".to_owned(),
        "alt" | "option" => "Alt".to_owned(),
        "shift" => "Shift".to_owned(),
        "super" | "win" | "meta" | "cmd" | "command" => "Super".to_owned(),
        "space" => "Space".to_owned(),
        "enter" | "return" => "Enter".to_owned(),
        "tab" => "Tab".to_owned(),
        "escape" | "esc" => "Esc".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" | "del" => "Delete".to_owned(),
        "insert" | "ins" => "Insert".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "arrowup" | "up" => "Up".to_owned(),
        "arrowdown" | "down" => "Down".to_owned(),
        "arrowleft" | "left" => "Left".to_owned(),
        "arrowright" | "right" => "Right".to_owned(),
        _ => {
            if let Some(rest) = lower.strip_prefix("key") {
                if rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_alphabetic()) {
                    return rest.to_ascii_uppercase();
                }
            }
            if let Some(rest) = lower.strip_prefix("digit") {
                if rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit()) {
                    return rest.to_owned();
                }
            }
            if lower.len() == 1 && lower.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return lower.to_ascii_uppercase();
            }
            if let Some(rest) = lower.strip_prefix('f') {
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    return format!("F{rest}");
                }
            }
            let mut chars = lower.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_uppercase().to_string();
                    out.push_str(chars.as_str());
                    out
                }
                None => String::new(),
            }
        }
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
    /// 环境变量或已保存配置非法时的警告（已回退有效值）。
    pub warning: Option<String>,
    /// 本次生效的快捷键是否由 `PYCLIP_HOTKEY` 环境变量覆盖。
    pub env_override: bool,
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

/// 校验用户自定义的全局快捷键：必须可解析且包含至少一个修饰键。
pub fn validate_user_hotkey(spec: &str) -> Result<HotKey, String> {
    let hotkey = parse_hotkey(spec)?;
    if hotkey.mods.is_empty() {
        return Err("快捷键必须包含至少一个修饰键（Ctrl / Alt / Shift）".to_owned());
    }
    Ok(hotkey)
}

/// 按优先级解析快捷键：`PYCLIP_HOTKEY` 环境变量 > 已保存用户设置 > 默认 `Ctrl+Alt+V`。
///
/// 非法环境变量只记录警告并回退到有效的已保存快捷键或默认值，绝不改写用户设置。
pub fn resolve_hotkey_with_saved(
    env_value: Option<&str>,
    saved_value: Option<&str>,
) -> ResolvedHotkey {
    let mut warning: Option<String> = None;

    if let Some(value) = env_value.map(str::trim).filter(|value| !value.is_empty()) {
        match parse_hotkey(value) {
            Ok(hotkey) => {
                return ResolvedHotkey {
                    spec: value.to_owned(),
                    hotkey,
                    warning: None,
                    env_override: true,
                };
            }
            Err(err) => {
                warning = Some(format!(
                    "{HOTKEY_ENV}={value} 无效（{err}），已回退到已保存或默认快捷键"
                ));
            }
        }
    }

    if let Some(saved) = saved_value.map(str::trim).filter(|value| !value.is_empty()) {
        match validate_user_hotkey(saved) {
            Ok(hotkey) => {
                return ResolvedHotkey {
                    spec: saved.to_owned(),
                    hotkey,
                    warning,
                    env_override: false,
                };
            }
            Err(err) => {
                let saved_warn =
                    format!("已保存快捷键 {saved:?} 无效（{err}），已回退默认 {DEFAULT_HOTKEY}");
                warning = Some(match warning {
                    Some(prev) => format!("{prev}；{saved_warn}"),
                    None => saved_warn,
                });
            }
        }
    }

    ResolvedHotkey {
        spec: DEFAULT_HOTKEY.to_owned(),
        hotkey: parse_hotkey(DEFAULT_HOTKEY).expect("默认快捷键必须可解析"),
        warning,
        env_override: false,
    }
}

/// 读取环境变量中的快捷键覆盖。
pub fn hotkey_from_env_and_saved(saved_hotkey: Option<&str>) -> ResolvedHotkey {
    resolve_hotkey_with_saved(std::env::var(HOTKEY_ENV).ok().as_deref(), saved_hotkey)
}

/// 底层全局快捷键注册接口，便于在全平台单元测试重绑与回滚状态机。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) trait HotkeyRegistrar {
    fn register_hotkey(&mut self, hotkey: HotKey) -> Result<(), String>;
    fn unregister_hotkey(&mut self, hotkey: HotKey) -> Result<(), String>;
}

/// 运行时重绑快捷键的失败详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RebindError {
    pub message: String,
    /// 新快捷键注册失败后，是否成功恢复了之前的活跃快捷键。
    pub rolled_back: bool,
}

/// 维护单个活跃全局快捷键的注册/重绑/回滚状态机。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) struct HotkeyState<R: HotkeyRegistrar> {
    registrar: R,
    active: Option<HotKey>,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
impl<R: HotkeyRegistrar> HotkeyState<R> {
    pub fn new(registrar: R) -> Self {
        Self {
            registrar,
            active: None,
        }
    }

    #[cfg(test)]
    pub fn active(&self) -> Option<HotKey> {
        self.active
    }

    /// 重绑到 `new_hotkey`；若注册失败则尝试恢复旧快捷键。
    pub fn rebind(&mut self, new_hotkey: HotKey) -> Result<(), RebindError> {
        if self.active == Some(new_hotkey) {
            return Ok(());
        }

        let previous = self.active.take();
        if let Some(old) = previous {
            let _ = self.registrar.unregister_hotkey(old);
        }

        match self.registrar.register_hotkey(new_hotkey) {
            Ok(()) => {
                self.active = Some(new_hotkey);
                Ok(())
            }
            Err(err) => {
                if let Some(old) = previous {
                    match self.registrar.register_hotkey(old) {
                        Ok(()) => {
                            self.active = Some(old);
                            Err(RebindError {
                                message: err,
                                rolled_back: true,
                            })
                        }
                        Err(rollback_err) => Err(RebindError {
                            message: format!("{err}（恢复原快捷键也失败：{rollback_err}）"),
                            rolled_back: false,
                        }),
                    }
                } else {
                    Err(RebindError {
                        message: err,
                        rolled_back: false,
                    })
                }
            }
        }
    }

    pub fn unregister(&mut self) {
        if let Some(active) = self.active.take() {
            let _ = self.registrar.unregister_hotkey(active);
        }
    }
}

/// 生成写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的带引号可执行文件路径。
pub fn format_autostart_command(exe_path: &Path) -> String {
    let raw = exe_path.display().to_string();
    let trimmed = raw.trim().trim_matches('"');
    format!("\"{trimmed}\"")
}

/// 判断注册表中现有的开机自启命令行是否已指向当前可执行文件。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn autostart_value_matches(current_value: Option<&str>, exe_path: &Path) -> bool {
    let expected = format_autostart_command(exe_path);
    current_value.is_some_and(|value| value.trim().eq_ignore_ascii_case(&expected))
}

/// 开机自启的当前生效状态（计划任务与用户注册表项任一存在即视为已开启）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutostartState {
    /// 安装器注册的计划任务 `PyClipboardHistory` 是否存在。
    pub scheduled_task: bool,
    /// 用户注册表 Run 项是否存在且指向当前可执行文件。
    pub run_value: bool,
}

impl AutostartState {
    /// 任一机制生效即视为开机自启已开启。
    pub fn is_enabled(&self) -> bool {
        self.scheduled_task || self.run_value
    }
}

/// 读取当前开机自启状态（计划任务 + 用户注册表项）。
pub fn autostart_state(exe_path: &Path) -> Result<AutostartState, String> {
    imp::autostart_state(exe_path)
}

/// 开关开机自启：开启时写入用户注册表 Run 项；关闭时同时清除 Run 项与计划任务。
pub fn set_autostart(enabled: bool, exe_path: &Path) -> Result<AutostartState, String> {
    imp::set_autostart(enabled, exe_path)
}

/// 启动时是否需要把 Run 项改写为当前可执行文件路径。
///
/// 只有「Run 值存在、非空且与当前 exe 不一致」时才需要改写；
/// 值不存在表示用户从未开启（或已关闭），绝不能重新打开。
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn should_reconcile_autostart(current_value: Option<&str>, exe_path: &Path) -> bool {
    current_value.is_some_and(|value| {
        !value.trim().is_empty() && !autostart_value_matches(Some(value), exe_path)
    })
}

/// 启动时校验开机自启：Run 项指向已移动的便携版 exe 时自动更新路径。
pub fn reconcile_autostart(exe_path: &Path) -> Result<bool, String> {
    imp::reconcile_autostart(exe_path)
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

    /// 当前活跃的快捷键 id（0 表示未注册）。
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    pub(crate) fn hotkey_id(&self) -> u32 {
        self.hotkey_id.load(Ordering::Relaxed)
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
    hotkey_registered: bool,
    hotkey_env_override: bool,
    hotkey_error: Option<String>,
}

impl SystemIntegration {
    /// 安装系统集成；任一组件失败只记录日志，不影响 GUI 启动。
    ///
    /// `saved_hotkey` 来自数据库持久化设置，优先级低于 `PYCLIP_HOTKEY` 环境变量。
    pub fn install(ctx: &Context, saved_hotkey: Option<&str>) -> Self {
        let controller = Arc::new(WindowController::new(ctx.clone()));

        let resolved = hotkey_from_env_and_saved(saved_hotkey);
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
                    "[tray] 托盘图标与菜单已创建（显示主窗口 / 暂停捕获 / 设置… / 清空历史 / 检查更新 / 退出）"
                );
                Some(handle)
            }
            Err(err) => {
                eprintln!("[tray] 创建托盘失败: {err}");
                None
            }
        };

        let mut hotkey_registered = false;
        let mut hotkey_error = None;
        let display_hotkey = format_hotkey_display(&resolved.spec);
        let hotkey = match imp::install_hotkey(Arc::clone(&controller), &resolved.hotkey) {
            Ok((handle, Ok(()))) => {
                controller.set_hotkey_id(resolved.hotkey.id());
                hotkey_registered = true;
                println!("[hotkey] 已注册全局快捷键 {}", resolved.spec);
                Some(handle)
            }
            Ok((handle, Err(err))) => {
                controller.set_hotkey_id(0);
                eprintln!(
                    "[hotkey] 注册 {} 失败: {err}（可能被其他程序占用）；可在设置面板中修改快捷键或通过 {HOTKEY_ENV} 临时覆盖",
                    resolved.spec
                );
                hotkey_error = Some(format!(
                    "快捷键 {display_hotkey} 注册失败（可能已被其他程序占用）：{err}"
                ));
                Some(handle)
            }
            Err(err) => {
                controller.set_hotkey_id(0);
                eprintln!("[hotkey] 初始化全局快捷键管理器失败: {err}");
                hotkey_error = Some(format!("全局快捷键不可用：{err}"));
                None
            }
        };

        Self {
            controller,
            tray,
            hotkey,
            activator,
            hotkey_label: resolved.spec,
            hotkey_registered,
            hotkey_env_override: resolved.env_override,
            hotkey_error,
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
        self.hotkey_registered
    }

    /// 当前活跃快捷键是否由 `PYCLIP_HOTKEY` 环境变量覆盖。
    pub fn hotkey_env_override(&self) -> bool {
        self.hotkey_env_override
    }

    /// 启动或重绑失败时保留的快捷键错误信息。
    pub fn hotkey_error(&self) -> Option<&str> {
        self.hotkey_error.as_deref()
    }

    /// 运行时重新绑定全局快捷键；若新快捷键被占用，自动回滚到先前的有效快捷键。
    ///
    /// 成功返回生效的快捷键文本；失败返回可直接展示给用户的中文错误。
    pub fn rebind_hotkey(&mut self, spec: &str) -> Result<String, String> {
        let trimmed = spec.trim().to_owned();
        let display_new = format_hotkey_display(&trimmed);
        let new_hotkey = validate_user_hotkey(&trimmed)?;

        let Some(handle) = self.hotkey.as_mut() else {
            return Err("当前平台或会话不支持全局快捷键注册".to_owned());
        };

        match handle.rebind(new_hotkey) {
            Ok(()) => {
                self.controller.set_hotkey_id(new_hotkey.id());
                self.hotkey_registered = true;
                // 用户显式设置后，环境变量覆盖提示不再适用。
                self.hotkey_env_override = false;
                self.hotkey_error = None;
                self.hotkey_label = trimmed.clone();
                println!("[hotkey] 已重新绑定全局快捷键 {trimmed}");
                Ok(trimmed)
            }
            Err(err) => {
                if err.rolled_back {
                    self.controller.set_hotkey_id(
                        parse_hotkey(&self.hotkey_label)
                            .map(|hotkey| hotkey.id())
                            .unwrap_or(0),
                    );
                    let display_prev = format_hotkey_display(&self.hotkey_label);
                    Err(format!(
                        "无法注册 {display_new}（可能已被其他程序占用：{}），已保留原快捷键 {display_prev}",
                        err.message
                    ))
                } else {
                    self.controller.set_hotkey_id(0);
                    self.hotkey_registered = false;
                    let msg = format!("无法注册 {display_new}：{}", err.message);
                    self.hotkey_error = Some(msg.clone());
                    Err(msg)
                }
            }
        }
    }

    /// 注销全局快捷键。
    pub fn unregister_hotkey(&mut self) {
        if let Some(handle) = self.hotkey.take() {
            handle.unregister();
            self.controller.set_hotkey_id(0);
            if self.hotkey_registered {
                self.hotkey_registered = false;
                println!("[hotkey] 已注销全局快捷键 {}", self.hotkey_label);
            }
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
        let resolved = resolve_hotkey_with_saved(Some("ctrl+alt+shift+f9"), None);
        assert_eq!(resolved.spec, "ctrl+alt+shift+f9");
        assert!(resolved.warning.is_none());

        let fallback = resolve_hotkey_with_saved(Some("not-a-hotkey"), None);
        assert_eq!(fallback.spec, DEFAULT_HOTKEY);
        assert!(fallback.warning.is_some());

        let empty = resolve_hotkey_with_saved(Some("   "), None);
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
        assert_eq!(pause_menu_label(false), "暂停捕获");
        assert_eq!(pause_menu_label(true), "恢复捕获");
        assert_eq!(tray_tooltip(false), TRAY_TOOLTIP_ACTIVE);
        assert_eq!(tray_tooltip(true), TRAY_TOOLTIP_PAUSED);
    }

    #[test]
    fn formats_hotkey_display_in_title_case() {
        assert_eq!(format_hotkey_display(DEFAULT_HOTKEY), "Ctrl+Alt+V");
        assert_eq!(
            format_hotkey_display("  ctrl + alt + shift + f9 "),
            "Ctrl+Alt+Shift+F9"
        );
        assert_eq!(format_hotkey_display("SUPER+KeyV"), "Super+V");
        assert_eq!(
            format_hotkey_display("control+option+space"),
            "Ctrl+Alt+Space"
        );
        assert_eq!(
            format_hotkey_display("Ctrl+Shift+PageUp"),
            "Ctrl+Shift+PageUp"
        );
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

        assert_eq!(controller.hotkey_id(), 0);
        controller.set_hotkey_id(42);
        assert_eq!(controller.hotkey_id(), 42);
    }

    #[test]
    fn saved_hotkey_and_env_precedence() {
        let saved_only = resolve_hotkey_with_saved(None, Some("Ctrl+Shift+V"));
        assert_eq!(saved_only.spec, "Ctrl+Shift+V");
        assert!(!saved_only.env_override);
        assert!(saved_only.warning.is_none());

        let env_wins = resolve_hotkey_with_saved(Some("Alt+F9"), Some("Ctrl+Shift+V"));
        assert_eq!(env_wins.spec, "Alt+F9");
        assert!(env_wins.env_override);
        assert!(env_wins.warning.is_none());

        let invalid_env_falls_back_to_saved =
            resolve_hotkey_with_saved(Some("not-valid"), Some("Ctrl+Shift+V"));
        assert_eq!(invalid_env_falls_back_to_saved.spec, "Ctrl+Shift+V");
        assert!(!invalid_env_falls_back_to_saved.env_override);
        assert!(invalid_env_falls_back_to_saved.warning.is_some());

        let invalid_saved_falls_back_to_default = resolve_hotkey_with_saved(None, Some("V"));
        assert_eq!(invalid_saved_falls_back_to_default.spec, DEFAULT_HOTKEY);
        assert!(!invalid_saved_falls_back_to_default.env_override);
        assert!(invalid_saved_falls_back_to_default.warning.is_some());
    }

    #[test]
    fn validate_user_hotkey_requires_modifier() {
        assert!(validate_user_hotkey("Ctrl+Alt+V").is_ok());
        assert!(validate_user_hotkey("Shift+F8").is_ok());
        assert!(validate_user_hotkey("V").is_err());
        assert!(validate_user_hotkey("   ").is_err());
    }

    #[test]
    fn autostart_command_formatting_and_matching() {
        let path = Path::new(r"C:\Program Files\PyClipboardHistory\PyClipboardHistory.exe");
        let cmd = format_autostart_command(path);
        assert_eq!(
            cmd,
            r#""C:\Program Files\PyClipboardHistory\PyClipboardHistory.exe""#
        );
        assert!(autostart_value_matches(Some(&cmd), path));
        assert!(autostart_value_matches(Some(&cmd.to_lowercase()), path));
        assert!(!autostart_value_matches(
            Some(r#""D:\OldFolder\PyClipboardHistory.exe""#),
            path
        ));
        assert!(!autostart_value_matches(None, path));
    }

    #[test]
    fn autostart_state_enabled_when_either_mechanism_present() {
        let mut state = AutostartState::default();
        assert!(!state.is_enabled());
        state.scheduled_task = true;
        assert!(state.is_enabled());
        state.scheduled_task = false;
        state.run_value = true;
        assert!(state.is_enabled());
    }

    #[test]
    fn reconcile_only_rewrites_existing_mismatched_run_value() {
        let path = Path::new(r"C:\Apps\PyClipboardHistory.exe");
        // 用户从未开启或已关闭：绝不因校验而重新打开。
        assert!(!should_reconcile_autostart(None, path));
        assert!(!should_reconcile_autostart(Some("   "), path));
        // 已指向当前 exe：无需改写。
        assert!(!should_reconcile_autostart(
            Some(r#""C:\Apps\PyClipboardHistory.exe""#),
            path
        ));
        // 指向已移动的旧路径：需要同步。
        assert!(should_reconcile_autostart(
            Some(r#""D:\Old\PyClipboardHistory.exe""#),
            path
        ));
    }

    struct MockRegistrar {
        occupied: Vec<HotKey>,
        registered: Vec<HotKey>,
    }

    impl MockRegistrar {
        fn new(occupied: Vec<HotKey>) -> Self {
            Self {
                occupied,
                registered: Vec::new(),
            }
        }
    }

    impl HotkeyRegistrar for MockRegistrar {
        fn register_hotkey(&mut self, hotkey: HotKey) -> Result<(), String> {
            if self.occupied.contains(&hotkey) {
                return Err("HotKey already registered".to_owned());
            }
            self.registered.push(hotkey);
            Ok(())
        }

        fn unregister_hotkey(&mut self, hotkey: HotKey) -> Result<(), String> {
            self.registered.retain(|&item| item != hotkey);
            Ok(())
        }
    }

    #[test]
    fn hotkey_state_rebinds_and_rolls_back_on_conflict() {
        let hk_a = parse_hotkey("Ctrl+Alt+V").unwrap();
        let hk_b = parse_hotkey("Ctrl+Shift+V").unwrap();
        let hk_occupied = parse_hotkey("Ctrl+Alt+C").unwrap();

        let mut state = HotkeyState::new(MockRegistrar::new(vec![hk_occupied]));
        assert!(state.rebind(hk_a).is_ok());
        assert_eq!(state.active(), Some(hk_a));
        assert_eq!(state.registrar.registered, vec![hk_a]);

        // 绑定到被占用的快捷键时必须回滚到原来的快捷键。
        let err = state.rebind(hk_occupied).unwrap_err();
        assert!(err.rolled_back);
        assert_eq!(state.active(), Some(hk_a));
        assert_eq!(state.registrar.registered, vec![hk_a]);

        // 绑定到空闲快捷键成功，并注销旧快捷键。
        assert!(state.rebind(hk_b).is_ok());
        assert_eq!(state.active(), Some(hk_b));
        assert_eq!(state.registrar.registered, vec![hk_b]);

        // 绑定到同一快捷键是空操作。
        assert!(state.rebind(hk_b).is_ok());
        assert_eq!(state.registrar.registered, vec![hk_b]);

        state.unregister();
        assert_eq!(state.active(), None);
        assert!(state.registrar.registered.is_empty());
    }

    #[test]
    fn hotkey_state_recovers_after_initial_conflict() {
        let hk_occupied = parse_hotkey("Ctrl+Alt+V").unwrap();
        let hk_free = parse_hotkey("Ctrl+Shift+V").unwrap();

        let mut state = HotkeyState::new(MockRegistrar::new(vec![hk_occupied]));
        let err = state.rebind(hk_occupied).unwrap_err();
        assert!(!err.rolled_back);
        assert_eq!(state.active(), None);

        assert!(state.rebind(hk_free).is_ok());
        assert_eq!(state.active(), Some(hk_free));
    }
}
