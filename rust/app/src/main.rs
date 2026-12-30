//! PyClipboardHistory 的桌面应用入口。
//!
//! 运行模式：
//! - 默认：启动 eframe/egui 原生 GUI（历史列表、搜索、筛选与自定义分组、编辑、设置中心、OLE 拖拽与回贴）；
//! - `--probe`：无头文本剪贴板探针，轮询剪贴板并把捕获写入数据库；
//! - `--backfill-pinyin`：为含中文的旧文本条目一次性回填拼音搜索列；
//! - `--check-update`：无头检查一次更新并输出状态（退出码 0 成功 / 1 失败）。
//!
//! 需要访问数据库的模式均接受 `--db <path>`。

mod app;
mod debounce;
mod drag;
mod fonts;
mod format;
mod list;
mod placement;
mod platform;
mod preview;
mod restore;
mod session;
mod system;
mod texture_cache;
mod theme;
mod thumbnails;
mod updater;

use std::path::PathBuf;
use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pyclip_core::{ClipboardMonitor, Db};

/// 默认轮询间隔（毫秒）。
const DEFAULT_INTERVAL_MS: u64 = 200;

const USAGE: &str = "\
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
  PYCLIP_UPDATE_DIR      覆盖更新器数据目录（默认 %LOCALAPPDATA%\\PyClipboardHistory）";

/// 命令行参数。
struct Options {
    probe: bool,
    backfill_pinyin: bool,
    check_update: bool,
    db_path: Option<PathBuf>,
    interval_ms: u64,
    no_auto_hide: bool,
}

fn main() {
    let mut options = Options {
        probe: false,
        backfill_pinyin: false,
        check_update: false,
        db_path: None,
        interval_ms: DEFAULT_INTERVAL_MS,
        no_auto_hide: false,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--probe" => options.probe = true,
            "--backfill-pinyin" => options.backfill_pinyin = true,
            "--check-update" => options.check_update = true,
            "--no-auto-hide" => options.no_auto_hide = true,
            "--db" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("--db 缺少路径参数");
                    process::exit(2);
                };
                options.db_path = Some(PathBuf::from(value));
            }
            "--interval-ms" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("--interval-ms 缺少数值参数");
                    process::exit(2);
                };
                match value.parse::<u64>() {
                    Ok(ms) if ms > 0 => options.interval_ms = ms,
                    _ => {
                        eprintln!("--interval-ms 需要正整数，实际: {value}");
                        process::exit(2);
                    }
                }
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return;
            }
            other => {
                eprintln!("未知参数: {other}\n{USAGE}");
                process::exit(2);
            }
        }
        index += 1;
    }

    if options.check_update {
        process::exit(updater::run_cli_check());
    }
    if options.backfill_pinyin {
        run_backfill(&options);
        return;
    }
    if options.probe {
        run_probe(&options);
    } else {
        run_gui(&options);
    }
}

/// 启动原生 GUI。
fn run_gui(options: &Options) {
    detach_orphan_console();
    if let Some(ms) = platform::process_age_ms() {
        println!("[startup] GUI 入口，进程启动后 {ms} ms");
    }
    println!("PyClipboardHistory (Rust) GUI v{}", pyclip_core::version());

    // 单实例：同一产品全局唯一（与 --db 无关）。第二实例通知首实例后以 0 退出。
    let _instance_guard = match system::SingleInstanceGuard::acquire() {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            let signaled = system::signal_existing_instance();
            println!("[instance] 已有实例在运行，已请求其唤起窗口: {signaled}；本进程退出");
            return;
        }
        Err(err) => {
            eprintln!("[instance] 单实例锁创建失败，继续启动: {err}");
            None
        }
    };

    // 解析数据库路径；打开失败不退出，由 GUI 展示错误并提供重试。
    let db_path = match &options.db_path {
        Some(path) => Some(path.clone()),
        None => match Db::default_path() {
            Ok(path) => Some(path),
            Err(err) => {
                eprintln!("无法确定默认数据库路径: {err}");
                None
            }
        },
    };
    match &db_path {
        Some(path) => println!("[db] 使用数据库: {}", path.display()),
        None => println!("[db] 未找到可用数据库路径，GUI 将显示错误提示"),
    }
    println!(
        "[mode] 失焦自动隐藏: {}",
        if options.no_auto_hide {
            "关闭"
        } else {
            "开启"
        }
    );

    // 启动时仅驻留托盘，不显示面板（与旧 Electron 版的 `show: false` 一致）。
    // 这样开机自启时不会凭空弹出窗口，也更符合剪贴板面板“按需唤起”的定位。
    let viewport = egui::ViewportBuilder::default()
        .with_title("PyClipboardHistory")
        .with_inner_size([app::WINDOW_WIDTH, app::WINDOW_HEIGHT])
        .with_resizable(false)
        .with_decorations(false)
        .with_always_on_top()
        .with_taskbar(false)
        .with_active(false)
        .with_visible(false);

    let native_options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        centered: false,
        ..Default::default()
    };

    let no_auto_hide = options.no_auto_hide;
    let result = eframe::run_native(
        "PyClipboardHistory",
        native_options,
        Box::new(move |cc| Ok(Box::new(app::PyClipApp::new(cc, no_auto_hide, db_path)))),
    );

    if let Err(err) = result {
        eprintln!("GUI 启动失败: {err}");
        process::exit(1);
    }
}

/// GUI 模式下释放随进程自动创建的孤立控制台，避免后台露出终端窗口。
///
/// 从终端启动时控制台仍附着着 shell（进程数 > 1），保留终端窗口；双击、开机自启
/// 或安装器拉起时控制台只有本进程，直接 `FreeConsole` 分离，孤立的 conhost 窗口或
/// Windows Terminal 标签页会随最后一个客户端分离而关闭。
///
/// 不能用 `GetConsoleWindow` + `ShowWindow(SW_HIDE)`：Windows 11 默认终端是
/// Windows Terminal 时拿到的是不可见的伪控制台窗口，隐藏不了用户看到的终端窗口。
/// 分离后把标准输出/错误改到 NUL，避免后续日志写入已分离的控制台。
#[cfg(windows)]
fn detach_orphan_console() {
    use std::fs::OpenOptions;
    use std::os::windows::io::AsRawHandle;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        FreeConsole, GetConsoleProcessList, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

    unsafe {
        let mut pids = [0u32; 8];
        if GetConsoleProcessList(&mut pids) != 1 {
            return;
        }
        if FreeConsole().is_err() {
            // 极少数无法分离控制台的场景退回隐藏窗口，至少不把它留在任务栏。
            let hwnd = windows::Win32::System::Console::GetConsoleWindow();
            if !hwnd.0.is_null() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return;
        }
        if let Ok(nul) = OpenOptions::new().write(true).open("NUL") {
            let handle = HANDLE(nul.as_raw_handle());
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
            std::mem::forget(nul);
        }
    }
}

#[cfg(not(windows))]
fn detach_orphan_console() {}

/// 一次性拼音回填：为含中文且拼音列为 NULL 的 TEXT 行补齐搜索列并重建 FTS。
///
/// 默认不自动执行；重复执行幂等，只有确实更新了行才重建索引。
fn run_backfill(options: &Options) {
    let path = match &options.db_path {
        Some(path) => path.clone(),
        None => match Db::default_path() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("无法确定默认数据库路径: {err}");
                process::exit(1);
            }
        },
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("无法创建数据库目录 {}: {err}", parent.display());
            process::exit(1);
        }
    }

    let db = match Db::open(&path) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("无法打开数据库 {}: {err}", path.display());
            process::exit(1);
        }
    };

    println!(
        "PyClipboardHistory (Rust) 拼音回填 v{}",
        pyclip_core::version()
    );
    println!("数据库: {}", path.display());

    match db.backfill_pinyin() {
        Ok(report) => {
            println!(
                "[backfill] 处理 {} 条，跳过 {} 条",
                report.updated, report.skipped
            );
            if let Err(err) = db.checkpoint() {
                eprintln!("[backfill] WAL checkpoint 失败（不影响结果）: {err}");
            }
            println!("[backfill] 完成");
        }
        Err(err) => {
            eprintln!("[backfill] 执行失败，数据未提交: {err}");
            process::exit(1);
        }
    }
}

/// 运行无头探针：打开数据库、启动监听并阻塞等待。
fn run_probe(options: &Options) {
    let path = match &options.db_path {
        Some(path) => path.clone(),
        None => match Db::default_path() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("无法确定默认数据库路径: {err}");
                process::exit(1);
            }
        },
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("无法创建数据库目录 {}: {err}", parent.display());
            process::exit(1);
        }
    }

    let db = match Db::open(&path) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("无法打开数据库 {}: {err}", path.display());
            process::exit(1);
        }
    };

    println!(
        "PyClipboardHistory (Rust) 无头探针 v{}",
        pyclip_core::version()
    );
    println!("数据库: {}", path.display());
    println!("轮询间隔: {} ms", options.interval_ms);
    println!("监听中，按 Ctrl+C 退出……");

    // 隐私配置与 GUI 一致：从数据库 app_settings 读取，缺失或损坏时回退默认值。
    let stored_privacy = match db.get_app_setting(crate::session::PRIVACY_SETTING_KEY) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("[privacy] 读取隐私配置失败，已回退默认设置: {err}");
            None
        }
    };
    let privacy = stored_privacy
        .and_then(|raw| match pyclip_core::PrivacyConfig::from_json(&raw) {
            Ok(config) => Some(config),
            Err(err) => {
                eprintln!("[privacy] 隐私配置解析失败，已回退默认设置: {err}");
                None
            }
        })
        .unwrap_or_default();

    let mut monitor = ClipboardMonitor::new(
        Arc::new(Mutex::new(db)),
        Duration::from_millis(options.interval_ms),
    )
    .with_privacy_config(privacy);

    if let Err(err) = monitor.start_with_handler(|capture| {
        let preview: String = capture.preview.chars().take(60).collect();
        let preview = preview.replace(['\r', '\n'], " ");
        println!(
            "捕获 #{} [{}] 预览: {preview}",
            capture.id, capture.timestamp
        );
    }) {
        eprintln!("启动监听失败: {err}");
        process::exit(1);
    }

    // 监听线程在后台运行，主线程保持存活直到进程被终止。
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
