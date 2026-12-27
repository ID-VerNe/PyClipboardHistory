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
  --check-update     无头检查一次更新并打印结果（退出码 0 成功 / 1 失败）
  --db <path>        指定数据库路径（默认 ~/.pyclipboard-history/storage/clipboard.db）
  --interval-ms <n>  探针轮询间隔（毫秒，默认 200）
  --no-auto-hide     GUI 失焦与 Esc 均不隐藏（测试用；点击条目回贴仍会隐藏）
  -h, --help         显示帮助

环境变量:
  PYCLIP_HOTKEY          全局快捷键，默认 ctrl+alt+v（仅测试/诊断用途，如 ctrl+alt+shift+v）
  PYCLIP_DISABLE_UPDATE  设为 1 禁用应用内自动更新检查
  PYCLIP_UPDATE_BASE     覆盖 GitHub 基址（仅测试/诊断用途）
  PYCLIP_UPDATE_DIR      覆盖更新器数据目录（默认 %LOCALAPPDATA%\PyClipboardHistory）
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
  （缺失列 `ALTER TABLE ADD COLUMN`，包括可搜索备注列 `note`），不 DROP 数据列；
  另建 `app_settings` 键值表统一持久化保留策略（`retention.*`）、自定义快捷键
  （`ui.hotkey`）与隐私配置（`privacy.config`）。
- FTS5 使用 `tokenize='trigram'`，索引 `content`、`preview`、
  `content_pinyin`（全拼）、`content_initials`（首字母）、`note`（备注）五列。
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
  - `PyClipboardHistory-<version>-setup.exe`（Inno Setup 安装包，普通用户权限 `PrivilegesRequired=lowest`，per-user 安装到
    `%LOCALAPPDATA%\Programs\PyClipboardHistory` 与 `{userprograms}` 开始菜单，默认通过
    `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 注册当前用户开机自启（安装向导中可取消，卸载时清理），
    更新器下载对象）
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
  - `install.rs`：Inno Setup 安装器静默安装。启动前再次重新计算暂存安装器的 SHA-256
    并与签名清单中的期望摘要比对，拒绝任何篡改或替换；校验通过后以标准用户权限（`Command::new`，
    不使用 `runas` 提权）和 `/VERYSILENT /SP- /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS /NORESTART`
    启动安装器，随后调用方退出当前进程，由安装器替换文件并自动重启新版本。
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
- 隐藏与 `Esc` 分层：失焦自动隐藏，`Esc` 按「关闭编辑浮层 → 关闭批量清空确认面板 →
  退出设置页 → 隐藏窗口」顺序生效；`--no-auto-hide` 下失焦与 `Esc` 均不隐藏窗口，
  且会跳过 Win32 自动粘贴。点击卡片复制后始终隐藏窗口。窗口若从未拿到焦点
  （例如系统拒绝前台激活），点击其他位置同样能关闭面板。
- 主题：跟随系统 `AppsUseLightTheme`，窗口重新获得焦点时刷新；读不到默认暗色。
- 中文：优先加载 `msyh.ttc` 等系统字体；IME 组合期间暂停搜索防抖，编辑浮层与列表快捷键在
  IME 组合/提交帧期间均不拦截按键。
- 卡片点击与键盘快捷键：
  - **单击卡片 / `Shift+Enter`**：仅将条目写回剪贴板并隐藏窗口，**不发送自动粘贴**。
  - **`Enter` / `Ctrl+1..9`、`Ctrl+0`**（对应前 10 条可见卡片）：写回剪贴板、隐藏窗口，
    并在 Windows 且未开启 `--no-auto-hide`、存在有效外部前台窗口时恢复原前台窗口焦点并发送
    `Ctrl+V` 自动粘贴。
  - **列表导航**：`↑` / `↓`、`PageUp` / `PageDown`，以及搜索框未聚焦或搜索词为空时的
    `Home` / `End`。
  - **搜索控制**：`Ctrl+F` 聚焦搜索框；搜索词非空时右侧显示 `×` 一键清空按钮；300ms
    防抖（IME 组合期间暂停）；防抖未结束或旧结果仍在加载时按 `Enter` / `Shift+Enter` /
    `Delete` / `Ctrl+1..0` 会立即刷新搜索而不误操作旧条目；刷新列表期间保留当前条目并在
    底栏提示「正在更新列表…」，避免整页闪白。
  - **应用内编辑与备注**：`F2` 或点击卡片编辑按钮打开编辑浮层（`TEXT` 条目可编辑正文与备注，
    `IMAGE` / `FILES` 条目可编辑备注）；`Shift+F2` 直接聚焦备注框；浮层内 `Ctrl+S` 保存、
    `Ctrl+Enter` 保存并复制、`Esc` 取消。备注留空即清除，保存后立即同步 FTS5 索引。
  - **悬停预览**：指针在卡片上停留 300ms 展开浮层预览——图片条目后台解码原图（最长边
    480px，LRU 缓存）并显示原图尺寸，原图缺失或损坏时展示失败提示；超长或多行文本显示
    格式化预览（保留换行、制表符展开为 4 空格，上限 1,500 字符 / 24 行）；文件条目显示
    完整路径列表预览。
  - **延迟删除与撤销**：点击删除按钮，或在搜索框未聚焦时按 `Shift+Delete`（搜索词为空时
    亦可按 `Delete`）触发 5 秒延迟删除并显示倒计时撤销横幅；点击「撤销」或按 `Ctrl+Z`
    可立即恢复，窗口隐藏或退出时立即提交待删除项。
- 筛选与清空：筛选栏提供「全部」「文本」「图片」「文件」「收藏」与右侧「清空」按钮。
- 托盘：左键单击显示窗口；右键菜单 `Show` / `Pause capture`（暂停时切换为
  `Resume capture`，托盘提示附带 `· 已暂停捕获`，恢复时跳过暂停期间留在剪贴板中的内容）/
  `Settings` / `Clear History` / `Check for Updates` / `Quit`（Quit 走正常退出清理）。
- 设置中心：窗口右上角「设置」进入统一单页设置视图（托盘 `Settings` 复用同一入口），
  包含五个卡片分区：
  1. **存储概览**：展示总记录数（非收藏/收藏）、图片数与图片目录磁盘占用，支持手动刷新。
  2. **自动保留策略**：可配置最大保留条数（默认 500）、最大保留天数（默认 30）、
     图片存储上限 MB（默认 0 不限）与「保护收藏条目」（默认开启）；任一数值填 0 表示关闭
     该项限制。启动时在后台自动执行清理，保存设置后也会立即后台清理。
  3. **分级批量清空**：支持「清空非收藏」「按天数清空」（7 / 14 / 30 / 90 天预设，保留收藏）
     与「全部（含收藏）」（需二次确认）；过滤栏「清空」按钮与托盘 `Clear History` 亦可打开。
  4. **快捷键与启动**：支持录制新全局快捷键（修改立即生效、冲突自动回滚，持久化到
     `app_settings` 的 `ui.hotkey`；`PYCLIP_HOTKEY` 仍可临时覆盖当前进程）与开机自启开关
     （开启写入当前用户注册表 `HKCU\...\Run` 无需管理员，关闭时同时移除 Run 项与安装器
     计划任务，任务删除失败会明确报错；状态取「计划任务或 Run 项任一生效」，安装版默认显示开启）。
  5. **隐私与排除**：可开关 Windows 隐私格式过滤（`ExcludeClipboardContentFromMonitorProcessing`、
     `Clipboard Viewer Ignore`、`CanIncludeInClipboardHistory=0`、`CanUploadToCloudClipboard=0`），
     并维护按应用排除列表（大小写不敏感，支持 `*` 通配符，预置 9 款常见密码管理器）。
     来源进程识别为尽力而为：以管理员身份运行的程序可能无法识别（此时内容会被记录）。
     配置以 JSON 存于 `app_settings`（`privacy.config`），修改即时生效且跨重启保留；
     「暂停采集」仍是会话内状态，不持久化。
- 单实例：Windows 命名互斥量，第二实例唤起首实例窗口后以 0 退出；
  与 `--db` 无关；`--probe` 不参与单实例。
- 退出清理（WM_CLOSE / Alt+F4 / 托盘 Quit）：停剪贴板监听 → 关闭查询线程 →
  WAL `checkpoint` → 注销快捷键 → 移除托盘 → 销毁激活窗口。运行期间依赖
  SQLite 自动 WAL checkpoint，退出时再做一次完整 checkpoint。
- 捕获优先级与去重：Windows 下按 **`CF_HDROP` 文件 > 图片 > 文本** 依次捕获。
  TEXT 以 MD5、FILES 以带 `"FILES\n"` 域前缀的规范路径列表 MD5（避免与同路径纯文本碰撞）、
  IMAGE 以像素签名判重。同一次运行内重复内容会被内存级去重直接跳过（不写库、不提升时间戳）；
  跨进程重启时由数据库按 `content_hash` 去重并提升时间戳。
- 原生文件回贴（`CF_HDROP`）：回贴前校验磁盘存在性（200ms 超时，防止离线网络盘/UNC
  路径卡住弹窗）——全部缺失时不修改剪贴板并提示；部分缺失时仅写入仍存在的路径并提示跳过数量；
  写入剪贴板时编码为 UTF-16LE `DROPFILES` 并同时写入 `Preferred DropEffect = DROPEFFECT_COPY`，
  避免误将曾被剪切的文件移动/删除。

## 与旧版本（Electron / Python）的关系

- 数据库与 images 目录格式沿用旧版，schema 向后兼容；可读取旧版产生的历史。
- 旧版 Electron 与 Python 代码已从当前代码树移除，仅保留在 git 提交历史中；
  当前仓库只维护 Rust 版本。
- 如果机器上仍安装着旧 Electron 版，两版独立进程、独立单实例锁，不要同时
  运行捕获；切换前请先退出另一个。
- 安装版开机自启：Inno Setup 安装器以普通用户权限（`PrivilegesRequired=lowest`）默认勾选
  `autostart` 任务，写入当前用户注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
  （无需管理员权限，取消勾选则不注册，卸载时自动清理）；若从早期管理员安装版升级且仍残留旧版
  `PyClipboardHistory` 计划任务，应用启动与设置页会检测并尽力迁移或提示清理。便携版不写自启，
  可在设置页按需开启用户级注册表自启。
- Rust 版目前不实现：AI 分类、独立设置窗口、代码签名；应用内自动更新通过
  签名清单与 Inno Setup 安装器静默安装实现（见上文“自动更新与自动发布”）。

## 已知差异与限制

- **UIPI（用户界面特权隔离）与提权窗口**：本程序以标准用户（Medium integrity）权限运行，
  不请求管理员提权。受 Windows UIPI 限制，无法向以管理员（High integrity）权限运行的窗口注入
  `Ctrl+V` 自动粘贴按键，也可能无法识别/捕获提权窗口的剪贴板来源；此时可单击条目复制到剪贴板后
  在目标窗口中手动粘贴。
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
- **文件条目（`CF_HDROP`）**：仅接受 UTF-16LE（`fWide = TRUE`）的 `DROPFILES`
  负载（放弃旧式 ANSI 以避免编码乱码）；单次捕获最多保存 1,024 条路径且总大小不超过
  256 KiB；回贴存在性检查有 200ms 超时保护，超时后交由资源管理器判定。
- **非 Windows**：`system/stub.rs` 仅保证编译，托盘/快捷键/单实例/自启不可用；
  未在 macOS / Linux 实机验证。
- **人工验证项**：IME 候选框的实际中文输入、托盘右键菜单 `Quit`、多显示器
  （本机仅单屏）、真实系统主题切换后的视觉细节。

## 测试

```powershell
cargo test --workspace --locked
```

单元测试覆盖：数据库 schema/FTS 自愈与搜索、MD5 去重、拼音/首字母/翻页、
模糊评分边界、图片缩略图与清理、`CF_HDROP` 文件路径编解码与缺失过滤、
应用内编辑与备注索引、自动保留策略与分级批量清空、隐私格式与进程排除匹配、
悬停预览布局、键盘导航与搜索防抖/刷新、延迟删除与撤销、快捷键解析/回退、
显示隐藏状态机、单实例角色判定、退出清理顺序、窗口自动隐藏策略、时间戳本地化等。

端到端验收记录（文本/图片/窗口/托盘/快捷键/单实例/数据兼容/打包）见
跟踪 issue #2 的 Step 9 评论与对应 PR 描述。
