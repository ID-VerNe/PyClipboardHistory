//! PyClipboardHistory 的桌面应用入口。
//!
//! 当前提供两种运行模式：
//! - 默认：打印核心库版本（脚手架阶段，GUI 尚未实现）；
//! - `--probe`：无头文本剪贴板探针，轮询剪贴板并把捕获写入数据库，
//!   用于在不启动 GUI 的情况下验证监听链路。

use std::path::PathBuf;
use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use pyclip_core::{ClipboardMonitor, Db};

/// 默认轮询间隔（毫秒）。
const DEFAULT_INTERVAL_MS: u64 = 200;

const USAGE: &str = "\
用法: pyclip-app [--probe] [--db <path>] [--interval-ms <n>]

  --probe            启动无头文本剪贴板探针
  --db <path>        指定数据库路径（默认 ~/.pyclipboard-history/storage/clipboard.db）
  --interval-ms <n>  轮询间隔（毫秒，默认 200）
  -h, --help         显示帮助";

/// 探针参数。
struct ProbeOptions {
    db_path: Option<PathBuf>,
    interval_ms: u64,
}

fn main() {
    let mut probe = false;
    let mut options = ProbeOptions {
        db_path: None,
        interval_ms: DEFAULT_INTERVAL_MS,
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--probe" => probe = true,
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

    if !probe {
        println!("PyClipboardHistory (Rust) v{}", pyclip_core::version());
        println!("脚手架阶段：GUI 尚未实现，详见 issue #2。");
        println!("提示：使用 --probe 运行无头文本剪贴板探针。");
        return;
    }

    run_probe(options);
}

/// 运行无头探针：打开数据库、启动监听并阻塞等待。
fn run_probe(options: ProbeOptions) {
    let path = match options.db_path {
        Some(path) => path,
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

    let mut monitor = ClipboardMonitor::new(
        Arc::new(Mutex::new(db)),
        Duration::from_millis(options.interval_ms),
    );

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
