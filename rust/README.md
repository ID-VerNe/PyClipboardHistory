# rust/ — PyClipboardHistory 原生实现

本目录是 PyClipboardHistory 的**唯一实现**：纯 Rust 原生（不使用 Tauri，不内嵌 WebView）。
旧版 Electron（`src/`）与更早的 Python（`py_clipboard_history/`）已从当前代码树移除，
仅保留在 git 提交历史中；数据库格式与旧版兼容，可直接沿用现有历史数据。
仅验收 Windows；代码保持可移植，但非 Windows 平台只有编译用 stub。

## 目录结构

```
rust/
├── Cargo.toml          # Cargo workspace（resolver = "2"）
├── rustfmt.toml        # rustfmt 配置（edition 2024）
├── scripts/
│   └── package.ps1     # 本地 portable 打包脚本（时间戳版本 + 静态 CRT）
├── core/               # pyclip-core：与 GUI 无关的核心逻辑
│   └── src/            # Db/FTS5、剪贴板监听、图片管线、搜索
└── app/                # pyclip-app：桌面应用可执行入口
    ├── build.rs        # Windows 图标与版本资源（winres）
    ├── assets/
    │   ├── icon.png    # 托盘图标（include_bytes! 编进二进制）
    │   └── icon.ico    # Windows exe 图标（winres 嵌入）
    └── src/            # GUI、平台集成（托盘 / 快捷键 / 单实例）、updater/ 自动更新
```

- `pyclip-core`：数据库、剪贴板捕获、图片处理、搜索评分等可测试逻辑。
- `pyclip-app`：egui/eframe GUI 外壳与可执行入口。
- 图标资源自包含在 `app/assets/` 下：`icon.png` 用于托盘与打包附带，
  `icon.ico` 为 16/32/48/64/128/256 多尺寸 Windows 图标。
- 这两个文件源自旧版项目资产（Electron/Python 时代）；旧版实现已从当前树移除，
  仅保留在 git 历史中。修改图标时同时替换 `icon.png` 与 `icon.ico`。

## 前置要求

- Windows 10/11（当前仅验收 Windows）。
- Rust stable MSVC 工具链，`rust-version = 1.85`；本项目验证于 **1.97.0**。
- 可选：Windows SDK 的 `rc.exe`。存在时 `build.rs` 会把图标与版本资源嵌入 exe；
  缺失时只输出 `cargo:warning`，**不影响构建与打包**。
- 不需要 Node.js / pnpm：仓库当前只包含 Rust 版本。

## 构建、运行与测试

在 `rust/` 目录下执行：

```powershell
cargo build --workspace
cargo run -p pyclip-app                         # 使用默认数据库启动 GUI
cargo run -p pyclip-app -- --db D:\tmp\qa.db    # 使用临时数据库
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

Release 构建：

```powershell
cargo build --release -p pyclip-app
# 产物：rust/target/release/pyclip-app.exe
```

> 直接 `cargo build --release` 使用默认动态 CRT（依赖 VC++ 2015-2022
> Redistributable）。`scripts/package.ps1` 会额外设置
> `RUSTFLAGS=-C target-feature=+crt-static`，产出不依赖 `vcruntime140.dll`
> 的静态 CRT 版本。

## 命令行参数

```
用法: pyclip-app [选项]

  （无参数）         启动 GUI（历史列表、搜索、筛选、回贴）
  --probe            启动无头文本剪贴板探针
  --backfill-pinyin  为含中文的旧文本条目一次性回填拼音搜索列（默认不执行）
  --db <path>        指定数据库路径（默认 ~/.pyclipboard-history/storage/clipboard.db）
  --interval-ms <n>  探针轮询间隔（毫秒，默认 200）
  --no-auto-hide     GUI 失焦与 Esc 均不隐藏（测试用；点击条目回贴仍会隐藏）
  -h, --help         显示帮助
```

- `--probe` 不创建窗口、托盘与全局快捷键，也不参与单实例，可与 GUI 同时运行。
- `--backfill-pinyin` 幂等：只为含中文且拼音列为空的 TEXT 行补齐
  `content_pinyin` / `content_initials`，有更新时才重建 FTS。
- 环境变量 `PYCLIP_HOTKEY`：覆盖全局快捷键，默认 `ctrl+alt+v`，
  支持大小写与空白（如 `ctrl+alt+shift+v`）。仅测试/诊断用途；
  非法值会记录警告并回退默认键。

## 数据兼容

默认数据库：`~/.pyclipboard-history/storage/clipboard.db`
（即 `C:\Users\<你>\.pyclipboard-history\storage\clipboard.db`）。

与旧版 Electron/Python 实现**共用同一 schema 与目录**（旧版代码已移至 git 历史）：

```
~/.pyclipboard-history/storage/
├── clipboard.db               # SQLite（WAL 模式）
├── clipboard.db-wal / -shm
└── images/
    ├── img_*.png              # 原图（PNG 保真）
    └── thumbnails/
        └── thumb_*.webp       # 200px WebP 缩略图
```

- 基表、索引、FTS5 表名与旧版一致；Rust 侧只做**加法式兼容**
  （缺失列 `ALTER TABLE ADD COLUMN`），不 DROP 数据列。
- FTS5 使用 `tokenize='trigram'`，索引 `content`、`preview`、
  `content_pinyin`（全拼）、`content_initials`（首字母）四列。
- 启动时做 FTS 健康自检：索引行数低于基表 50% 时 drop + recreate 自愈。
- 图片目录由数据库路径派生：`<db 所在目录>/images` 与 `images/thumbnails`。
- **如仍保留旧 Electron 版，不要同时运行捕获**：会重复写入同一数据库；
  两者都常驻时 `Ctrl+Alt+V` 也会冲突。旧版使用自己的单实例锁，
  Rust 单实例只约束 Rust 版。
- 复制真实数据库做测试时，注意图片列保存的是**绝对路径**；只复制 DB
  而不复制/重写 images 路径时，缩略图会显示占位符。

## Portable 打包

在仓库根目录执行：

```powershell
pwsh -File rust/scripts/package.ps1
```

脚本行为（幂等）：

1. 清理并重建 `rust/dist/`；
2. 生成 UTC+8 时间戳版本（默认 `yyyy.MMdd.HHmmss`，可用 `PYCLIP_RELEASE_VERSION` 覆盖），
   设置静态 CRT 后清理并重新构建 `pyclip-app`，把版本写入 exe 资源；
3. 复制为 `rust/dist/PyClipboardHistory.exe`；
4. 附带 `rust/dist/icon.png`（来自 `app/assets/icon.png`）；
5. 输出版本、exe 字节大小与 SHA256。

`rust/dist/` 已加入根 `.gitignore`。图标与版本信息由 `app/build.rs` 在编译期
通过 `winres` 嵌入（ProductName / FileDescription / FileVersion / ProductVersion /
OriginalFilename / LegalCopyright），其中 `FileVersion` / `ProductVersion` 在打包时
使用时间戳版本（固定数值版本为四段 ≤65535 的编码），直接 `cargo build` 时回退到
Cargo 包版本。静态 CRT 版本可用 `dumpbin /dependents` 确认不引用 `vcruntime140.dll`。

## 自动更新与自动发布

- 推送 `master`（或手动触发 `Release` 工作流，见 `.github/workflows/release.yml`）时，
  CI 按 UTC+8 当前时刻计算版本号 `yyyy.MMdd.HHmmss`（若 tag 已存在则逐秒递增），
  Tag 为 `v<version>`，并通过编译期环境变量 `PYCLIP_RELEASE_VERSION` 注入 exe。
- 工作流在 `rust/` 下执行 `cargo fmt --all -- --check`、clippy（`-D warnings`）、
  `cargo test --workspace --locked`，以静态 CRT 构建 `pyclip-app`，再通过
  `installer/PyClipboardHistory.iss`（Inno Setup）生成安装器，产出：
  - `PyClipboardHistory-<version>-setup.exe`（Inno Setup 安装包，需管理员权限，per-user 安装到
    `%LOCALAPPDATA%\Programs\PyClipboardHistory`，默认注册登录时启动的计划任务
    `PyClipboardHistory`（最高权限、允许电池启动，安装向导中可取消，卸载时删除），
    并清理旧版 per-user 安装残留，更新器下载对象）
  - `PyClipboardHistory-<version>-portable-x64.zip`（免安装便携包：exe + icon.png + README + LICENSE）
  - `SHA256SUMS`、`SHA256SUMS.sig`、`update.json`
  随后由 `scripts/generate_update_manifest.py` 使用仓库 Secret `UPDATE_SIGNING_KEY`
  （Ed25519 PKCS#8 PEM 私钥）对 `"PyClipboardHistory release <version>\n<sums>"` 签名，
  并发布 GitHub Release。
- 更新器模块 `app/src/updater/`：
  - `feed.rs`：内置 Ed25519 公钥 `EMBEDDED_PUBLIC_KEY_B64`（与 `UPDATE_SIGNING_KEY`
    配对，轮换时必须同时更新），优先读取
    `releases/latest/download/update.json` 并验签 `signed.sums/sig`；仅当清单不可用
    （网络错误 / 非 2xx）才回退 GitHub Releases API，且回退路径仍下载并校验
    `SHA256SUMS` + `SHA256SUMS.sig`；验签或校验失败视为安全错误，绝不降级为无签名下载。
  - `download.rs`：流式下载到 `.part` 并按 64 KiB 分块报告进度，完成后校验大小与
    SHA-256，通过后才重命名为最终文件。
  - `install.rs`：Inno Setup 安装器静默安装。校验暂存安装器存在后通过
    `ShellExecuteW("runas")` 以
    `/VERYSILENT /SP- /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS /NORESTART` 启动
    （未提权时会触发 UAC），随后调用方退出当前进程，由安装器替换文件并自动重启新版本
    （与 `abdm-rs` 一致）。
  - `state.rs`：`update-state.json` 持久化（原子写入），记录上次检查/下载时间、
    72 小时忽略期与 30 分钟失败重试；启动时清理 `.part` 与不高于当前版本的旧下载。
  - `mod.rs`：后台调度线程。启动约 8 秒后检查一次，之后每 6 小时检查；新版本在
    24 小时下载节流内自动后台下载（已忽略该版本时只展示横幅不自动下载）；
    手动检查（托盘 `Check for Updates`）只展示横幅，由用户点击“下载更新”。
- UI：头部副标题展示当前版本号；更新横幅展示检查中 / 已是最新 / 发现新版本 /
  下载进度与速度 / 已就绪 / 失败，可执行下载更新、忽略、重试、打开发布页、
  安装并重启等操作。
- 诊断环境变量：`PYCLIP_DISABLE_UPDATE=1` 禁用更新检查；`PYCLIP_UPDATE_DIR`
  覆盖更新器数据目录（默认 `%LOCALAPPDATA%\PyClipboardHistory`）；
  `PYCLIP_UPDATE_BASE` 覆盖 GitHub 基址（仅测试用途）。
- 命令行诊断：`pyclip-app --check-update` 无头同步检查一次并打印结果，
  退出码 0 表示检查成功（有新版本或已是最新），1 表示失败。

## 运行时行为

- 窗口：420×800 逻辑点，无边框、置顶、跳过任务栏，显示在鼠标附近并聚焦；
  多显示器尺寸受当前 DPI 缩放影响（125% 下物理尺寸为 525×1000）。
- 启动：仅驻留托盘，不显示面板（与旧 Electron 版一致）；由全局快捷键、
  托盘图标或第二实例唤起后才显示，因此开机自启不会弹出窗口。
- 隐藏：失焦自动隐藏，Esc 隐藏；`--no-auto-hide` 下两者均不隐藏。
  点击条目回贴后始终隐藏。窗口若从未拿到焦点（例如系统拒绝前台激活），
  点击其他位置同样能关闭面板。
- 主题：跟随系统 `AppsUseLightTheme`，窗口重新获得焦点时刷新；读不到默认暗色。
- 中文：优先加载 `msyh.ttc` 等系统字体；IME 组合期间暂停搜索防抖。
- 托盘：左键单击显示窗口；右键菜单 `Show` / `Pause capture` / `Settings` /
  `Clear History` / `Check for Updates` / `Quit`（Quit 走正常退出清理）。
- 设置中心：窗口右上角「设置」进入单页设置视图，分「保留与清理」「快捷键与启动」等分区；
  托盘 `Settings` 复用同一入口。
- 全局快捷键：默认 `Ctrl+Alt+V` 切换显示/隐藏；可在设置页录制新的组合键，修改立即生效、
  冲突时自动回滚到原快捷键，并持久化到数据库 `app_settings`（`ui.hotkey`）；
  注册失败会展示冲突横幅；`PYCLIP_HOTKEY` 仍可临时覆盖（仅当前进程）。
- 开机自启：设置页开关；开启写入当前用户注册表 `HKCU\...\Run`（无需管理员），关闭时同时
  删除 Run 项与安装器计划任务（任务删除失败会明确报错）。显示状态取「计划任务或 Run 项
  任一生效」，因此安装版默认显示为已开启。
- 隐私与排除：设置页可关闭 Windows 隐私格式过滤（`ExcludeClipboardContentFromMonitorProcessing`、
  `Clipboard Viewer Ignore`、`CanIncludeInClipboardHistory=0`、`CanUploadToCloudClipboard=0`），
  并维护按应用排除列表（大小写不敏感，支持 `*` 通配符，预置常见密码管理器）。
  来源进程识别为尽力而为：以管理员身份运行的程序可能无法识别（此时内容会被记录）。
  配置以 JSON 存于 `app_settings`（`privacy.config`），修改即时生效且跨重启保留；
  「暂停采集」仍是会话内状态，不持久化。
- 单实例：Windows 命名互斥量，第二实例唤起首实例窗口后以 0 退出；
  与 `--db` 无关；`--probe` 不参与单实例。
- 退出清理（WM_CLOSE / Alt+F4 / 托盘 Quit）：停剪贴板监听 → 关闭查询线程 →
  WAL `checkpoint` → 注销快捷键 → 移除托盘 → 销毁激活窗口。运行期间依赖
  SQLite 自动 WAL checkpoint，退出时再做一次完整 checkpoint。
- 去重：TEXT 以 MD5、IMAGE 以像素签名判重。同一次运行内重复内容会被内存级
  去重直接跳过（不写库、不提升时间戳）；跨进程重启时由数据库按
  `content_hash` 去重并提升时间戳。

## 与旧版本（Electron / Python）的关系

- 数据库与 images 目录格式沿用旧版，schema 向后兼容；可读取旧版产生的历史。
- 旧版 Electron 与 Python 代码已从当前代码树移除，仅保留在 git 提交历史中；
  当前仓库只维护 Rust 版本。
- 如果机器上仍安装着旧 Electron 版，两版独立进程、独立单实例锁，不要同时
  运行捕获；切换前请先退出另一个。
- 安装版开机自启：Inno Setup 安装器默认勾选 `autostart` 任务，由管理员权限调用
  `installer/autostart.ps1` 注册 Windows 计划任务 `PyClipboardHistory`（当前用户登录触发、
  最高权限、允许电池启动、忽略重复实例，工作目录为安装目录）；会顺带移除指向本程序 exe 的
  旧手动任务 `13-剪贴板`。取消勾选则不注册；卸载时自动删除该计划任务。便携版不写自启，
  可在设置页按需开启用户级注册表自启。
- Rust 版目前不实现：AI 分类、独立设置窗口、代码签名；应用内自动更新通过
  签名清单与 Inno Setup 安装器静默安装实现（见上文“自动更新与自动发布”）。

## 已知差异与限制

- **拼音多音字**：`pinyin` crate 的读音可能与 `pinyin-pro` 不同（如「行」「重」
  在不同词语中的读音），全拼/首字母搜索可能有个别差异。
- **模糊搜索**：仅当 SQL 结果 < 5 条且查询 ≥ 4 字符时触发；每个候选只扫描
  前 **4096** 个字符，最多并入 50 条，阈值 0.3；超长文本尾部不参与模糊匹配。
- **分页上限**：列表每页 50 条，单次搜索最多加载 500 条。
- **时间戳**：SQLite `CURRENT_TIMESTAMP` 为 UTC，Rust 版按 UTC 解析后转换为
  本地时区显示；旧 Electron 版实际显示 UTC 时间，这是有意修正（当天 `HH:MM`，
  非当天 `MM/DD HH:MM`）。
- **同会话重复内容**：如上，重复复制同一内容不会提升时间戳；重启后再复制
  相同内容会走 DB 去重并提升时间戳。
- **Ctrl+Alt+V 冲突**：旧 Electron 版常驻时默认键无法注册；自动化测试用
  `PYCLIP_HOTKEY` 覆盖键完成。
- **数据副本中的图片**：DB 内是绝对路径，复制 DB 需同时准备对应 images 文件，
  否则缩略图显示「图片」占位符。
- **静态 CRT**：仅打包脚本与 Release 工作流产出的 exe 使用静态 CRT；手动
  `cargo build --release` 为动态 CRT，目标机需安装 VC++ 2015-2022 Redistributable。
- **非 Windows**：`system/stub.rs` 仅保证编译，托盘/快捷键/单实例不可用；
  未在 macOS / Linux 实机验证。
- **人工验证项**：IME 候选框的实际中文输入、托盘右键菜单 `Quit`、多显示器
  （本机仅单屏）、真实系统主题切换后的视觉细节。

## 测试

```powershell
cargo test --workspace
```

单元测试覆盖：数据库 schema/FTS 自愈与搜索、MD5 去重、拼音/首字母/翻页、
模糊评分边界、图片缩略图与清理、快捷键解析/回退、显示隐藏状态机、
单实例角色判定、退出清理顺序、窗口自动隐藏策略、时间戳本地化等。

端到端验收记录（文本/图片/窗口/托盘/快捷键/单实例/数据兼容/打包）见
跟踪 issue #2 的 Step 9 评论与对应 PR 描述。
