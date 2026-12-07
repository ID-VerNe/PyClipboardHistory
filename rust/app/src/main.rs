//! PyClipboardHistory 的桌面应用入口。
//!
//! 当前仅打印核心库版本，用于验证 workspace 构建与依赖链路；
//! GUI、剪贴板捕获与托盘等能力将在后续步骤接入。

fn main() {
    println!("PyClipboardHistory (Rust) v{}", pyclip_core::version());
    println!("脚手架阶段：GUI 尚未实现，详见 issue #2。");
}
