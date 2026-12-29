# PyClipboardHistory

纯 Rust 原生实现的 Windows 剪贴板历史管理器，使用 eframe/egui 绘制界面，不依赖 Tauri、Electron 或内嵌 WebView。

旧版 Electron（React + Electron）与更早的 Python（pywebview）实现已从当前代码树移除，仅保留在 git 提交历史中；当前仓库只维护 Rust 版本。数据库 schema 与旧版兼容，可直接沿用 `~/.pyclipboard-history/` 下的现有历史数据。

## 特性

- **多类型剪贴板捕获与富文本**：支持文本（同时捕获可选的 `HTML Format` 与 `Rich Text Format` 富文本负载，单格式上限 2 MiB，超限时平滑回退纯文本）、图片与 Windows 原生文件/文件夹路径（`CF_HDROP`），捕获优先级为文件 > 图片 > 文本；TEXT / FILES 以 MD5 去重（FILES 带域前缀避免与纯文本路径碰撞）、IMAGE 以像素签名去重；文件回贴时校验路径存在性并强制 `DROPEFFECT_COPY` 复制语义
- **历史列表、异步回贴与悬停预览**：轻量摘要投影（`HistoryEntrySummary`）+ 分页加载（50 条/页，上限 500 条）、滚动加载更多、虚拟化渲染；`IMAGE` / `FILES` 回贴在独立后台线程异步执行（含 200ms 路径存在性超时与代次取消保护）；卡片悬停 300ms 展开浮层预览（原图放大与尺寸标注 / 原图缺失提示、多行与长文本格式化预览、文件条目完整路径预览）
- **自定义分组、筛选、拖拽与快捷键**：内置全部 / 文本 / 图片 / 文件 / 收藏筛选，并支持扁平自定义分组与横向可滚分组栏（`Ctrl+N` 或点 `+` 内联新建，右键或栏内按钮重命名/删除，删除分组保留条目）；收藏（`Ctrl+D`）、5 秒延迟删除（撤销横幅 + `Ctrl+Z`）；**单击卡片仅复制到剪贴板并隐藏窗口（不自动粘贴）**，支持键盘 `↑`/`↓`/`PageUp`/`PageDown`/`Home`/`End` 导航、`Enter` 与 `Ctrl+1..0` 复制并自动粘贴、`Shift+Enter` 仅复制不自动粘贴、`Ctrl+Shift+Enter` 纯文本自动粘贴、`Ctrl+Alt+C`（或卡片「纯文本」按钮）仅复制纯文本（不删除已存富文本）；支持整卡原生 Win32 OLE 拖拽到外部应用（`TEXT` / `IMAGE` / `FILES`，6px 阈值防误触，强制 `DROPEFFECT_COPY`）
- **应用内编辑与可搜索备注**：`F2` 或点击编辑按钮打开编辑浮层（文本条目可编辑内容、备注与分组，图片/文件条目可编辑备注与分组，`Shift+F2` 直接聚焦备注）；`Ctrl+S` 保存、`Ctrl+Enter` 保存并复制、`Esc` 取消（有未保存修改时展示内联放弃确认，打开期间暂停失焦自动隐藏以保护草稿），中文 IME 组合期间不误触；备注实时同步 FTS5 索引供搜索
- **搜索**：`Ctrl+F` 聚焦、行内 `×` 一键清空、300ms 防抖（中文 IME 组合期间暂停）、按 `Enter` 立即刷新待处理搜索以防误贴旧结果、原地刷新不闪白；支持子串（FTS5 trigram，覆盖内容、预览、拼音与备注）、拼音全拼 / 首字母、typo 模糊兜底
- **图片管线**：PNG 原图 + 200px WebP 缩略图、失败回滚、孤儿文件清理与无锁外置文件删除
- **设置中心与隐私保护**：窗口右上角「设置」或托盘「设置…」进入统一单页设置视图（打开期间暂停失焦自动隐藏并保留未保存草稿），包含存储概览、自动保留策略（默认 500 条 / 30 天、默认保护收藏，跟踪未保存脏状态）、分级批量清空（默认折叠，支持非收藏 / 按天数 / 全部含收藏，后者需内联二次确认）、全局快捷键录制与即时重绑（快捷键注册失败时在主界面保留警告横幅）、开机自启开关、Windows 隐私格式过滤与按应用排除列表（预置常见密码管理器，支持 `*` 通配符，「恢复默认」需内联二次确认）
- **窗口、无障碍与系统集成**：420×800、置顶、无边框、跳过任务栏、跟随鼠标弹出、失焦隐藏、跟随系统暗色/亮色与 Windows 高对比度模式（语义化 WCAG 2.2 AA / 高对比度 AAA 调色板）、可见焦点环与按钮/列表键盘焦点路由、中文 IME；系统托盘（`显示主窗口` / `暂停捕获` / `设置…` / `清空历史` / `检查更新` / `退出`）、可自定义全局快捷键（默认 `Ctrl+Alt+V`）、单实例、退出清理与 WAL checkpoint；安装版默认以普通用户权限注册 `HKCU\...\Run` 登录自启（无需管理员权限，可在安装向导中取消）

## 快速开始

前置要求：Windows 10/11、Rust stable MSVC 工具链（`rust-version = 1.85`，已验证 1.97.0）。

```powershell
cd rust
cargo run -p pyclip-app                         # 使用默认数据库启动
cargo run -p pyclip-app -- --db D:\tmp\qa.db    # 使用临时数据库
cargo test --workspace --locked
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
├── core/               # pyclip-core：数据库与自定义分组、剪贴板监听（文本/富文本/图片/文件/隐私过滤）、图片管线、搜索
├── app/                # pyclip-app：GUI、编辑与预览、异步回贴、OLE 拖拽、WCAG/高对比度主题、设置中心、托盘、快捷键、单实例、自动更新
└── scripts/package.ps1 # 本地 portable 打包脚本
scripts/
├── enable-hooks.ps1    # 启用 / 停用仓库原生 .githooks/pre-commit 钩子
├── check-staged.ps1    # 暂存区策略校验（私钥、构建产物、超大二进制）
├── generate_update_manifest.py # 生成并签名 update.json
└── requirements-release.txt    # 哈希锁定的发布签名 Python 依赖（--require-hashes）
installer/
├── PyClipboardHistory.iss # Inno Setup 安装器脚本（普通用户权限，安装至 %LOCALAPPDATA%\Programs\PyClipboardHistory，通过 HKCU\...\Run 自启）
└── autostart.ps1       # 手动配置/移除当前用户 HKCU\...\Run 开机自启的辅助脚本
.github/workflows/
├── ci.yml              # fmt / clippy / test
└── release.yml         # 推送 master 自动构建、签名、出处证明并发布 Release
```

## 版本与自动发布

- 版本号采用 UTC+8 时间戳 `yyyy.MMdd.HHmmss`（如 `2026.1225.180733`），Tag 为 `v<version>`。
- 每次推送到 `master`（或手动触发 `Release` 工作流）都会自动计算版本、执行 fmt/clippy/test、以静态 CRT 构建 exe、使用 Inno Setup 生成安装器与 portable zip，使用哈希锁定的 `scripts/requirements-release.txt` 依赖和仓库 Secret `UPDATE_SIGNING_KEY`（Ed25519 私钥）签名生成 `SHA256SUMS` / `SHA256SUMS.sig` / `update.json`，并通过 `actions/attest-build-provenance` 生成构建出处证明后发布 GitHub Release。
- Release 资产：`PyClipboardHistory-<version>-setup.exe`（Inno Setup 安装包，普通用户权限 `PrivilegesRequired=lowest`，无需 UAC，安装到 `%LOCALAPPDATA%\Programs\PyClipboardHistory` 并写入当前用户 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 登录自启，安装时可取消勾选，卸载时自动清理；更新器下载对象）、`PyClipboardHistory-<version>-portable-x64.zip`（免安装便携包，含 exe、图标与文档）、`SHA256SUMS`、`SHA256SUMS.sig`、`update.json`。
- 版本号通过编译期环境变量 `PYCLIP_RELEASE_VERSION` 注入；本地构建回退到 `rust/Cargo.toml` 的 workspace 版本。

## 应用内自动更新

- 应用启动约 8 秒后自动检查，之后每 6 小时检查一次；托盘右键菜单亦可选「检查更新」手动检查；错误横幅可点“重试”。
- 更新源优先使用签名清单 `releases/latest/download/update.json`：内置 Ed25519 公钥（`rust/app/src/updater/feed.rs`）验证签名后才信任版本号与 SHA-256；仅当清单不可用（网络错误 / 非 2xx）时才回退 GitHub API，并且仍强制校验 `SHA256SUMS` 与签名，验签失败不会降级。发布页链接严格限制为本仓库 `https://github.com/ID-VerNe/PyClipboardHistory/releases/...`，浏览器打开仅允许合法 `https://` URL。
- 发现新版本后在后台自动下载（24 小时内最多自动下载一次），下载到 `.part` 后校验大小与 SHA-256，校验通过才转为 `.exe` 安装器；点击“安装并重启”后启动前会再次重新校验暂存安装器的 SHA-256，再以普通用户权限（无 `runas` / UAC 提权）和 `/VERYSILENT /SP- /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS /NORESTART` 拉起 Inno Setup 安装器并退出当前进程，由安装器替换文件并自动重启新版本。
- 权限与 UIPI 说明：本程序以标准用户（Medium integrity）权限运行，遵循最小权限原则；受 Windows UIPI（用户界面特权隔离）机制限制，无法捕获以管理员（High integrity）权限运行的窗口中的剪贴板变更或向其自动注入 `Ctrl+V` 粘贴按键。若从早期管理员安装版升级，程序会保留旧版 `PyClipboardHistory` 计划任务的检测与迁移/清理提示。
- 忽略某个版本后 72 小时内不再提示；下载失败 30 分钟后最多自动重试一次。
- 状态保存在 `%LOCALAPPDATA%\PyClipboardHistory\update-state.json`，下载缓存位于同目录 `updates/`；可用环境变量 `PYCLIP_DISABLE_UPDATE=1` 禁用检查，`PYCLIP_UPDATE_DIR` 覆盖数据目录。
- 命令行 `pyclip-app --check-update` 可无头检查一次并输出结果（退出码 0 成功 / 1 失败）。
- 安全约束：仓库 Secret `UPDATE_SIGNING_KEY` 仅存于 GitHub，禁止写入仓库；轮换密钥时必须同时更新 Secret 与 `feed.rs` 中的 `EMBEDDED_PUBLIC_KEY_B64`，并保持签名上下文 `PyClipboardHistory release ` 与 `scripts/generate_update_manifest.py` 一致。

Release 页面：<https://github.com/ID-VerNe/PyClipboardHistory/releases>。

## 许可证

MIT
