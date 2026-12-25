//! 打包用 Windows 资源：嵌入应用图标与版本信息。
//!
//! 图标资源自包含在 `assets/` 下（`icon.ico` 为多尺寸 Windows 图标）；
//! 旧版 Electron/Python 实现已从当前树移除，资产来源说明见 `rust/README.md`。
//! 仅在 Windows 主机上编译资源代码；缺少 Windows SDK `rc.exe` 等工具时只输出
//! `cargo:warning`，不阻断构建，保证 `cargo build` 与打包脚本不会因此失败。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // 自动发布工作流通过该环境变量注入时间戳版本（yyyy.MMdd.HHmmss）。
    println!("cargo:rerun-if-env-changed=PYCLIP_RELEASE_VERSION");
    // 兼容旧打包脚本变量名（yyyyMMdd-HHmmss）。
    println!("cargo:rerun-if-env-changed=PYCLIP_BUILD_VERSION");

    #[cfg(windows)]
    embed_windows_resources();
}

#[cfg(windows)]
fn embed_windows_resources() {
    // 交叉编译到非 Windows 目标时不嵌入资源。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = release_version();

    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "PyClipboardHistory");
    res.set(
        "FileDescription",
        "PyClipboardHistory (Rust native clipboard history)",
    );
    res.set("ProductVersion", &version);
    res.set("FileVersion", &version);
    res.set("OriginalFilename", "PyClipboardHistory.exe");
    res.set("LegalCopyright", "MIT License");
    // 固定版本字段必须是 4 个 16 位数值；时间戳版本的时分秒字段按 HHmm 截断，
    // 与发布工作流计算的 PE 版本保持一致。
    let fixed = fixed_file_version(&version);
    res.set_version_info(winres::VersionInfo::FILEVERSION, fixed);
    res.set_version_info(winres::VersionInfo::PRODUCTVERSION, fixed);

    if let Err(err) = res.compile() {
        println!("cargo:warning=嵌入 Windows 图标/版本资源失败（继续构建）: {err}");
    }
}

fn release_version() -> String {
    for key in ["PYCLIP_RELEASE_VERSION", "PYCLIP_BUILD_VERSION"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned())
}

/// 将 `yyyy.MMdd.HHmmss`（或任意 `a.b.c`）编码为 PE `FILEVERSION` 的 4×16 位数值。
fn fixed_file_version(version: &str) -> u64 {
    let mut parts = [0u64; 4];
    for (slot, piece) in parts.iter_mut().zip(version.split('.')) {
        let digits: String = piece.chars().take_while(char::is_ascii_digit).collect();
        *slot = digits.parse().unwrap_or(0);
    }
    if parts[2] > u64::from(u16::MAX) {
        parts[2] /= 100;
        parts[3] = 0;
    }
    for part in &mut parts {
        *part = (*part).min(u64::from(u16::MAX));
    }
    (parts[0] << 48) | (parts[1] << 32) | (parts[2] << 16) | parts[3]
}
