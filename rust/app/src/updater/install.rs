//! 便携版 exe 自替换安装：结束当前进程后由隐藏的 PowerShell 辅助脚本覆盖并重启。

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

/// 辅助替换脚本始终以 ASCII 编写，避免 Windows PowerShell 5.1 的编码探测问题。
pub fn apply_script_source() -> &'static str {
    r#"param(
    [Parameter(Mandatory = $true)][int]$WaitPid,
    [Parameter(Mandatory = $true)][string]$Target,
    [Parameter(Mandatory = $true)][string]$Staged
)
$ErrorActionPreference = 'SilentlyContinue'
$deadline = (Get-Date).AddSeconds(60)
while ((Get-Process -Id $WaitPid -ErrorAction SilentlyContinue) -and ((Get-Date) -lt $deadline)) {
    Start-Sleep -Milliseconds 100
}
Start-Sleep -Milliseconds 200
$deadline = (Get-Date).AddSeconds(30)
while ((Get-Date) -lt $deadline) {
    if (-not (Test-Path -LiteralPath $Staged)) { break }
    try {
        Copy-Item -LiteralPath $Staged -Destination $Target -Force -ErrorAction Stop
        Start-Process -FilePath $Target
        Remove-Item -LiteralPath $Staged -Force -ErrorAction SilentlyContinue
        break
    } catch {
        Start-Sleep -Milliseconds 200
    }
}
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#
}

/// 预检当前 exe 所在目录是否可写（便携版放到 Program Files 等只读位置时提前报错）。
fn ensure_target_writable(target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| "无法确定当前程序所在目录".to_owned())?;
    let probe = parent.join(format!(
        ".pyclip-update-write-test-{}.tmp",
        std::process::id()
    ));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(format!(
            "当前程序所在目录不可写（{}）：{err}；请手动下载更新或移动到可写目录",
            parent.display()
        )),
    }
}

/// 启动辅助脚本：等待当前进程退出后，用 `staged` 覆盖 `target` 并重新启动。
///
/// 成功只代表辅助脚本已拉起；调用方随后应立即正常退出应用。
#[cfg(windows)]
pub fn apply_update(staged: &Path, target: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if !staged.is_file() {
        return Err(format!("暂存的更新文件不存在: {}", staged.display()));
    }
    ensure_target_writable(target)?;
    let script_dir = staged
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| updates_dir(&app_data_dir()));
    std::fs::create_dir_all(&script_dir).map_err(|err| format!("创建更新脚本目录失败: {err}"))?;
    let script_path = script_dir.join("apply-update.ps1");
    std::fs::write(&script_path, apply_script_source())
        .map_err(|err| format!("写入更新辅助脚本失败: {err}"))?;

    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script_path)
        .arg("-WaitPid")
        .arg(std::process::id().to_string())
        .arg("-Target")
        .arg(target)
        .arg("-Staged")
        .arg(staged)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .map_err(|err| format!("启动更新辅助脚本失败: {err}"))?;
    println!("[update] 已启动更新辅助脚本（pid={}）", child.id());
    Ok(())
}

#[cfg(not(windows))]
pub fn apply_update(_staged: &Path, _target: &Path) -> Result<(), String> {
    Err("自动更新安装仅支持 Windows 便携版".to_owned())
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
    fn apply_script_waits_copies_and_restarts() {
        let script = apply_script_source();
        assert!(script.contains("WaitPid"));
        assert!(script.contains("Get-Process -Id $WaitPid"));
        assert!(script.contains("Copy-Item -LiteralPath $Staged -Destination $Target"));
        assert!(script.contains("Start-Process -FilePath $Target"));
        assert!(script.contains("Remove-Item -LiteralPath $PSCommandPath"));
        assert!(script.is_ascii(), "辅助脚本必须保持纯 ASCII");
    }

    #[test]
    fn apply_update_rejects_missing_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("missing.exe");
        let target = dir.path().join("target.exe");
        let err = apply_update(&staged, &target).expect_err("缺少暂存文件必须失败");
        assert!(err.contains("不存在"), "unexpected error: {err}");
    }
}
