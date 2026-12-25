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
/// 成功只代表安装器进程已启动；调用方随后应立即正常退出应用，让安装器替换文件。
#[cfg(windows)]
pub fn launch_installer(installer: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if !installer.is_file() {
        return Err(format!("暂存的安装器不存在: {}", installer.display()));
    }
    let child = Command::new(installer)
        .args(INSTALLER_ARGS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("启动更新安装器失败: {err}"))?;
    println!("[update] 已启动更新安装器（pid={}）", child.id());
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
