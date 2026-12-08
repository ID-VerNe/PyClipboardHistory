//! 打包用 Windows 资源：嵌入应用图标与版本信息。
//!
//! 图标 `assets/icon.ico` 复用仓库 `py_clipboard_history/assets/icon.ico`
//! （由 `resources/icon.png` 多尺寸生成），来源见 `rust/README.md`。
//! 仅在 Windows 主机上编译资源代码；缺少 Windows SDK `rc.exe` 等工具时只输出
//! `cargo:warning`，不阻断构建，保证 `cargo build` 与打包脚本不会因此失败。

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(windows)]
    embed_windows_resources();
}

#[cfg(windows)]
fn embed_windows_resources() {
    // 交叉编译到非 Windows 目标时不嵌入资源。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_owned());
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

    if let Err(err) = res.compile() {
        println!("cargo:warning=嵌入 Windows 图标/版本资源失败（继续构建）: {err}");
    }
}
