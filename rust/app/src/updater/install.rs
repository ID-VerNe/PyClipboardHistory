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
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub const INSTALLER_ARGS: [&str; 5] = [
    "/VERYSILENT",
    "/SP-",
    "/CLOSEAPPLICATIONS",
    "/RESTARTAPPLICATIONS",
    "/NORESTART",
];

/// 校验暂存安装器的存在性与 SHA-256 摘要（必须与签名清单一致）。
fn verify_staged_installer(installer: &Path, expected_sha256: &str) -> Result<(), String> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("更新清单中的 SHA-256 非法，拒绝启动安装器".to_owned());
    }
    if !installer.is_file() {
        return Err(format!("暂存的安装器不存在: {}", installer.display()));
    }
    let actual = super::download::sha256_file(installer)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "暂存的安装器 SHA-256 校验失败（可能已被篡改）：期望 {expected}，实际 {actual}"
        ));
    }
    Ok(())
}

/// 以标准用户权限拉起已下载的 Inno Setup 安装器（静默安装并自动重启更新后的应用）。
///
/// 启动前会重新计算暂存安装器的 SHA-256 并与签名清单中的期望摘要比对，防止文件被篡改或替换；
/// 仅以普通用户权限启动（不使用 `runas` 提权）。
/// 成功只代表安装器进程已启动；调用方随后应立即正常退出应用，让安装器替换文件。
pub fn launch_installer(installer: &Path, expected_sha256: &str) -> Result<(), String> {
    verify_staged_installer(installer, expected_sha256)?;
    spawn_installer(installer)
}

#[cfg(windows)]
fn spawn_installer(installer: &Path) -> Result<(), String> {
    std::process::Command::new(installer)
        .args(INSTALLER_ARGS)
        .spawn()
        .map_err(|err| format!("启动更新安装器失败: {err}"))?;
    println!("[update] 已以标准用户权限启动更新安装器");
    Ok(())
}

#[cfg(not(windows))]
fn spawn_installer(_installer: &Path) -> Result<(), String> {
    Err("自动更新安装仅支持 Windows".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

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
        let err = launch_installer(&staged, &"0".repeat(64)).expect_err("缺少安装器必须失败");
        assert!(err.contains("不存在"), "unexpected error: {err}");
    }

    #[test]
    fn launch_installer_rejects_modified_installer_file() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("PyClipboardHistory-setup.exe");
        let original = b"signed installer payload";
        std::fs::write(&staged, original).unwrap();
        let expected_sha256 = sha256_hex(original);

        // Simulate tampering / swapping the staged installer before launch.
        std::fs::write(&staged, b"tampered installer payload").unwrap();

        let err = launch_installer(&staged, &expected_sha256)
            .expect_err("被篡改的安装器必须因 SHA-256 不匹配被拒绝");
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
    }

    #[test]
    fn launch_installer_rejects_invalid_expected_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("PyClipboardHistory-setup.exe");
        std::fs::write(&staged, b"installer payload").unwrap();

        let err = launch_installer(&staged, "invalid-digest").expect_err("非法 SHA-256 必须失败");
        assert!(err.contains("SHA-256"), "unexpected error: {err}");
    }
}
