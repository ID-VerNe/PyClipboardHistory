# rust/ — PyClipboardHistory 原生重写

本目录是 PyClipboardHistory 的**纯 Rust 原生实现**（不使用 Tauri，不内嵌 WebView），
与仓库根目录现有的 Electron 版（`src/`）并行开发，最终目标是替代 Electron 版。

## 目录结构

```
rust/
├── Cargo.toml        # Cargo workspace（resolver = "2"）
├── rustfmt.toml      # rustfmt 配置（edition 2024）
├── core/             # pyclip-core：核心逻辑库
│   ├── Cargo.toml
│   └── src/lib.rs
└── app/              # pyclip-app：桌面应用可执行入口
    ├── Cargo.toml
    └── src/main.rs
```

- `pyclip-core`：与 GUI 无关的核心逻辑，后续承载数据库、剪贴板捕获、图片处理与搜索。
- `pyclip-app`：GUI 外壳与可执行入口，依赖 `pyclip-core`。

## 构建与测试

在 `rust/` 目录下执行：

```powershell
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

cargo 侧使用 `resolver = "2"`，Rust edition 为 2024（需要 Rust 1.85+，本项目验证于 1.97）。

## 当前状态

**仅完成 Step 1 脚手架**：

- Cargo workspace 与两个 member crate 可独立构建、测试；
- `pyclip-core` 提供 `version()` 与一个单元测试，验证测试链路；
- `pyclip-app` 仅打印版本号，尚无 GUI；
- 未引入任何第三方依赖，也**未改动 Electron 版代码**。

## 后续步骤

功能实现（GUI、SQLite/FTS5、剪贴板捕获、托盘与全局快捷键、图片、搜索等）
按跟踪 issue 分步推进，详见：
<https://github.com/ID-VerNe/PyClipboardHistory/issues/2>。
