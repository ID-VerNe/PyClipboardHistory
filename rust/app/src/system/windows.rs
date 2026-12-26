//! Windows 专属系统集成实现：命名互斥量、激活窗口、托盘与全局快捷键。

use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HANDLE, HINSTANCE, HWND,
    LPARAM, LRESULT, SetLastError, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, PostMessageW, RegisterClassW,
    WM_APP, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use super::{
    MENU_CHECK_UPDATES, MENU_CLEAR_HISTORY, MENU_QUIT, MENU_SETTINGS, MENU_SHOW, MENU_TOGGLE_PAUSE,
    SystemEvent, WindowController, pause_menu_label, tray_tooltip,
};

/// 单实例互斥量名称（会话内唯一，与 `--db` 无关）。
const INSTANCE_MUTEX: PCWSTR = w!("Local\\PyClipboardHistory.Rust.SingleInstance");
/// 首实例的隐藏激活窗口类名。
const ACTIVATOR_CLASS: PCWSTR = w!("PyClipboardHistoryActivator");
/// 第二实例发往激活窗口的自定义消息。
const ACTIVATOR_MESSAGE: u32 = WM_APP + 1;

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

/// 创建托盘图标与 Show / Pause capture / Settings / Clear History / Check for Updates / Quit 菜单，并安装事件处理器。
pub fn install_tray(controller: Arc<WindowController>) -> Result<TrayHandle, String> {
    let show = MenuItem::with_id(MENU_SHOW, "Show", true, None);
    let pause_item = CheckMenuItem::with_id(
        MENU_TOGGLE_PAUSE,
        pause_menu_label(false),
        true,
        false,
        None,
    );
    let settings = MenuItem::with_id(MENU_SETTINGS, "Settings...", true, None);
    let clear_history = MenuItem::with_id(MENU_CLEAR_HISTORY, "Clear History", true, None);
    let check_updates = MenuItem::with_id(MENU_CHECK_UPDATES, "Check for Updates", true, None);
    let separator = PredefinedMenuItem::separator();
    let quit = MenuItem::with_id(MENU_QUIT, "Quit", true, None);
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

/// 全局快捷键句柄；Drop 时自动注销（底层窗口销毁即解除注册）。
pub struct HotkeyHandle {
    manager: GlobalHotKeyManager,
    hotkey: HotKey,
}

impl HotkeyHandle {
    /// 显式注销快捷键。
    pub fn unregister(self) {
        let _ = self.manager.unregister(self.hotkey);
    }
}

/// 注册全局快捷键并安装事件处理器。
pub fn install_hotkey(
    controller: Arc<WindowController>,
    hotkey: &HotKey,
) -> Result<HotkeyHandle, String> {
    let manager =
        GlobalHotKeyManager::new().map_err(|err| format!("创建快捷键管理器失败: {err}"))?;
    manager.register(*hotkey).map_err(|err| format!("{err}"))?;

    let id = hotkey.id();
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.id() == id && event.state() == HotKeyState::Pressed {
            controller.push(SystemEvent::HotkeyPressed);
        }
    }));

    Ok(HotkeyHandle {
        manager,
        hotkey: *hotkey,
    })
}
