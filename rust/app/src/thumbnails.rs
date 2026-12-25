//! 列表缩略图纹理缓存。
//!
//! 设计要点：
//! - 只在 UI 线程上传纹理；WebP 解码在独立的解码线程完成；
//! - 缓存同时受条目数与估算字节数约束，淘汰时释放 `TextureHandle`（GPU 纹理）；
//! - 同一路径只会提交一次解码任务；失败路径用占位样式兜底，不反复重试。

use std::path::Path;

use eframe::egui::{self, TextureHandle};
use pyclip_core::ImageStore;

use crate::texture_cache::{AsyncTextureCache, DecodedTexture, TextureCacheConfig, TextureState};

/// 缓存条目数上限。
///
/// 覆盖列表单次最多加载的 [`crate::list::MAX_ITEMS`] 条，避免在“图片”筛选下
/// 浏览满 500 条时出现 LRU 淘汰——回滚后重复解码、占位闪烁与解码线程积压。
pub const MAX_ENTRIES: usize = 512;
/// 纹理估算字节上限（64MB）。
///
/// 实测单张缩略图约 96KB（155×155 RGBA），512 张约 48MB，64MB 上限可完整容纳
/// 一屏列表窗口内的全部缩略图。
pub const MAX_BYTES: usize = 64 * 1024 * 1024;

// 编译期保证缓存容量能完整覆盖列表单次最多加载的条目数（500 条约 48MB）。
const _: () = assert!(MAX_ENTRIES >= crate::list::MAX_ITEMS);
const _: () = assert!(MAX_BYTES >= crate::list::MAX_ITEMS * 96 * 1024);

/// 一次缩略图查询结果。
pub enum ThumbnailState {
    /// 纹理已就绪；克隆句柄开销极小。
    Ready(TextureHandle),
    /// 正在解码。
    Loading,
    /// 文件缺失或解码失败。
    Failed,
}

/// 有界 LRU 缩略图纹理缓存。
pub struct ThumbnailCache {
    inner: AsyncTextureCache<()>,
}

impl ThumbnailCache {
    /// 创建缓存并启动解码线程。
    pub fn new(store: ImageStore, ctx: egui::Context) -> Self {
        let inner = AsyncTextureCache::new(
            TextureCacheConfig {
                max_entries: MAX_ENTRIES,
                max_bytes: MAX_BYTES,
                thread_name: "pyclip-thumb-decode",
                texture_prefix: "thumb:",
                log_tag: "thumb",
                spawn_error_label: "无法启动缩略图解码线程",
                decode_error_label: "解码缩略图失败",
                decode: move |path: &Path| {
                    store
                        .decode_thumbnail_rgba(path)
                        .map(|(width, height, rgba)| DecodedTexture {
                            width,
                            height,
                            rgba,
                            metadata: (),
                        })
                        .map_err(|err| err.to_string())
                },
            },
            ctx,
        );
        Self { inner }
    }

    /// 查询缩略图纹理；未命中时提交异步解码并返回 `Loading`。
    pub fn get(&mut self, path: &str) -> ThumbnailState {
        match self.inner.get(path) {
            TextureState::Ready { texture, .. } => ThumbnailState::Ready(texture),
            TextureState::Loading => ThumbnailState::Loading,
            TextureState::Failed => ThumbnailState::Failed,
        }
    }

    /// 排空解码结果并上传纹理；每帧在 logic 中调用。
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.inner.poll(ctx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn key(index: usize) -> PathBuf {
        PathBuf::from(format!("C:/thumbs/{index:03}.webp"))
    }

    #[test]
    fn capacity_covers_max_list_items() {
        // 编译期断言见常量区的 `const _` 校验；这里用运行期值再核对一次。
        let items = crate::list::MAX_ITEMS;
        let entries: usize = MAX_ENTRIES;
        let bytes: usize = MAX_BYTES;
        assert!(entries >= items);
        // 按单张缩略图约 96KB 估算，500 条约 48MB。
        assert!(bytes >= items * 96 * 1024);
    }

    #[test]
    fn full_window_fits_without_eviction() {
        let mut cache = ThumbnailCache {
            inner: AsyncTextureCache::without_decoder(MAX_ENTRIES, MAX_BYTES),
        };
        for index in 0..crate::list::MAX_ITEMS {
            cache.get(&key(index).to_string_lossy());
        }
        assert_eq!(cache.inner.len(), crate::list::MAX_ITEMS);
        assert_eq!(cache.inner.order_len(), crate::list::MAX_ITEMS);
    }

    #[test]
    fn least_recently_used_entry_is_evicted_beyond_capacity() {
        let mut cache = ThumbnailCache {
            inner: AsyncTextureCache::without_decoder(MAX_ENTRIES, MAX_BYTES),
        };
        for index in 0..MAX_ENTRIES {
            cache.get(&key(index).to_string_lossy());
        }
        // 重新访问最早的一条：它应被移到 MRU 端，不再最先淘汰。
        cache.get(&key(0).to_string_lossy());
        cache.get("C:/thumbs/over.webp");
        assert_eq!(cache.inner.len(), MAX_ENTRIES);
        assert!(cache.inner.contains(&key(0)));
        assert!(!cache.inner.contains(&key(1)));
        assert!(cache.inner.contains(&PathBuf::from("C:/thumbs/over.webp")));
    }
}
