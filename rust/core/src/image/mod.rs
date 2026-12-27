//! 图片捕获管线。
//!
//! 将剪贴板 RGBA 像素编码为 PNG 原图与 200px 内的 WebP 缩略图，按 MD5 去重入库；
//! 目录一律从数据库路径派生，保证 `--db` 临时库与真实用户数据完全隔离。
//!
//! 与 Electron 版 `src/main/imageWorker.js` + `db.js` 的语义对齐：
//! - 哈希基于 RGBA 像素字节（arboard 已返回 RGBA，无需 BGRA 交换）；
//! - 原图 PNG、缩略图 WebP quality 80、`fit: inside` 且不放大；
//! - 重复内容提升时间戳并删除刚写的重复文件；
//! - 任一编码/写盘失败回滚已写文件。

mod cleanup;
mod pipeline;
mod store;

#[cfg(test)]
mod tests;

pub use cleanup::{CleanupReport, OPTIMIZED_MARKER, run_one_shot_cleanup};
pub use pipeline::{
    IMAGE_PREVIEW, ImageCapture, ImageError, PreparedImage, THUMBNAIL_MAX, WEBP_QUALITY,
    finalize_image, finalize_image_deferred_unlink, prepare_image, process_image, thumbnail_size,
};
pub use store::{ImageStore, PreviewImage};

/// 计算 RGBA 像素字节的 MD5（小写十六进制），与 Electron `crypto.createHash('md5')` 一致。
pub fn rgba_hash(rgba: &[u8]) -> String {
    use md5::{Digest, Md5};

    let mut hasher = Md5::new();
    hasher.update(rgba);
    hex::encode(hasher.finalize())
}
