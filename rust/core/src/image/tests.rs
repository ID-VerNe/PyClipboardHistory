//! 图片管线单元测试：全部使用合成 RGBA 与临时目录，不触碰真实剪贴板/用户数据。

use std::fs;
use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::db::{Db, HistoryFilter};

/// 临时数据库 + 与之配套的图片目录。
fn temp_env() -> (TempDir, Db, ImageStore) {
    let dir = tempfile::tempdir().expect("创建临时目录失败");
    let db_path = dir.path().join("clipboard.db");
    let db = Db::open(&db_path).expect("打开数据库失败");
    let store = ImageStore::from_db_path(&db_path);
    (dir, db, store)
}

/// 生成确定性的 RGBA 渐变图。
fn gradient(width: u32, height: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..height {
        for x in 0..width {
            rgba.push((x % 256) as u8);
            rgba.push((y % 256) as u8);
            rgba.push(((x + y) % 256) as u8);
            rgba.push(255);
        }
    }
    rgba
}

fn decode_png(bytes: &[u8]) -> (u32, u32) {
    let image =
        image::load_from_memory_with_format(bytes, image::ImageFormat::Png).expect("PNG 应可解码");
    (image.width(), image.height())
}

fn png_paths(store: &ImageStore) -> Vec<std::path::PathBuf> {
    list_files(store.images_dir())
}

fn thumb_paths(store: &ImageStore) -> Vec<std::path::PathBuf> {
    list_files(store.thumbnails_dir())
}

fn list_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

#[test]
fn thumbnail_size_limits_longest_edge_and_never_enlarges() {
    assert_eq!(thumbnail_size(400, 100), (200, 50));
    assert_eq!(thumbnail_size(100, 400), (50, 200));
    assert_eq!(thumbnail_size(100, 100), (100, 100));
    assert_eq!(thumbnail_size(200, 200), (200, 200));
    assert_eq!(thumbnail_size(1, 1000), (1, 200));
}

#[test]
fn prepares_png_and_webp_with_bounded_thumbnail() {
    let (_dir, _db, store) = temp_env();
    let rgba = gradient(320, 120);
    let prepared = prepare_image(&store, 320, 120, &rgba).expect("编码应成功");

    let png_bytes = fs::read(&prepared.png_path).expect("PNG 应存在");
    assert_eq!(decode_png(&png_bytes), (320, 120));

    let (thumb_width, thumb_height, _) = store
        .decode_thumbnail_rgba(&prepared.thumb_path)
        .expect("WebP 缩略图应可解码");
    assert_eq!((thumb_width, thumb_height), (200, 75));
    assert!(thumb_width.max(thumb_height) <= THUMBNAIL_MAX);

    // 小图不放大。
    let small = gradient(50, 30);
    let small_prepared = prepare_image(&store, 50, 30, &small).expect("编码应成功");
    let (small_width, small_height, _) = store
        .decode_thumbnail_rgba(&small_prepared.thumb_path)
        .expect("缩略图应可解码");
    assert_eq!((small_width, small_height), (50, 30));
}

#[test]
fn hash_is_stable_and_matches_md5_of_rgba() {
    assert_eq!(rgba_hash(&[]), "d41d8cd98f00b204e9800998ecf8427e");

    let rgba = gradient(8, 4);
    assert_eq!(rgba_hash(&rgba), rgba_hash(&rgba.clone()));

    let mut changed = rgba.clone();
    changed[0] = changed[0].wrapping_add(1);
    assert_ne!(rgba_hash(&rgba), rgba_hash(&changed));
}

#[test]
fn process_image_writes_expected_row() {
    let (_dir, db, store) = temp_env();
    let rgba = gradient(40, 20);
    let capture = process_image(&db, &store, 40, 20, &rgba).expect("处理应成功");

    let entry = db.get_by_id(capture.id).unwrap().expect("记录应存在");
    assert_eq!(entry.data_type, "IMAGE");
    assert_eq!(entry.preview.as_deref(), Some(IMAGE_PREVIEW));
    assert_eq!(entry.content, capture.content);
    assert_eq!(
        entry.thumbnail_path.as_deref(),
        capture.thumbnail_path.as_deref()
    );
    assert!(Path::new(&entry.content).starts_with(store.images_dir()));
    assert!(
        Path::new(entry.thumbnail_path.as_deref().unwrap()).starts_with(store.thumbnails_dir())
    );
    assert_eq!(db.get_by_hash(&rgba_hash(&rgba)).unwrap(), Some(capture.id));
    assert!(!capture.duplicate);
}

#[test]
fn duplicate_image_reuses_row_and_removes_new_files() {
    let (_dir, db, store) = temp_env();
    let rgba = gradient(64, 32);
    let first = process_image(&db, &store, 64, 32, &rgba).expect("首次处理应成功");

    // 把时间戳改到过去，便于验证去重时提升。
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE clipboard_history SET timestamp = '2000-01-01 00:00:00' WHERE id = ?",
        [first.id],
    )
    .unwrap();

    let prepared = prepare_image(&store, 64, 32, &rgba).expect("二次编码应成功");
    let duplicate_png = prepared.png_path.clone();
    let duplicate_thumb = prepared.thumb_path.clone();
    let second = finalize_image(&db, prepared).expect("二次入库应成功");

    assert!(second.duplicate);
    assert_eq!(second.id, first.id);
    assert_eq!(second.content, first.content, "重复内容应复用原文件路径");
    assert!(!duplicate_png.exists(), "刚写的重复 PNG 应被删除");
    assert!(!duplicate_thumb.exists(), "刚写的重复缩略图应被删除");
    assert!(Path::new(&first.content).exists(), "原图应保留");
    assert!(Path::new(first.thumbnail_path.as_deref().unwrap()).exists());

    assert_eq!(db.history_count().unwrap(), 1, "重复内容不应新增行");
    let entry = db.get_by_id(first.id).unwrap().expect("记录应存在");
    assert_ne!(entry.timestamp, "2000-01-01 00:00:00", "timestamp 应提升");

    let rows = db.get_history(HistoryFilter::Image, None, 10, 0).unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn encode_failure_rolls_back_written_png() {
    let (_dir, _db, store) = temp_env();
    store.ensure_dirs().unwrap();
    let png = store.images_dir().join("img_rollback.png");
    // 缩略图路径指向一个目录，写入必然失败。
    let thumb = store.thumbnails_dir().join("thumb_rollback.webp");
    fs::create_dir_all(&thumb).unwrap();

    let rgba = gradient(16, 16);
    let result = super::pipeline::encode_to_paths(&png, &thumb, 16, 16, &rgba);
    assert!(result.is_err(), "缩略图写入失败应返回错误");
    assert!(!png.exists(), "失败后已写的 PNG 应被回滚删除");
}

#[test]
fn same_millisecond_names_do_not_overwrite() {
    let (_dir, _db, store) = temp_env();
    store.ensure_dirs().unwrap();

    let (first_png, first_thumb) = store.next_paths().unwrap();
    fs::write(&first_png, b"x").unwrap();
    fs::write(&first_thumb, b"x").unwrap();

    let (second_png, second_thumb) = store.next_paths().unwrap();
    assert_ne!(first_png, second_png);
    assert_ne!(first_thumb, second_thumb);
}

#[test]
fn path_traversal_is_rejected() {
    let (dir, _db, store) = temp_env();
    store.ensure_dirs().unwrap();

    let outside = dir.path().join("evil.png");
    fs::write(&outside, b"evil").unwrap();

    assert!(!store.is_within_images(&outside));
    assert!(matches!(
        store.read_original(&outside),
        Err(ImageError::OutsideImages(_))
    ));
    assert!(!store.remove_file(&outside));
    assert!(outside.exists(), "目录外文件不应被删除");

    let traversal = store.images_dir().join("..").join("evil.png");
    assert!(!store.is_within_images(&traversal));
}

#[test]
fn deleting_entry_files_removes_original_and_thumbnail() {
    let (_dir, db, store) = temp_env();
    let rgba = gradient(32, 32);
    let capture = process_image(&db, &store, 32, 32, &rgba).unwrap();

    let content = Path::new(&capture.content).to_path_buf();
    let thumbnail = Path::new(capture.thumbnail_path.as_deref().unwrap()).to_path_buf();

    store.remove_entry_files(Some(&capture.content), capture.thumbnail_path.as_deref());
    assert!(!content.exists());
    assert!(!thumbnail.exists());
}

#[test]
fn one_shot_cleanup_removes_only_orphans_and_writes_marker() {
    let (_dir, db, store) = temp_env();
    let rgba = gradient(24, 24);
    let capture = process_image(&db, &store, 24, 24, &rgba).unwrap();

    // 遗留 preview_base64 置空验证。
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute(
        "UPDATE clipboard_history SET preview_base64 = 'legacy' WHERE id = ?",
        [capture.id],
    )
    .unwrap();

    // 植入两个孤儿文件。
    let orphan_png = store.images_dir().join("img_orphan.png");
    let orphan_thumb = store.thumbnails_dir().join("thumb_orphan.webp");
    fs::write(&orphan_png, b"orphan").unwrap();
    fs::write(&orphan_thumb, b"orphan").unwrap();

    let report = run_one_shot_cleanup(&db, &store).expect("清理应成功");
    assert!(!report.skipped);
    assert_eq!(report.orphans_removed, 2);
    assert!(!orphan_png.exists());
    assert!(!orphan_thumb.exists());
    assert!(Path::new(&capture.content).exists(), "有引用原图应保留");
    assert!(Path::new(capture.thumbnail_path.as_deref().unwrap()).exists());
    assert!(store.thumbnails_dir().is_dir(), "thumbnails 目录不应被删除");
    assert!(store.data_dir().join(OPTIMIZED_MARKER).exists());

    let cleared: Option<String> = conn
        .query_row(
            "SELECT preview_base64 FROM clipboard_history WHERE id = ?",
            [capture.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(cleared.is_none(), "preview_base64 应被置空");

    // 第二次执行直接跳过。
    let second = run_one_shot_cleanup(&db, &store).expect("二次清理应成功");
    assert!(second.skipped);
    assert_eq!(second.orphans_removed, 0);
}

#[test]
fn cleanup_without_marker_still_works_when_images_dir_missing() {
    let (_dir, db, store) = temp_env();
    // 不创建 images 目录，清理应只写标记而不报错。
    let report = run_one_shot_cleanup(&db, &store).expect("清理应成功");
    assert!(!report.skipped);
    assert_eq!(report.orphans_removed, 0);
    assert!(store.data_dir().join(OPTIMIZED_MARKER).exists());
}

#[test]
fn image_and_thumbnail_directories_derive_from_db_path() {
    let (_dir, _db, store) = temp_env();
    assert!(store.images_dir().ends_with(Path::new("images")));
    assert!(store.thumbnails_dir().ends_with(Path::new("thumbnails")));
    assert_eq!(
        store.thumbnails_dir(),
        store.images_dir().join("thumbnails")
    );
    assert_eq!(store.data_dir(), store.images_dir().parent().unwrap());
    assert!(png_paths(&store).is_empty());
    assert!(thumb_paths(&store).is_empty());
}

#[test]
fn decode_preview_downscales_to_max_side_and_reports_original_size() {
    let (_dir, _db, store) = temp_env();
    let prepared = prepare_image(&store, 640, 360, &gradient(640, 360)).expect("准备图片失败");
    let preview = store
        .decode_preview_rgba(&prepared.png_path, 480)
        .expect("解码预览失败");
    assert_eq!(
        (preview.original_width, preview.original_height),
        (640, 360),
        "应保留原图尺寸供界面标注"
    );
    assert_eq!((preview.width, preview.height), (480, 270));
    assert_eq!(preview.rgba.len(), 480 * 270 * 4);
}

#[test]
fn decode_preview_keeps_small_images_and_rejects_outside_paths() {
    let (dir, _db, store) = temp_env();
    let prepared = prepare_image(&store, 120, 80, &gradient(120, 80)).expect("准备图片失败");
    let preview = store
        .decode_preview_rgba(&prepared.png_path, 480)
        .expect("解码预览失败");
    assert_eq!((preview.width, preview.height), (120, 80), "小图不放大");
    assert_eq!((preview.original_width, preview.original_height), (120, 80));

    let outside = dir.path().join("outside.png");
    fs::write(&outside, b"not an image").expect("写文件失败");
    assert!(matches!(
        store.decode_preview_rgba(&outside, 480),
        Err(ImageError::OutsideImages(_))
    ));
}
