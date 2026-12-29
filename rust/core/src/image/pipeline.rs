//! 图片编码、写盘、去重与回滚。

use std::fs;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use image::ImageEncoder;
use image::RgbaImage;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use thiserror::Error;

use super::ImageStore;
use super::rgba_hash;
use crate::db::{Db, DbError, HistoryEntry, ImagePathPair};

/// 图片条目的 preview 文案，与 Electron 版一致。
pub const IMAGE_PREVIEW: &str = "[Image]";
/// 缩略图最长边（像素）。
pub const THUMBNAIL_MAX: u32 = 200;
/// WebP 有损质量，与 Electron `sharp.webp({ quality: 80 })` 对齐。
pub const WEBP_QUALITY: f32 = 80.0;

/// 图片管线错误。
#[derive(Debug, Error)]
pub enum ImageError {
    /// 尺寸与像素字节数不匹配。
    #[error("图片尺寸无效: {width}x{height}，字节长度 {bytes}")]
    InvalidDimensions {
        width: u32,
        height: u32,
        bytes: usize,
    },
    /// PNG/WebP 编码失败。
    #[error("图片编码失败: {0}")]
    Encode(String),
    /// 文件系统错误。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    /// 数据库错误。
    #[error("数据库错误: {0}")]
    Db(#[from] DbError),
    /// 路径不在图片目录内（防止路径穿越）。
    #[error("路径不在图片目录内: {0}")]
    OutsideImages(PathBuf),
    /// 写入后无法读回数据库记录。
    #[error("图片记录不存在: {0}")]
    MissingEntry(i64),
    /// 图片解码失败。
    #[error("图片解码失败: {0}")]
    Decode(String),
}

/// 一次图片捕获的结果，供 GUI 增量刷新列表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageCapture {
    /// 数据库记录 id（重复内容为原 id）。
    pub id: i64,
    /// 数据库时间戳（`YYYY-MM-DD HH:MM:SS`）。
    pub timestamp: String,
    /// 固定为 `[Image]`。
    pub preview: String,
    /// 原图路径（数据库 content）。
    pub content: String,
    /// 缩略图路径。
    pub thumbnail_path: Option<String>,
    /// 原图宽度。
    pub width: u32,
    /// 原图高度。
    pub height: u32,
    /// 该记录当前的收藏状态。
    pub is_favorite: bool,
    /// 该记录当前所属的自定义分组 id（重复内容可能早已归属某分组）。
    pub group_id: Option<i64>,
    /// 是否为重复内容（复用原记录）。
    pub duplicate: bool,
}

impl ImageCapture {
    fn from_entry(entry: HistoryEntry, width: u32, height: u32, duplicate: bool) -> Self {
        Self {
            id: entry.id,
            timestamp: entry.timestamp,
            preview: entry.preview.unwrap_or_else(|| IMAGE_PREVIEW.to_owned()),
            content: entry.content,
            thumbnail_path: entry.thumbnail_path,
            width,
            height,
            is_favorite: entry.is_favorite,
            group_id: entry.group_id,
            duplicate,
        }
    }
}

/// 已编码落盘、尚未入库的图片。
#[derive(Debug, Clone)]
pub struct PreparedImage {
    /// RGBA 像素字节的 MD5。
    pub hash: String,
    /// 原图 PNG 路径。
    pub png_path: PathBuf,
    /// 缩略图 WebP 路径。
    pub thumb_path: PathBuf,
    /// 原图宽度。
    pub width: u32,
    /// 原图高度。
    pub height: u32,
}

/// 计算缩略图尺寸：最长边不超过 200、保持宽高比、小图不放大。
pub fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    if width <= THUMBNAIL_MAX && height <= THUMBNAIL_MAX {
        return (width, height);
    }
    let scale = THUMBNAIL_MAX as f64 / width.max(height) as f64;
    let scaled_width = ((width as f64) * scale).round().max(1.0) as u32;
    let scaled_height = ((height as f64) * scale).round().max(1.0) as u32;
    (
        scaled_width.min(THUMBNAIL_MAX),
        scaled_height.min(THUMBNAIL_MAX),
    )
}

/// 编码 PNG 原图与 WebP 缩略图并落盘；任一步失败都会删除已写文件。
pub fn prepare_image(
    store: &ImageStore,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<PreparedImage, ImageError> {
    if width == 0 || height == 0 || rgba.len() != (width as usize) * (height as usize) * 4 {
        return Err(ImageError::InvalidDimensions {
            width,
            height,
            bytes: rgba.len(),
        });
    }

    let hash = rgba_hash(rgba);
    store.ensure_dirs()?;
    let (png_path, thumb_path) = store.next_paths()?;
    encode_to_paths(&png_path, &thumb_path, width, height, rgba)?;

    Ok(PreparedImage {
        hash,
        png_path,
        thumb_path,
        width,
        height,
    })
}

/// 按给定路径编码 PNG 与 WebP；任一失败都会删除已写的半成品。
pub(crate) fn encode_to_paths(
    png_path: &std::path::Path,
    thumb_path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), ImageError> {
    if let Err(err) = write_png(png_path, width, height, rgba) {
        remove_quietly(png_path);
        return Err(err);
    }
    if let Err(err) = write_thumbnail(thumb_path, width, height, rgba) {
        // 回滚：原图已写成功，缩略图失败时一并删除。
        remove_quietly(png_path);
        remove_quietly(thumb_path);
        return Err(err);
    }
    Ok(())
}

/// 入库并处理去重：重复内容提升时间戳并删除刚写的文件；新内容插入记录并清理淘汰图片文件。
pub fn finalize_image(db: &Db, prepared: PreparedImage) -> Result<ImageCapture, ImageError> {
    let (capture, pruned_images) = finalize_image_deferred_unlink(db, prepared)?;
    if !pruned_images.is_empty() {
        let store = ImageStore::from_db_path(db.path());
        for (img, thumb) in &pruned_images {
            store.remove_entry_files(img.as_deref(), thumb.as_deref());
        }
    }
    Ok(capture)
}

/// 入库并处理去重，但把淘汰图片文件的删除推迟给调用方（供持有 `Mutex<Db>` 的后台线程在释锁后删除）。
pub fn finalize_image_deferred_unlink(
    db: &Db,
    prepared: PreparedImage,
) -> Result<(ImageCapture, Vec<ImagePathPair>), ImageError> {
    if let Some(id) = db.get_by_hash(&prepared.hash)? {
        db.bump_timestamp(id)?;
        let entry = db.get_by_id(id)?.ok_or(ImageError::MissingEntry(id))?;
        // 内容已存在：把本次刚写的重复文件交给调用方在释锁后删除，保留原记录指向的文件。
        let dup_pair = (
            Some(prepared.png_path.to_string_lossy().into_owned()),
            Some(prepared.thumb_path.to_string_lossy().into_owned()),
        );
        return Ok((
            ImageCapture::from_entry(entry, prepared.width, prepared.height, true),
            vec![dup_pair],
        ));
    }

    let content = prepared.png_path.to_string_lossy().into_owned();
    let thumbnail = prepared.thumb_path.to_string_lossy().into_owned();
    let (id, pruned_images) = match db.add_entry_returning_pruned_images(
        "IMAGE",
        &content,
        &prepared.hash,
        Some(IMAGE_PREVIEW),
        Some(&thumbnail),
    ) {
        Ok(res) => res,
        Err(err) => {
            // 入库失败：回滚已写文件，避免留下孤儿。
            remove_quietly(&prepared.png_path);
            remove_quietly(&prepared.thumb_path);
            return Err(err.into());
        }
    };

    match db.get_by_id(id) {
        Ok(Some(entry)) => Ok((
            ImageCapture::from_entry(entry, prepared.width, prepared.height, false),
            pruned_images,
        )),
        Ok(None) => {
            remove_quietly(&prepared.png_path);
            remove_quietly(&prepared.thumb_path);
            Err(ImageError::MissingEntry(id))
        }
        // 记录已插入，查询失败时保留文件，避免数据库指向不存在的文件。
        Err(err) => Err(err.into()),
    }
}

/// 编码落盘 + 入库的便捷入口（测试与单次调用使用）。
pub fn process_image(
    db: &Db,
    store: &ImageStore,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<ImageCapture, ImageError> {
    let prepared = prepare_image(store, width, height, rgba)?;
    finalize_image(db, prepared)
}

/// PNG 编码（RGBA8）。
fn write_png(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), ImageError> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    PngEncoder::new(&mut writer)
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|err| ImageError::Encode(err.to_string()))?;
    writer.flush()?;
    Ok(())
}

/// WebP 有损编码（quality 80）；缩略图按需 Lanczos3 缩小。
fn write_thumbnail(
    path: &std::path::Path,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), ImageError> {
    let (thumb_width, thumb_height) = thumbnail_size(width, height);
    let memory = if (thumb_width, thumb_height) == (width, height) {
        webp::Encoder::from_rgba(rgba, width, height).encode(WEBP_QUALITY)
    } else {
        let source = RgbaImage::from_raw(width, height, rgba.to_vec()).ok_or(
            ImageError::InvalidDimensions {
                width,
                height,
                bytes: rgba.len(),
            },
        )?;
        let resized =
            image::imageops::resize(&source, thumb_width, thumb_height, FilterType::Lanczos3);
        webp::Encoder::from_rgba(resized.as_raw(), thumb_width, thumb_height).encode(WEBP_QUALITY)
    };
    fs::write(path, &*memory)?;
    Ok(())
}

/// 删除文件并忽略错误。
fn remove_quietly(path: &std::path::Path) {
    let _ = fs::remove_file(path);
}
