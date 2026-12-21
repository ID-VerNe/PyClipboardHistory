//! 列表缩略图纹理缓存。
//!
//! 设计要点：
//! - 只在 UI 线程上传纹理；WebP 解码在独立的解码线程完成；
//! - 缓存同时受条目数与估算字节数约束，淘汰时释放 `TextureHandle`（GPU 纹理）；
//! - 同一路径只会提交一次解码任务；失败路径用占位样式兜底，不反复重试。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use pyclip_core::ImageStore;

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

struct Entry {
    state: EntryState,
    bytes: usize,
}

enum EntryState {
    Loading,
    Ready(TextureHandle),
    Failed,
}

/// 解码线程回传的结果。
struct DecodeResult {
    path: PathBuf,
    result: Result<(u32, u32, Vec<u8>), String>,
}

/// 有界 LRU 缩略图纹理缓存。
pub struct ThumbnailCache {
    entries: HashMap<PathBuf, Entry>,
    /// 最近使用的在队尾，头部队列最先淘汰。
    order: VecDeque<PathBuf>,
    bytes: usize,
    decode_tx: Option<Sender<PathBuf>>,
    result_rx: Receiver<DecodeResult>,
    pending: HashSet<PathBuf>,
}

impl ThumbnailCache {
    /// 创建缓存并启动解码线程。
    pub fn new(store: ImageStore, ctx: egui::Context) -> Self {
        let (decode_tx, job_rx) = mpsc::channel::<PathBuf>();
        let (result_tx, result_rx) = mpsc::channel::<DecodeResult>();
        let spawned = thread::Builder::new()
            .name("pyclip-thumb-decode".to_owned())
            .spawn(move || {
                while let Ok(path) = job_rx.recv() {
                    let result = store
                        .decode_thumbnail_rgba(&path)
                        .map_err(|err| err.to_string());
                    if result_tx.send(DecodeResult { path, result }).is_err() {
                        break;
                    }
                    // 解码完成后唤醒 UI 上传纹理。
                    ctx.request_repaint();
                }
            });
        if let Err(err) = spawned {
            eprintln!("[thumb] 无法启动缩略图解码线程: {err}");
        }
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            decode_tx: Some(decode_tx),
            result_rx,
            pending: HashSet::new(),
        }
    }

    /// 查询缩略图纹理；未命中时提交异步解码并返回 `Loading`。
    pub fn get(&mut self, path: &str) -> ThumbnailState {
        if path.is_empty() {
            return ThumbnailState::Failed;
        }
        let key = PathBuf::from(path);

        if let Some(entry) = self.entries.get(&key) {
            let state = match &entry.state {
                EntryState::Ready(texture) => ThumbnailState::Ready(texture.clone()),
                EntryState::Loading => ThumbnailState::Loading,
                EntryState::Failed => ThumbnailState::Failed,
            };
            self.touch(&key);
            return state;
        }

        self.entries.insert(
            key.clone(),
            Entry {
                state: EntryState::Loading,
                bytes: 0,
            },
        );
        self.order.push_back(key.clone());
        self.pending.insert(key.clone());
        if let Some(tx) = &self.decode_tx {
            if tx.send(key).is_err() {
                self.mark_failed(&PathBuf::from(path));
            }
        } else {
            self.mark_failed(&PathBuf::from(path));
        }
        self.evict();
        ThumbnailState::Loading
    }

    /// 排空解码结果并上传纹理；每帧在 logic 中调用。
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.result_rx.try_recv() {
            self.pending.remove(&result.path);
            match result.result {
                Ok((width, height, rgba)) => {
                    let bytes = rgba.len();
                    let image = ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let texture = ctx.load_texture(
                        format!("thumb:{}", result.path.display()),
                        image,
                        TextureOptions::LINEAR,
                    );
                    if let Some(entry) = self.entries.get_mut(&result.path) {
                        self.bytes = self.bytes.saturating_sub(entry.bytes) + bytes;
                        entry.state = EntryState::Ready(texture);
                        entry.bytes = bytes;
                    } else {
                        // 解码期间条目可能已被淘汰，直接丢弃纹理。
                        drop(texture);
                    }
                }
                Err(err) => {
                    eprintln!("[thumb] 解码缩略图失败 {}: {err}", result.path.display());
                    self.mark_failed(&result.path);
                }
            }
        }
        self.evict();
    }

    /// 把 key 移到 LRU 队尾。
    fn touch(&mut self, key: &PathBuf) {
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
            self.order.push_back(key.clone());
        }
    }

    fn mark_failed(&mut self, key: &PathBuf) {
        if let Some(entry) = self.entries.get_mut(key) {
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            entry.bytes = 0;
            entry.state = EntryState::Failed;
        }
        self.pending.remove(key);
    }

    /// 超过条目数或字节上限时从队头淘汰。
    fn evict(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
            self.pending.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 不挂解码线程的缓存：`get` 只登记条目（随后立即标记为失败），不涉及纹理上传。
    fn cache_without_decoder() -> ThumbnailCache {
        let (_result_tx, result_rx) = mpsc::channel::<DecodeResult>();
        ThumbnailCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            decode_tx: None,
            result_rx,
            pending: HashSet::new(),
        }
    }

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
        let mut cache = cache_without_decoder();
        for index in 0..crate::list::MAX_ITEMS {
            cache.get(&key(index).to_string_lossy());
        }
        assert_eq!(cache.entries.len(), crate::list::MAX_ITEMS);
        assert_eq!(cache.order.len(), crate::list::MAX_ITEMS);
    }

    #[test]
    fn least_recently_used_entry_is_evicted_beyond_capacity() {
        let mut cache = cache_without_decoder();
        for index in 0..MAX_ENTRIES {
            cache.get(&key(index).to_string_lossy());
        }
        // 重新访问最早的一条：它应被移到 MRU 端，不再最先淘汰。
        cache.get(&key(0).to_string_lossy());
        cache.get("C:/thumbs/over.webp");
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(cache.entries.contains_key(&key(0)));
        assert!(!cache.entries.contains_key(&key(1)));
        assert!(
            cache
                .entries
                .contains_key(&PathBuf::from("C:/thumbs/over.webp"))
        );
    }
}
