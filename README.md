# PyClipboardHistory

纯 Rust 原生实现的 Windows 剪贴板历史管理器，使用 eframe/egui 绘制界面，不依赖 Tauri、Electron 或内嵌 WebView。

旧版 Electron（React + Electron）与更早的 Python（pywebview）实现已从当前代码树移除，仅保留在 git 提交历史中；当前仓库只维护 Rust 版本。数据库 schema 与旧版兼容，可直接沿用 `~/.pyclipboard-history/` 下的现有历史数据。

## 特性

- 文本 / 图片剪贴板捕获，MD5 去重，重复内容提升时间戳
- 历史列表：分页加载、滚动加载更多、虚拟化渲染
- 筛选：全部 / 文本 / 图片 / 收藏；收藏、删除、单击回贴
- 搜索：子串（FTS5 trigram）、拼音全拼 / 首字母、typo 模糊兜底
- 图片：PNG 原图 + 200px WebP 缩略图、失败回滚、孤儿文件清理
- 窗口：420×800、置顶、无边框、跳过任务栏、跟随鼠标弹出、失焦隐藏、暗色跟随系统、中文 IME
- 系统集成：系统托盘（Show / Quit）、`Ctrl+Alt+V` 全局快捷键、单实例、退出清理与 WAL checkpoint

## 快速开始

前置要求：Windows 10/11、Rust stable MSVC 工具链（`rust-version = 1.85`，已验证 1.97.0）。

```powershell
cd rust
cargo run -p pyclip-app                         # 使用默认数据库启动
cargo run -p pyclip-app -- --db D:\tmp\qa.db    # 使用临时数据库
cargo test --workspace
```

Portable 打包（在仓库根目录执行）：

```powershell
pwsh -File rust/scripts/package.ps1
# 产物：rust/dist/PyClipboardHistory.exe（日期版本，静态 CRT）
```

详细构建、CLI 参数、数据兼容、系统行为与已知限制见 [`rust/README.md`](rust/README.md)。

## 数据位置

默认数据库为 `~/.pyclipboard-history/storage/clipboard.db`（即 `C:\Users\<你>\.pyclipboard-history\storage\clipboard.db`），图片位于同目录下的 `images/` 与 `images/thumbnails/`。

如果机器上仍安装着旧 Electron 版，不要与 Rust 版同时运行剪贴板捕获，避免重复写入同一数据库。

## 项目结构

```
rust/
├── core/               # pyclip-core：数据库、剪贴板监听、图片管线、搜索
├── app/                # pyclip-app：GUI、托盘、快捷键、单实例
└── scripts/package.ps1 # portable 打包脚本
```

## 版本与发布

发布版本采用日期时间格式 `yyyyMMdd-HHmmss`，打包脚本会自动写入 exe 的 `FileVersion` / `ProductVersion` 资源。Release 页面：<https://github.com/ID-VerNe/PyClipboardHistory/releases>。

## 许可证

MIT
