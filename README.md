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
- 系统集成：系统托盘（Show / Quit）、`Ctrl+Alt+V` 全局快捷键、单实例、退出清理与 WAL checkpoint；安装版默认注册登录时启动的计划任务（可在安装向导中取消）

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
# 产物：rust/dist/PyClipboardHistory.exe（UTC+8 时间戳版本，静态 CRT）
```

详细构建、CLI 参数、数据兼容、系统行为与已知限制见 [`rust/README.md`](rust/README.md)。

## 数据位置

默认数据库为 `~/.pyclipboard-history/storage/clipboard.db`（即 `C:\Users\<你>\.pyclipboard-history\storage\clipboard.db`），图片位于同目录下的 `images/` 与 `images/thumbnails/`。

如果机器上仍安装着旧 Electron 版，不要与 Rust 版同时运行剪贴板捕获，避免重复写入同一数据库。

## 项目结构

```
rust/
├── core/               # pyclip-core：数据库、剪贴板监听、图片管线、搜索
├── app/                # pyclip-app：GUI、托盘、快捷键、单实例、自动更新
└── scripts/package.ps1 # 本地 portable 打包脚本
scripts/
└── generate_update_manifest.py # 生成并签名 update.json
installer/
└── PyClipboardHistory.iss # Inno Setup 安装器脚本（per-user setup.exe）
.github/workflows/
├── ci.yml              # fmt / clippy / test
└── release.yml         # 推送 master 自动构建、签名并发布 Release
```

## 版本与自动发布

- 版本号采用 UTC+8 时间戳 `yyyy.MMdd.HHmmss`（如 `2026.1225.180733`），Tag 为 `v<version>`。
- 每次推送到 `master`（或手动触发 `Release` 工作流）都会自动计算版本、执行 fmt/clippy/test、以静态 CRT 构建 exe、使用 Inno Setup 生成安装器与 portable zip，并用仓库 Secret `UPDATE_SIGNING_KEY`（Ed25519 私钥）签名生成 `SHA256SUMS` / `SHA256SUMS.sig` / `update.json`，随后发布 GitHub Release。
- Release 资产：`PyClipboardHistory-<version>-setup.exe`（Inno Setup 安装包，需管理员权限，默认按当前用户安装到 `%LOCALAPPDATA%\Programs\PyClipboardHistory`，并默认注册登录时启动的计划任务 `PyClipboardHistory`（最高权限、允许电池启动，安装时可取消勾选；卸载时自动删除），更新器下载对象；若检测到旧版 per-user 安装会自动清理其卸载项与开始菜单快捷方式）、`PyClipboardHistory-<version>-portable-x64.zip`（免安装便携包，含 exe、图标与文档）、`SHA256SUMS`、`SHA256SUMS.sig`、`update.json`。
- 版本号通过编译期环境变量 `PYCLIP_RELEASE_VERSION` 注入；本地构建回退到 `rust/Cargo.toml` 的 workspace 版本。

## 应用内自动更新

- 应用启动约 8 秒后自动检查，之后每 6 小时检查一次；托盘右键菜单亦可选 **Check for Updates** 手动检查；错误横幅可点“重试”。
- 更新源优先使用签名清单 `releases/latest/download/update.json`：内置 Ed25519 公钥（`rust/app/src/updater/feed.rs`）验证签名后才信任版本号与 SHA-256；仅当清单不可用（网络错误 / 非 2xx）时才回退 GitHub API，并且仍强制校验 `SHA256SUMS` 与签名，验签失败不会降级。
- 发现新版本后在后台自动下载（24 小时内最多自动下载一次），下载到 `.part` 后校验大小与 SHA-256，校验通过才转为 `.exe` 安装器；点击“安装并重启”后以 `/VERYSILENT /SP- /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS /NORESTART` 拉起 Inno Setup 安装器并退出当前进程，由安装器替换文件并自动重启新版本（与 `abdm-rs` 相同的安装器更新流程）。安装器需要管理员权限，更新器通过 `ShellExecuteW("runas")` 启动：由计划任务提权启动的应用直接静默更新，普通权限启动时会弹出一次 UAC 授权。
- 忽略某个版本后 72 小时内不再提示；下载失败 30 分钟后最多自动重试一次。
- 状态保存在 `%LOCALAPPDATA%\PyClipboardHistory\update-state.json`，下载缓存位于同目录 `updates/`；可用环境变量 `PYCLIP_DISABLE_UPDATE=1` 禁用检查，`PYCLIP_UPDATE_DIR` 覆盖数据目录。
- 命令行 `pyclip-app --check-update` 可无头检查一次并输出结果（退出码 0 成功 / 1 失败）。
- 安全约束：仓库 Secret `UPDATE_SIGNING_KEY` 仅存于 GitHub，禁止写入仓库；轮换密钥时必须同时更新 Secret 与 `feed.rs` 中的 `EMBEDDED_PUBLIC_KEY_B64`，并保持签名上下文 `PyClipboardHistory release ` 与 `scripts/generate_update_manifest.py` 一致。

Release 页面：<https://github.com/ID-VerNe/PyClipboardHistory/releases>。

## 许可证

MIT
