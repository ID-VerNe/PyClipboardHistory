//! Win32 原生窗口与平台行为：扩展样式、置顶、按鼠标位置落位、前台焦点与自动粘贴、
//! HTTPS 链接校验打开以及剪贴板写回封装。
//!
//! egui 的 `ViewportBuilder` 只能表达一部分窗口属性；任务栏样式、像素级定位、
//! 前台焦点恢复与 `Ctrl+V` 自动粘贴、安全链接校验（仅允许 `https://`）需通过本模块补齐。

/// 原生窗口诊断信息，用于日志与 PR 中的实测记录。
#[derive(Debug, Clone, Copy)]
pub struct WindowDiagnostics {
    /// 最终窗口矩形：`(x, y, width, height)`，物理像素。
    pub rect: (i32, i32, i32, i32),
    /// 扩展样式 `GWL_EXSTYLE`。
    pub ex_style: u32,
    /// 窗口样式 `GWL_STYLE`。
    pub style: u32,
    /// 鼠标位置：`(x, y)`，物理像素。
    pub cursor: (i32, i32),
    /// 当前显示器工作区：`(x, y, width, height)`，物理像素。
    pub work_area: (i32, i32, i32, i32),
    /// 算法计算出的左上角。
    pub placed: (i32, i32),
    /// 窗口所在显示器的 DPI（96 表示 100%）。
    pub dpi: u32,
    /// 是否已通过 `ITaskbarList::DeleteTab` 请求从任务栏移除。
    pub taskbar_removed: bool,
}

const WS_EX_TOPMOST_BIT: u32 = 0x0000_0008;
const WS_EX_TOOLWINDOW_BIT: u32 = 0x0000_0080;
const WS_EX_APPWINDOW_BIT: u32 = 0x0004_0000;
const WS_CAPTION_BITS: u32 = 0x00C0_0000;

impl WindowDiagnostics {
    pub fn has_topmost(&self) -> bool {
        self.ex_style & WS_EX_TOPMOST_BIT != 0
    }

    pub fn has_toolwindow(&self) -> bool {
        self.ex_style & WS_EX_TOOLWINDOW_BIT != 0
    }

    pub fn has_appwindow(&self) -> bool {
        self.ex_style & WS_EX_APPWINDOW_BIT != 0
    }

    pub fn has_caption(&self) -> bool {
        self.style & WS_CAPTION_BITS != 0
    }
}

#[cfg(windows)]
struct CursorPlacement {
    cursor: (i32, i32),
    work_area: (i32, i32, i32, i32),
    placed: (i32, i32),
}

/// 强制 `WS_EX_TOOLWINDOW` / `WS_EX_TOPMOST`、清除 `WS_EX_APPWINDOW` 与 `WS_CAPTION`，
/// 并在样式发生变化或要求强制刷新时触发 `SWP_FRAMECHANGED`。
#[cfg(windows)]
fn enforce_shell_styles(
    hwnd: windows::Win32::Foundation::HWND,
    force_frame_refresh: bool,
) -> std::io::Result<bool> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SetWindowLongPtrW, SetWindowPos, WS_CAPTION, WS_EX_APPWINDOW,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };

    unsafe {
        let mut changed = false;

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        // 工具窗口 + 置顶，并清掉 winit 设置或重新加回的 WS_EX_APPWINDOW，避免被任务栏接纳。
        let wanted_ex = (ex_style | WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) & !WS_EX_APPWINDOW.0;
        if wanted_ex != ex_style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted_ex as isize);
            changed = true;
        }

        // 无边框窗口：确保不残留标题栏样式（WS_CAPTION = WS_BORDER | WS_DLGFRAME）。
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let wanted_style = style & !WS_CAPTION.0;
        if wanted_style != style {
            SetWindowLongPtrW(hwnd, GWL_STYLE, wanted_style as isize);
            changed = true;
        }

        if changed || force_frame_refresh {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )
            .map_err(io_error)?;
        }

        Ok(changed)
    }
}

/// 将窗口定位到光标所在显示器的工作区内（居中、收敛），保持置顶且不激活。
#[cfg(windows)]
fn place_window_near_cursor<F>(
    hwnd: windows::Win32::Foundation::HWND,
    fallback_work_area: F,
) -> std::io::Result<CursorPlacement>
where
    F: FnOnce() -> crate::placement::WorkArea,
{
    use std::mem::size_of;

    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowRect, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SetWindowPos,
    };

    unsafe {
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).map_err(io_error)?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;

        let mut cursor = POINT::default();
        GetCursorPos(&mut cursor).map_err(io_error)?;

        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };

        let work_area = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            crate::placement::WorkArea::new(
                info.rcWork.left,
                info.rcWork.top,
                info.rcWork.right - info.rcWork.left,
                info.rcWork.bottom - info.rcWork.top,
            )
        } else {
            fallback_work_area()
        };

        let placed = crate::placement::compute_initial_position(
            (cursor.x, cursor.y),
            (width, height),
            work_area,
        );

        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            placed.0,
            placed.1,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE,
        )
        .map_err(io_error)?;

        Ok(CursorPlacement {
            cursor: (cursor.x, cursor.y),
            work_area: (work_area.x, work_area.y, work_area.width, work_area.height),
            placed,
        })
    }
}

/// 强制 `WS_EX_TOPMOST` / `WS_EX_TOOLWINDOW`，并把窗口定位到鼠标附近的工作区内。
#[cfg(windows)]
pub fn apply_shell_behavior(hwnd: isize) -> std::io::Result<WindowDiagnostics> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    let hwnd = HWND(hwnd as *mut core::ffi::c_void);

    enforce_shell_styles(hwnd, true)?;

    let placement = place_window_near_cursor(hwnd, || unsafe {
        crate::placement::WorkArea::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    })?;

    unsafe {
        let mut final_rect = RECT::default();
        GetWindowRect(hwnd, &mut final_rect).map_err(io_error)?;

        // 仅清理样式位不足以撤下资源管理器已创建的任务栏按钮，必须显式 DeleteTab。
        let taskbar_removed = match remove_taskbar_entry(hwnd.0 as isize) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("[window] 从任务栏移除窗口失败: {err}");
                false
            }
        };

        Ok(WindowDiagnostics {
            rect: (
                final_rect.left,
                final_rect.top,
                final_rect.right - final_rect.left,
                final_rect.bottom - final_rect.top,
            ),
            ex_style: GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32,
            style: GetWindowLongPtrW(hwnd, GWL_STYLE) as u32,
            cursor: placement.cursor,
            work_area: placement.work_area,
            placed: placement.placed,
            dpi: GetDpiForWindow(hwnd),
            taskbar_removed,
        })
    }
}

/// 每帧校正窗口样式：winit 在窗口事件（显示、主题切换等）后会重设样式，
/// 导致 `WS_EX_TOOLWINDOW` / 无 `WS_CAPTION` 的设定被还原，这里做幂等补丁。
///
/// 返回是否发生了实际修改。
#[cfg(windows)]
pub fn ensure_window_flags(hwnd: isize) -> std::io::Result<bool> {
    use windows::Win32::Foundation::HWND;

    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    let changed = enforce_shell_styles(hwnd, false)?;
    if changed {
        // 样式被重置后任务栏可能需要重新移除。
        if let Err(err) = remove_taskbar_entry(hwnd.0 as isize) {
            eprintln!("[window] 重新应用后从任务栏移除窗口失败: {err}");
        }
    }
    Ok(changed)
}

/// `CoInitializeEx` 在 COM 已按其他套间模式初始化时返回的错误码，非致命。
#[cfg(windows)]
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

/// 通过 `ITaskbarList::DeleteTab` 把窗口从任务栏移除。
///
/// 实测仅清除 `WS_EX_APPWINDOW` 不足以让资源管理器撤下已经创建的任务栏按钮，
/// 必须在窗口显示后由本进程显式调用 `DeleteTab`。COM 初始化或接口调用失败
/// 只返回错误供调用方记录，不 panic。
#[cfg(windows)]
pub fn remove_taskbar_entry(hwnd: isize) -> std::io::Result<()> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let initialized = hr.is_ok();
        // RPC_E_CHANGED_MODE 表示 COM 已被其他套间初始化，仍可继续创建对象。
        if !initialized && hr.0 != RPC_E_CHANGED_MODE {
            return Err(std::io::Error::other(format!(
                "CoInitializeEx 失败 (0x{:08X})",
                hr.0
            )));
        }

        let result = CoCreateInstance::<_, ITaskbarList>(
            &TaskbarList,
            None::<&windows::core::IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
        .and_then(|taskbar: ITaskbarList| {
            taskbar.HrInit()?;
            taskbar.DeleteTab(HWND(hwnd as *mut core::ffi::c_void))
        });

        if initialized {
            CoUninitialize();
        }

        result.map_err(io_error)
    }
}

#[cfg(windows)]
fn io_error(err: windows::core::Error) -> std::io::Error {
    std::io::Error::other(err)
}

/// 把窗口放到光标附近（居中、收敛到工作区），保持置顶且不激活。
///
/// 供托盘、快捷键与第二实例唤起窗口时复用；尺寸沿用当前窗口矩形。
#[cfg(windows)]
pub fn position_near_cursor(hwnd: isize) -> std::io::Result<(i32, i32)> {
    use windows::Win32::Foundation::HWND;

    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    let placement =
        place_window_near_cursor(hwnd, || crate::placement::WorkArea::new(0, 0, 1920, 1040))?;
    Ok(placement.placed)
}

/// 查询窗口当前是否可见（显示/隐藏状态机的真值）。
#[cfg(windows)]
pub fn is_window_visible(hwnd: isize) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    if hwnd == 0 {
        return false;
    }
    unsafe { IsWindowVisible(HWND(hwnd as *mut core::ffi::c_void)).as_bool() }
}

/// 过滤前台窗口句柄：忽略空句柄与本应用主窗口自身句柄。
pub(crate) fn filter_foreground_hwnd(candidate: isize, ignore_hwnd: isize) -> Option<isize> {
    if candidate == 0 || candidate == ignore_hwnd {
        None
    } else {
        Some(candidate)
    }
}

/// 记录当前外部前台窗口句柄（忽略本应用主窗口自身）。
#[cfg(windows)]
pub fn capture_foreground_window(ignore_hwnd: isize) -> Option<isize> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow};

    unsafe {
        let fg = GetForegroundWindow();
        let raw = filter_foreground_hwnd(fg.0 as isize, ignore_hwnd)?;
        if IsWindow(Some(HWND(raw as *mut core::ffi::c_void))).as_bool() {
            Some(raw)
        } else {
            None
        }
    }
}

/// 在后台轻量线程中恢复先前前台窗口焦点并发送模拟 `Ctrl+V`。
///
/// 绝不阻塞 `eframe` UI 线程；目标窗口无效、焦点恢复被拒绝或 UIPI 提权边界拦截时
/// 会静默回退并记录日志，剪贴板内容仍保持可用。
#[cfg(windows)]
pub fn spawn_auto_paste(target_hwnd: isize) {
    if target_hwnd == 0 {
        return;
    }
    let result = std::thread::Builder::new()
        .name("pyclip-auto-paste".to_owned())
        .spawn(move || match restore_focus_and_paste(target_hwnd) {
            Ok(()) => println!("[paste] 已恢复焦点并发送自动粘贴（hwnd=0x{target_hwnd:X}）"),
            Err(err) => eprintln!("[paste] 自动粘贴已跳过（仅保留剪贴板内容）: {err}"),
        });
    if let Err(err) = result {
        eprintln!("[paste] 启动自动粘贴线程失败（仅保留剪贴板内容）: {err}");
    }
}

#[cfg(windows)]
fn restore_focus_and_paste(target_hwnd: isize) -> std::io::Result<()> {
    use std::mem::size_of;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
        VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU,
        VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsWindow, SetForegroundWindow,
    };

    const HIDE_SETTLE_DELAY: Duration = Duration::from_millis(40);
    const FOCUS_SETTLE_DELAY: Duration = Duration::from_millis(30);
    const MODIFIER_WAIT_TIMEOUT: Duration = Duration::from_millis(300);
    const MODIFIER_POLL_INTERVAL: Duration = Duration::from_millis(10);

    const MODIFIER_KEYS: [VIRTUAL_KEY; 11] = [
        VK_CONTROL,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_MENU,
        VK_LMENU,
        VK_RMENU,
        VK_SHIFT,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LWIN,
        VK_RWIN,
    ];
    const RELEASE_KEYS: [VIRTUAL_KEY; 8] = [
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LMENU,
        VK_RMENU,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LWIN,
        VK_RWIN,
    ];

    let target = HWND(target_hwnd as *mut core::ffi::c_void);

    // 等待本应用面板完成隐藏，避免与 winit 的 Visible(false) 竞态。
    std::thread::sleep(HIDE_SETTLE_DELAY);

    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return Err(std::io::Error::other("目标窗口已关闭或句柄无效"));
        }

        // 等待用户松开 Ctrl / Alt / Shift / Win，避免 Ctrl+1..0 或全局快捷键残留修饰键。
        let deadline = Instant::now() + MODIFIER_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            let any_pressed = MODIFIER_KEYS
                .iter()
                .any(|&vk| GetAsyncKeyState(i32::from(vk.0)) < 0);
            if !any_pressed {
                break;
            }
            std::thread::sleep(MODIFIER_POLL_INTERVAL);
        }

        // 若超时后仍有修饰键处于按下状态，显式补发抬起事件防止合成畸形组合键。
        let mut release_inputs = Vec::new();
        for &vk in &RELEASE_KEYS {
            if GetAsyncKeyState(i32::from(vk.0)) < 0 {
                release_inputs.push(key_input(vk, KEYEVENTF_KEYUP));
            }
        }
        if !release_inputs.is_empty() {
            let _ = SendInput(&release_inputs, size_of::<INPUT>() as i32);
        }

        if !SetForegroundWindow(target).as_bool() {
            return Err(std::io::Error::other(
                "SetForegroundWindow 失败（可能受前台焦点限制或提权窗口隔离）",
            ));
        }

        std::thread::sleep(FOCUS_SETTLE_DELAY);

        if GetForegroundWindow() != target {
            return Err(std::io::Error::other(
                "焦点未落回目标窗口（可能受提权窗口隔离或窗口切换影响）",
            ));
        }

        let paste_inputs = [
            key_input(VK_CONTROL, KEYBD_EVENT_FLAGS(0)),
            key_input(VK_V, KEYBD_EVENT_FLAGS(0)),
            key_input(VK_V, KEYEVENTF_KEYUP),
            key_input(VK_CONTROL, KEYEVENTF_KEYUP),
        ];
        let sent = SendInput(&paste_inputs, size_of::<INPUT>() as i32);
        if sent != paste_inputs.len() as u32 {
            return Err(std::io::Error::other(format!(
                "SendInput 仅发送 {sent}/{} 个按键事件（可能被 UIPI 拦截）",
                paste_inputs.len()
            )));
        }
    }

    Ok(())
}

#[cfg(windows)]
fn key_input(
    vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS,
) -> windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT};

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 进程启动至今的毫秒数（用于冷启动测量）。
#[cfg(windows)]
pub fn process_age_ms() -> Option<u128> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    unsafe {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .ok()?;

        let created =
            (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        // FILETIME 起点 1601-01-01；这里换算成 Unix 纪元后的 100ns 计数。
        let epoch_offset = 116_444_736_000_000_000_u64;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
            / 100
            + u128::from(epoch_offset);
        Some(now.saturating_sub(u128::from(created)) / 10_000)
    }
}

/// 非 Windows 平台不提供原生窗口行为。
#[cfg(not(windows))]
pub fn apply_shell_behavior(_hwnd: isize) -> std::io::Result<WindowDiagnostics> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "原生窗口行为仅支持 Windows",
    ))
}

#[cfg(not(windows))]
pub fn ensure_window_flags(_hwnd: isize) -> std::io::Result<bool> {
    Ok(false)
}

#[cfg(not(windows))]
pub fn remove_taskbar_entry(_hwnd: isize) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub fn position_near_cursor(_hwnd: isize) -> std::io::Result<(i32, i32)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "窗口定位仅支持 Windows",
    ))
}

#[cfg(not(windows))]
pub fn is_window_visible(_hwnd: isize) -> bool {
    false
}

#[cfg(not(windows))]
pub fn process_age_ms() -> Option<u128> {
    None
}

#[cfg(not(windows))]
pub fn capture_foreground_window(_ignore_hwnd: isize) -> Option<isize> {
    None
}

#[cfg(not(windows))]
pub fn spawn_auto_paste(_target_hwnd: isize) {}

/// 校验准备交给系统打开的链接：仅允许合法的 `https://` URL，
/// 拒绝非 HTTPS 协议、本地路径、UNC 路径、`@` userinfo、反斜杠、空白与控制字符。
pub fn validate_open_url(url: &str) -> Result<&str, String> {
    if url.is_empty() {
        return Err("拒绝打开空链接".to_owned());
    }
    if url
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace() || c == '\\')
    {
        return Err("拒绝打开包含控制字符、空白或反斜杠的链接".to_owned());
    }
    const HTTPS_PREFIX: &[u8] = b"https://";
    if url.len() <= HTTPS_PREFIX.len()
        || !url.as_bytes()[..HTTPS_PREFIX.len()].eq_ignore_ascii_case(HTTPS_PREFIX)
    {
        return Err("仅允许打开 https:// 链接".to_owned());
    }
    let after_scheme = &url[HTTPS_PREFIX.len()..];
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("链接缺少主机名".to_owned());
    }
    if authority.contains('@') {
        return Err("拒绝打开包含用户信息（@）的链接".to_owned());
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, suffix)) = rest.split_once(']') else {
            return Err("链接中的 IPv6 主机格式无效".to_owned());
        };
        if ipv6.is_empty() {
            return Err("链接缺少主机名".to_owned());
        }
        if let Some(port) = suffix.strip_prefix(':') {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err("链接端口格式无效".to_owned());
            }
        } else if !suffix.is_empty() {
            return Err("链接主机格式无效".to_owned());
        }
        ipv6
    } else if let Some((host_part, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err("链接端口格式无效".to_owned());
        }
        host_part
    } else {
        authority
    };
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return Err("链接主机名无效".to_owned());
    }
    Ok(url)
}

/// 在系统默认浏览器中打开 URL（用于更新横幅“查看发布页”）。
#[cfg(windows)]
pub fn open_url(url: &str) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};

    let url = validate_open_url(url)?;
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let result = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if result.0 as isize <= 32 {
            return Err(format!(
                "ShellExecuteW 打开链接失败（返回值 {}）",
                result.0 as isize
            ));
        }
    }
    Ok(())
}

/// 将文件路径列表以 `CF_HDROP` 与 `DROPEFFECT_COPY` 写入系统剪贴板（仅 Windows 支持）。
pub fn write_files_to_clipboard(paths: &[String]) -> Result<(), String> {
    pyclip_core::write_files_to_clipboard(paths)
}

/// 将纯文本与可选的 `HTML Format` / `Rich Text Format` 原子写入系统剪贴板
/// （非 Windows 或无富文本负载时回退 `arboard::Clipboard::set_text`）。
pub fn write_rich_text_to_clipboard(
    plain: &str,
    html: Option<&str>,
    rtf: Option<&str>,
) -> Result<(), String> {
    pyclip_core::write_rich_text_to_clipboard(plain, html, rtf)
}

#[cfg(not(windows))]
pub fn open_url(url: &str) -> Result<(), String> {
    validate_open_url(url)?;
    Err("打开链接仅支持 Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{filter_foreground_hwnd, validate_open_url};

    #[test]
    fn filter_foreground_ignores_null_and_own_hwnd() {
        assert_eq!(filter_foreground_hwnd(0, 100), None);
        assert_eq!(filter_foreground_hwnd(100, 100), None);
        assert_eq!(filter_foreground_hwnd(200, 100), Some(200));
        assert_eq!(filter_foreground_hwnd(200, 0), Some(200));
    }

    #[test]
    fn validate_open_url_accepts_valid_https_urls() {
        let valid = [
            "https://github.com/ID-VerNe/PyClipboardHistory/releases/tag/v2026.1225.120000",
            "HTTPS://github.com/ID-VerNe/PyClipboardHistory/releases/latest",
            "Https://github.com:443/ID-VerNe/PyClipboardHistory/releases?page=1#top",
            "https://[::1]:8443/release",
        ];
        for url in valid {
            assert_eq!(validate_open_url(url).expect("合法 HTTPS URL 应通过"), url);
        }
    }

    #[test]
    fn validate_open_url_rejects_unsafe_schemes_paths_and_chars() {
        let invalid = [
            "",
            "http://github.com/ID-VerNe/PyClipboardHistory/releases",
            "file:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "ms-msdt:/id",
            "audit-scheme://payload",
            r"\\host\share\payload.exe",
            r"C:\Windows\System32\calc.exe",
            "c:/windows/notepad.exe",
            "https://",
            "https:///path",
            "https://?query=1",
            "https://:443/path",
            "https://github.com:abc/path",
            "https://user@github.com/ID-VerNe/PyClipboardHistory/releases",
            "https://user:pass@github.com/ID-VerNe/PyClipboardHistory/releases",
            r"https://github.com\ID-VerNe\PyClipboardHistory",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases ",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\t",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\n",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\r",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\0",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\x1f",
            "https://github.com/ID-VerNe/PyClipboardHistory/releases\x7f",
        ];
        for url in invalid {
            assert!(
                validate_open_url(url).is_err(),
                "expected unsafe URL to be rejected: {url:?}"
            );
        }
    }
}
