//! 图片目录与文件操作：目录派生、命名、路径校验与解码。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ImageError;

/// 悬停放大预览的解码结果：原图尺寸 + 缩放后的 RGBA 像素。
#[derive(Debug)]
pub struct PreviewImage {
    /// 原图宽度（像素）。
    pub original_width: u32,
    /// 原图高度（像素）。
    pub original_height: u32,
    /// 预览图宽度（像素），最长边不超过请求的上限。
    pub width: u32,
    /// 预览图高度（像素）。
    pub height: u32,
    /// RGBA8 像素字节。
    pub rgba: Vec<u8>,
}

/// 图片存储目录；由数据库路径派生，默认库即 Electron 的 `storage/images`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageStore {
    images_dir: PathBuf,
    thumbs_dir: PathBuf,
}

impl ImageStore {
    /// 从数据库文件路径派生图片目录：`db_parent/images` 与 `db_parent/images/thumbnails`。
    pub fn from_db_path(db_path: &Path) -> Self {
        let data_dir = db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let images_dir = data_dir.join("images");
        let thumbs_dir = images_dir.join("thumbnails");
        Self {
            images_dir,
            thumbs_dir,
        }
    }

    /// 数据目录（数据库所在目录，一次性清理标记也放在这里）。
    pub fn data_dir(&self) -> &Path {
        self.images_dir
            .parent()
            .unwrap_or(self.images_dir.as_path())
    }

    /// 原图目录。
    pub fn images_dir(&self) -> &Path {
        &self.images_dir
    }

    /// 缩略图目录。
    pub fn thumbnails_dir(&self) -> &Path {
        &self.thumbs_dir
    }

    /// 创建原图与缩略图目录。
    pub fn ensure_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(&self.thumbs_dir)
    }

    /// 生成一对不覆盖已有文件的路径；同一毫秒冲突时毫秒数递增。
    pub fn next_paths(&self) -> io::Result<(PathBuf, PathBuf)> {
        let mut millis = now_millis();
        loop {
            let png = self.images_dir.join(format!("img_{millis}.png"));
            let thumb = self.thumbs_dir.join(format!("thumb_{millis}.webp"));
            if !png.exists() && !thumb.exists() {
                return Ok((png, thumb));
            }
            millis = millis.wrapping_add(1);
        }
    }

    /// 路径是否位于原图目录内（canonicalize 后比较，拦截 `..` 与符号链接穿越）。
    pub fn is_within_images(&self, path: &Path) -> bool {
        let Ok(root) = self.images_dir.canonicalize() else {
            return false;
        };
        let Ok(target) = path.canonicalize() else {
            return false;
        };
        target.starts_with(root)
    }

    /// 校验路径后读取原图字节。
    pub fn read_original(&self, path: &Path) -> Result<Vec<u8>, ImageError> {
        if !self.is_within_images(path) {
            return Err(ImageError::OutsideImages(path.to_path_buf()));
        }
        Ok(fs::read(path)?)
    }

    /// 校验路径后解码原图 PNG 为 RGBA，用于写回剪贴板。
    pub fn decode_original_rgba(&self, path: &Path) -> Result<(u32, u32, Vec<u8>), ImageError> {
        let bytes = self.read_original(path)?;
        decode(&bytes, image::ImageFormat::Png)
    }

    /// 校验路径后解码 WebP 缩略图为 RGBA，用于列表渲染。
    pub fn decode_thumbnail_rgba(&self, path: &Path) -> Result<(u32, u32, Vec<u8>), ImageError> {
        if !self.is_within_images(path) {
            return Err(ImageError::OutsideImages(path.to_path_buf()));
        }
        let bytes = fs::read(path)?;
        decode(&bytes, image::ImageFormat::WebP)
    }

    /// 校验路径后解码原图 PNG，并把最长边缩到不超过 `max_side`（小图不放大）。
    ///
    /// 供悬停放大预览在后台线程调用：返回原图尺寸（界面标注用）与缩放后的
    /// RGBA 像素；`max_side == 0` 视为不缩放。
    pub fn decode_preview_rgba(
        &self,
        path: &Path,
        max_side: u32,
    ) -> Result<PreviewImage, ImageError> {
        let (width, height, rgba) = self.decode_original_rgba(path)?;
        if max_side == 0 || (width <= max_side && height <= max_side) {
            return Ok(PreviewImage {
                original_width: width,
                original_height: height,
                width,
                height,
                rgba,
            });
        }
        let bytes = rgba.len();
        let source = image::RgbaImage::from_raw(width, height, rgba).ok_or(
            ImageError::InvalidDimensions {
                width,
                height,
                bytes,
            },
        )?;
        let scale = max_side as f64 / width.max(height) as f64;
        let target_width = ((width as f64) * scale).round().clamp(1.0, max_side as f64) as u32;
        let target_height = ((height as f64) * scale)
            .round()
            .clamp(1.0, max_side as f64) as u32;
        let resized = image::imageops::thumbnail(&source, target_width, target_height);
        Ok(PreviewImage {
            original_width: width,
            original_height: height,
            width: resized.width(),
            height: resized.height(),
            rgba: resized.into_raw(),
        })
    }

    /// 删除单个文件：仅允许 images 目录内的路径，失败容忍。
    pub fn remove_file(&self, path: &Path) -> bool {
        if !self.is_within_images(path) {
            return false;
        }
        fs::remove_file(path).is_ok()
    }

    /// 删除一条 IMAGE 记录关联的原图与缩略图；失败容忍。
    pub fn remove_entry_files(&self, content: Option<&str>, thumbnail: Option<&str>) {
        for candidate in [content, thumbnail].into_iter().flatten() {
            let path = Path::new(candidate);
            if self.is_within_images(path) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// 计算一条 IMAGE 记录关联的原图与缩略图占用的磁盘字节数（仅统计 images 目录内文件）。
    pub fn entry_files_size(&self, content: Option<&str>, thumbnail: Option<&str>) -> u64 {
        let mut total = 0u64;
        for candidate in [content, thumbnail].into_iter().flatten() {
            let path = Path::new(candidate);
            if self.is_within_images(path) {
                if let Ok(meta) = fs::metadata(path) {
                    if meta.is_file() {
                        total = total.saturating_add(meta.len());
                    }
                }
            }
        }
        total
    }

    /// 计算图片目录与缩略图目录中所有普通文件的总字节数。
    pub fn total_storage_bytes(&self) -> u64 {
        let mut total = 0u64;
        for dir in [&self.images_dir, &self.thumbs_dir] {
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
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        total
    }
}

/// 解码指定格式图片为 RGBA。
fn decode(bytes: &[u8], format: image::ImageFormat) -> Result<(u32, u32, Vec<u8>), ImageError> {
    let image = image::load_from_memory_with_format(bytes, format)
        .map_err(|err| ImageError::Decode(err.to_string()))?
        .to_rgba8();
    Ok((image.width(), image.height(), image.into_raw()))
}

/// 当前 Unix 毫秒时间戳；系统时钟早于纪元时退化为 0。
fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}
