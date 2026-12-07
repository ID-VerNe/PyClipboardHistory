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
│   └── src/          # Db/FTS5、剪贴板监听、图片管线
└── app/              # pyclip-app：桌面应用可执行入口
    ├── Cargo.toml
    ├── assets/       # 图标资源（托盘）
    └── src/          # GUI、平台集成（托盘 / 快捷键 / 单实例）
```

- `pyclip-core`：与 GUI 无关的核心逻辑（数据库、剪贴板捕获、图片处理与搜索）。
- `pyclip-app`：GUI 外壳与可执行入口，依赖 `pyclip-core`。
- `app/assets/icon.png`：复制自仓库根目录 `resources/icon.png`（Electron 版应用图标），
  通过 `include_bytes!` 编进二进制，供托盘使用；修改图标时请同步两处。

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

Step 1–7 已完成（GUI、SQLite/FTS5、文本与图片剪贴板监听、搜索/筛选/收藏/删除、
文本与图片回贴、缩略图、托盘与全局快捷键、单实例与退出清理）。

- 托盘菜单：`Show` / `Quit`；左键单击托盘图标显示窗口，右键弹出菜单。
- 全局快捷键：默认 `Ctrl+Alt+V` 切换窗口；被占用（例如 Electron 版正在运行）时
  记录日志并禁用，不影响启动。测试/诊断可用 `PYCLIP_HOTKEY` 覆盖，例如：
  `$env:PYCLIP_HOTKEY = "ctrl+alt+shift+v"`。
- 单实例：同一产品全局唯一（与 `--db` 无关）；重复启动会唤起首实例窗口并以 0 退出。
- `--probe` 不参与单实例，可与 GUI 同时运行。
- 关闭窗口（Alt+F4 / 关闭）与托盘 Quit 都会停止监听、checkpoint 数据库、
  注销快捷键并移除托盘图标后退出。

## 后续步骤

按跟踪 issue 分步推进，详见：
<https://github.com/ID-VerNe/PyClipboardHistory/issues/2>。
