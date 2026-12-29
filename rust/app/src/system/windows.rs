//! Windows 专属系统集成实现：命名互斥量、激活窗口、托盘与全局快捷键。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, GetLastError, HANDLE,
    HINSTANCE, HWND, LPARAM, LRESULT, SetLastError, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
    REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW,
    RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, PostMessageW, RegisterClassW,
    WM_APP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use super::{
    AutostartState, HotkeyRegistrar, HotkeyState, MENU_CHECK_UPDATES, MENU_CLEAR_HISTORY,
    MENU_QUIT, MENU_SETTINGS, MENU_SHOW, MENU_TOGGLE_PAUSE, RebindError, SystemEvent,
    WindowController, autostart_value_matches, format_autostart_command, pause_menu_label,
    should_reconcile_autostart, tray_tooltip,
};

/// 单实例互斥量名称（会话内唯一，与 `--db` 无关）。
const INSTANCE_MUTEX: PCWSTR = w!("Local\\PyClipboardHistory.Rust.SingleInstance");
/// 首实例的隐藏激活窗口类名。
const ACTIVATOR_CLASS: PCWSTR = w!("PyClipboardHistoryActivator");
/// 第二实例发往激活窗口的自定义消息。
const ACTIVATOR_MESSAGE: u32 = WM_APP + 1;
/// Windows 用户级开机自启注册表路径。
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Windows 开机自启注册表值名。
const AUTOSTART_VALUE_W: PCWSTR = w!("PyClipboardHistory");
/// 旧版管理员安装器注册的计划任务名（保留用于升级迁移与清理）。
const AUTOSTART_TASK_NAME: &str = "PyClipboardHistory";
/// 计划任务在注册表中的树节点（用于无管理员权限判定任务是否存在）。
const AUTOSTART_TASK_KEY: PCWSTR = w!(
    "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Schedule\\TaskCache\\Tree\\PyClipboardHistory"
);
/// 创建子进程时不弹控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static ACTIVATOR_CONTROLLER: OnceLock<Weak<WindowController>> = OnceLock::new();

/// 单实例互斥量守卫；Drop 时释放句柄。
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// 尝试成为首实例。
    ///
    /// - `Ok(Some(guard))`：当前进程是首实例；
    /// - `Ok(None)`：已有实例在运行（互斥量已存在）；
    /// - `Err(_)`：创建互斥量失败（调用方可继续运行）。
    pub fn acquire() -> Result<Option<Self>, String> {
        unsafe {
            SetLastError(ERROR_SUCCESS);
            let handle = CreateMutexW(None, false, INSTANCE_MUTEX)
                .map_err(|err| format!("CreateMutexW 失败: {err}"))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                Ok(None)
            } else {
                Ok(Some(Self { handle }))
            }
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 通知已运行的首实例唤起窗口；最多等待约 2 秒等待其激活窗口就绪。
pub fn signal_existing_instance() -> bool {
    for attempt in 0..20 {
        unsafe {
            if let Ok(hwnd) = FindWindowW(ACTIVATOR_CLASS, PCWSTR::null()) {
                match PostMessageW(Some(hwnd), ACTIVATOR_MESSAGE, WPARAM(0), LPARAM(0)) {
                    Ok(()) => return true,
                    Err(err) => eprintln!("[instance] PostMessageW 通知首实例失败: {err}"),
                }
            }
        }
        if attempt < 19 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    false
}

/// 隐藏的激活窗口；第二实例通过它向首实例发消息。
pub struct ActivatorHandle {
    hwnd: isize,
}

impl Drop for ActivatorHandle {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = DestroyWindow(HWND(self.hwnd as *mut core::ffi::c_void));
            }
            self.hwnd = 0;
        }
    }
}

/// 创建激活窗口并登记控制器弱引用。
pub fn create_activator(controller: Weak<WindowController>) -> Result<ActivatorHandle, String> {
    let _ = ACTIVATOR_CONTROLLER.set(controller);

    unsafe {
        let module =
            GetModuleHandleW(None).map_err(|err| format!("GetModuleHandleW 失败: {err}"))?;
        let instance = HINSTANCE(module.0);

        let class = WNDCLASSW {
            lpfnWndProc: Some(activator_proc),
            lpszClassName: ACTIVATOR_CLASS,
            hInstance: instance,
            ..Default::default()
        };
        // 类名在进程内唯一；重复注册（例如测试多次创建）不算错误。
        if RegisterClassW(&class) == 0 {
            let err = std::io::Error::last_os_error();
            eprintln!("[instance] RegisterClassW 返回 0（可能已注册）: {err}");
        }

        let hwnd = CreateWindowExW(
            Default::default(),
            ACTIVATOR_CLASS,
            w!("PyClipboardHistoryActivator"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|err| format!("CreateWindowExW 失败: {err}"))?;

        Ok(ActivatorHandle {
            hwnd: hwnd.0 as isize,
        })
    }
}

unsafe extern "system" fn activator_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == ACTIVATOR_MESSAGE {
        if let Some(controller) = ACTIVATOR_CONTROLLER.get().and_then(Weak::upgrade) {
            controller.push(SystemEvent::SecondInstance);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 托盘图标句柄；Drop 时由 tray-icon 移除图标。
pub struct TrayHandle {
    icon: TrayIcon,
    pause_item: CheckMenuItem,
}

impl TrayHandle {
    /// 同步托盘菜单勾选状态、文案与悬停提示。
    pub fn set_paused(&self, paused: bool) {
        self.pause_item.set_checked(paused);
        self.pause_item.set_text(pause_menu_label(paused));
        if let Err(err) = self.icon.set_tooltip(Some(tray_tooltip(paused))) {
            eprintln!("[tray] 更新托盘提示失败: {err}");
        }
    }
}

/// 创建托盘图标与中文托盘菜单，并安装事件处理器。
pub fn install_tray(controller: Arc<WindowController>) -> Result<TrayHandle, String> {
    let show = MenuItem::with_id(MENU_SHOW, "显示主窗口", true, None);
    let pause_item = CheckMenuItem::with_id(
        MENU_TOGGLE_PAUSE,
        pause_menu_label(false),
        true,
        false,
        None,
    );
    let settings = MenuItem::with_id(MENU_SETTINGS, "设置…", true, None);
    let clear_history = MenuItem::with_id(MENU_CLEAR_HISTORY, "清空历史", true, None);
    let check_updates = MenuItem::with_id(MENU_CHECK_UPDATES, "检查更新", true, None);
    let separator = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id(MENU_QUIT, "退出", true, None);
    let menu = Menu::with_items(&[
        &show,
        &pause_item,
        &settings,
        &clear_history,
        &check_updates,
        &separator,
        &quit,
    ])
    .map_err(|err| format!("创建托盘菜单失败: {err}"))?;

    let icon = load_icon()?;
    let tray = TrayIconBuilder::new()
        .with_icon(icon)
        .with_tooltip(tray_tooltip(false))
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .map_err(|err| format!("创建托盘图标失败: {err}"))?;

    let tray_controller = Arc::clone(&controller);
    TrayIconEvent::set_event_handler(Some(move |event| {
        let activate = matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        );
        if activate {
            tray_controller.push(SystemEvent::TrayActivate);
        }
    }));

    MenuEvent::set_event_handler(Some(move |event: MenuEvent| match event.id.as_ref() {
        MENU_SHOW => controller.push(SystemEvent::TrayActivate),
        MENU_SETTINGS => controller.push(SystemEvent::OpenSettings),
        MENU_CLEAR_HISTORY => controller.push(SystemEvent::ClearHistory),
        MENU_TOGGLE_PAUSE => controller.push(SystemEvent::TogglePause),
        MENU_CHECK_UPDATES => controller.push(SystemEvent::CheckUpdates),
        MENU_QUIT => controller.push(SystemEvent::Quit),
        _ => {}
    }));

    Ok(TrayHandle {
        icon: tray,
        pause_item,
    })
}

/// 解码并缩放托盘图标（仓库 `resources/icon.png` 的自包含副本）。
fn load_icon() -> Result<tray_icon::Icon, String> {
    const ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");
    let image = image::load_from_memory(ICON_PNG)
        .map_err(|err| format!("解码托盘图标失败: {err}"))?
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (width, height) = image.dimensions();
    tray_icon::Icon::from_rgba(image.into_raw(), width, height)
        .map_err(|err| format!("转换托盘图标失败: {err}"))
}

impl HotkeyRegistrar for GlobalHotKeyManager {
    fn register_hotkey(&mut self, hotkey: HotKey) -> Result<(), String> {
        self.register(hotkey).map_err(|err| format!("{err}"))
    }

    fn unregister_hotkey(&mut self, hotkey: HotKey) -> Result<(), String> {
        self.unregister(hotkey).map_err(|err| format!("{err}"))
    }
}

/// 全局快捷键句柄；即使首次注册冲突也保留管理器，支持运行时重新绑定。
pub struct HotkeyHandle {
    state: HotkeyState<GlobalHotKeyManager>,
}

impl HotkeyHandle {
    /// 运行时重绑快捷键；若新快捷键注册失败则自动回滚旧快捷键。
    pub fn rebind(&mut self, hotkey: HotKey) -> Result<(), RebindError> {
        self.state.rebind(hotkey)
    }

    /// 显式注销当前活跃快捷键。
    pub fn unregister(mut self) {
        self.state.unregister();
    }
}

/// 创建快捷键管理器、安装事件处理器，并尝试注册初始快捷键。
///
/// 若初始快捷键冲突，仍返回 `Ok((handle, Err(msg)))`，以便后续在设置页中直接重绑。
pub fn install_hotkey(
    controller: Arc<WindowController>,
    hotkey: &HotKey,
) -> Result<(HotkeyHandle, Result<(), String>), String> {
    let manager =
        GlobalHotKeyManager::new().map_err(|err| format!("创建快捷键管理器失败: {err}"))?;

    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state() == HotKeyState::Pressed {
            let active_id = controller.hotkey_id();
            if active_id != 0 && event.id() == active_id {
                controller.push(SystemEvent::HotkeyPressed);
            }
        }
    }));

    let mut state = HotkeyState::new(manager);
    let initial = state.rebind(*hotkey).map_err(|err| err.message);
    Ok((HotkeyHandle { state }, initial))
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// 读取当前 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\PyClipboardHistory` 字符串值。
fn read_run_command() -> Result<Option<String>, String> {
    let mut byte_len = 0u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            AUTOSTART_VALUE_W,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    status
        .ok()
        .map_err(|err| format!("读取开机自启注册表项失败: {err}"))?;
    if byte_len == 0 {
        return Ok(Some(String::new()));
    }

    let mut buffer = vec![0u16; (byte_len as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            AUTOSTART_VALUE_W,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut byte_len),
        )
    };
    status
        .ok()
        .map_err(|err| format!("读取开机自启注册表值失败: {err}"))?;
    let unit_len = (byte_len as usize) / 2;
    let slice = &buffer[..unit_len.min(buffer.len())];
    let trimmed = match slice.iter().position(|&unit| unit == 0) {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    Ok(Some(String::from_utf16_lossy(trimmed)))
}

/// 写入或删除用户级 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 自启项。
fn write_run_value(enabled: bool, exe_path: &Path) -> Result<(), String> {
    if enabled {
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        status
            .ok()
            .map_err(|err| format!("打开开机自启注册表键失败: {err}"))?;
        let _guard = RegKeyGuard(hkey);

        let command = format_autostart_command(exe_path);
        let wide: Vec<u16> = OsStr::new(&command)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let bytes: Vec<u8> = wide.into_iter().flat_map(u16::to_le_bytes).collect();
        let status = unsafe { RegSetValueExW(hkey, AUTOSTART_VALUE_W, None, REG_SZ, Some(&bytes)) };
        status
            .ok()
            .map_err(|err| format!("写入开机自启注册表项失败: {err}"))?;
        Ok(())
    } else {
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status
            .ok()
            .map_err(|err| format!("打开开机自启注册表键失败: {err}"))?;
        let _guard = RegKeyGuard(hkey);

        let status = unsafe { RegDeleteValueW(hkey, AUTOSTART_VALUE_W) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status
            .ok()
            .map_err(|err| format!("删除开机自启注册表项失败: {err}"))?;
        Ok(())
    }
}

/// 查询旧版安装器注册的计划任务 `PyClipboardHistory` 是否存在。
///
/// 直接读取任务计划程序的注册表树，避免 `schtasks /Query` 把「查询失败」误判为「任务不存在」。
fn autostart_task_exists() -> Result<bool, String> {
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            AUTOSTART_TASK_KEY,
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    status
        .ok()
        .map_err(|err| format!("读取计划任务注册表失败: {err}"))?;
    let _guard = RegKeyGuard(hkey);
    Ok(true)
}

/// 删除安装器注册的计划任务；失败时返回可读错误（需要管理员权限）。
fn delete_autostart_task() -> Result<(), String> {
    let output = std::process::Command::new("schtasks")
        .args(["/Delete", "/TN", AUTOSTART_TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("无法执行 schtasks 删除计划任务 {AUTOSTART_TASK_NAME}：{err}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() && stdout.trim().is_empty() {
        output.status.to_string()
    } else {
        let combined = format!("{} {}", stdout.trim(), stderr.trim());
        combined.trim().to_owned()
    };
    Err(format!(
        "删除计划任务 {AUTOSTART_TASK_NAME} 失败（可能需要以管理员身份运行）：{detail}"
    ))
}

/// 读取当前开机自启状态：计划任务或用户注册表项任一存在即视为已开启。
pub fn autostart_state(exe_path: &Path) -> Result<AutostartState, String> {
    let current = read_run_command()?;
    Ok(AutostartState {
        scheduled_task: autostart_task_exists()?,
        run_value: autostart_value_matches(current.as_deref(), exe_path),
    })
}

/// 开关开机自启：开启时写入 Run 项（并尽力移除旧版计划任务）；关闭时同时清理 Run 项与旧版计划任务并复核结果。
pub fn set_autostart(enabled: bool, exe_path: &Path) -> Result<AutostartState, String> {
    if enabled {
        write_run_value(true, exe_path)?;
        if autostart_task_exists()? {
            match delete_autostart_task() {
                Ok(()) => {
                    println!(
                        "[autostart] 已移除旧版提权计划任务 {AUTOSTART_TASK_NAME} 并切换为用户级自启"
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[autostart] 已写入用户级自启项，但未能移除旧版计划任务 {AUTOSTART_TASK_NAME}: {err}"
                    );
                }
            }
        }
        return autostart_state(exe_path);
    }

    write_run_value(false, exe_path)?;
    // 关闭必须让两种机制都失效；旧版计划任务删除失败要明确报错而不是静默成功。
    if autostart_task_exists()? {
        delete_autostart_task()?;
    }
    if autostart_task_exists()? {
        return Err(format!(
            "计划任务 {AUTOSTART_TASK_NAME} 仍然存在，可能需要在「任务计划程序」中手动删除"
        ));
    }
    autostart_state(exe_path)
}

/// 启动时校验开机自启：Run 项指向已移动的便携版 exe 时自动更新路径；
/// 若检测到旧版提权计划任务 `PyClipboardHistory`，则补齐用户级 Run 项并尽力移除旧任务。
pub fn reconcile_autostart(exe_path: &Path) -> Result<bool, String> {
    let current = read_run_command()?;
    let mut updated = false;
    if should_reconcile_autostart(current.as_deref(), exe_path) {
        write_run_value(true, exe_path)?;
        updated = true;
    }
    if autostart_task_exists()? {
        if !updated && !autostart_value_matches(current.as_deref(), exe_path) {
            write_run_value(true, exe_path)?;
            updated = true;
        }
        match delete_autostart_task() {
            Ok(()) => {
                println!(
                    "[autostart] 已将旧版提权计划任务 {AUTOSTART_TASK_NAME} 迁移为用户级注册表自启"
                );
            }
            Err(err) => {
                eprintln!(
                    "[autostart] 检测到旧版计划任务 {AUTOSTART_TASK_NAME} 但当前权限无法自动删除（可在「任务计划程序」中手动删除，或以管理员身份运行后在设置中关闭自启）: {err}"
                );
            }
        }
    }
    Ok(updated)
}
