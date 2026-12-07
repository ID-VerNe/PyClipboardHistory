//! 一次性优化：清空遗留 `preview_base64` 并删除无数据库引用的孤儿图片文件。

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::Path;

use super::{ImageError, ImageStore};
use crate::db::Db;

/// 一次性清理完成标记文件名（位于数据库所在目录）。
pub const OPTIMIZED_MARKER: &str = ".optimized_v1";

/// 一次性清理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanupReport {
    /// 标记已存在而跳过。
    pub skipped: bool,
    /// 删除的孤儿文件数量。
    pub orphans_removed: usize,
}

/// 与 Electron `db.js` 对齐的一次性清理。
///
/// 标记不存在时执行：清空 `preview_base64`、删除 `images` 与 `images/thumbnails`
/// 中没有 DB 引用（按 basename）的文件，成功后写入标记。失败返回错误且不写标记，
/// 由调用方记录日志，不 panic、不阻塞启动。
///
/// 与 Electron 的差异：只删除普通文件、不删除目录。这样 `thumbnails` 子目录
/// 不会被误当成孤儿递归删除。
pub fn run_one_shot_cleanup(db: &Db, store: &ImageStore) -> Result<CleanupReport, ImageError> {
    let marker = store.data_dir().join(OPTIMIZED_MARKER);
    if marker.exists() {
        return Ok(CleanupReport {
            skipped: true,
            orphans_removed: 0,
        });
    }

    db.clear_preview_base64()?;

    let mut referenced: HashSet<OsString> = HashSet::new();
    for (content, thumbnail) in db.image_paths()? {
        for candidate in [content, thumbnail].into_iter().flatten() {
            if let Some(name) = Path::new(&candidate).file_name() {
                referenced.insert(name.to_os_string());
            }
        }
    }

    let mut orphans_removed = 0;
    for dir in [store.images_dir(), store.thumbnails_dir()] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let path = entry.path();
            let is_referenced = path
                .file_name()
                .map(|name| referenced.contains(name))
                .unwrap_or(false);
            if !is_referenced && fs::remove_file(&path).is_ok() {
                orphans_removed += 1;
            }
        }
    }

    // 最后写标记；写失败则下次启动重试。
    fs::write(&marker, b"done")?;

    Ok(CleanupReport {
        skipped: false,
        orphans_removed,
    })
}
