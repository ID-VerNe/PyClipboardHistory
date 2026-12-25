//! Inno Setup 安装器静默安装：拉起已下载的 `*-setup.exe` 后由调用方退出当前进程。

use std::path::{Path, PathBuf};

/// 更新器数据目录（`update-state.json` 与 `updates/` 的父目录）。
///
/// 默认 `%LOCALAPPDATA%\PyClipboardHistory`；设置 `PYCLIP_UPDATE_DIR` 可覆盖（测试/诊断）。
pub fn app_data_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("PYCLIP_UPDATE_DIR") {
        let custom = PathBuf::from(custom);
        if !custom.as_os_str().is_empty() {
            return custom;
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("PyClipboardHistory");
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        return PathBuf::from(home).join(".pyclipboard-history");
    }
    std::env::temp_dir().join("PyClipboardHistory")
}

/// 更新状态文件路径。
pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update-state.json")
}

/// 下载暂存目录。
pub fn updates_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("updates")
}

/// Inno Setup 静默安装参数：关闭所有交互、替换正在运行的应用，并由安装器重启应用。
pub const INSTALLER_ARGS: [&str; 5] = [
    "/VERYSILENT",
    "/SP-",
    "/CLOSEAPPLICATIONS",
    "/RESTARTAPPLICATIONS",
    "/NORESTART",
];

/// 拉起已下载的 Inno Setup 安装器（静默安装并自动重启更新后的应用）。
///
/// 安装器需要管理员权限注册开机自启计划任务；`runas` 会在当前进程未提权时
/// 触发 UAC 提权，当前进程已提权（例如由计划任务启动）时则直接静默启动。
/// 成功只代表安装器进程已启动；调用方随后应立即正常退出应用，让安装器替换文件。
#[cfg(windows)]
pub fn launch_installer(installer: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{PCWSTR, w};

    if !installer.is_file() {
        return Err(format!("暂存的安装器不存在: {}", installer.display()));
    }
    let file: Vec<u16> = installer
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let params: Vec<u16> = INSTALLER_ARGS
        .join(" ")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        let hint = if code == 5 {
            "（可能缺少管理员权限或取消了 UAC 授权）"
        } else {
            ""
        };
        return Err(format!(
            "启动更新安装器失败（ShellExecuteW 返回 {code}）{hint}"
        ));
    }
    println!("[update] 已启动更新安装器（runas）");
    Ok(())
}

#[cfg(not(windows))]
pub fn launch_installer(_installer: &Path) -> Result<(), String> {
    Err("自动更新安装仅支持 Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_layout_is_stable() {
        let base = Path::new("C:/base");
        assert_eq!(state_path(base), base.join("update-state.json"));
        assert_eq!(updates_dir(base), base.join("updates"));
    }

    #[test]
    fn installer_args_run_silently_and_restart_app() {
        assert_eq!(
            INSTALLER_ARGS,
            [
                "/VERYSILENT",
                "/SP-",
                "/CLOSEAPPLICATIONS",
                "/RESTARTAPPLICATIONS",
                "/NORESTART",
            ]
        );
    }

    #[test]
    fn launch_installer_rejects_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("missing-setup.exe");
        let err = launch_installer(&staged).expect_err("缺少安装器必须失败");
        assert!(err.contains("不存在"), "unexpected error: {err}");
    }
}
