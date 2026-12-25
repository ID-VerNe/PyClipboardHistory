//! 通用异步解码与有界 LRU 纹理缓存。
//!
//! 供列表缩略图（[`crate::thumbnails::ThumbnailCache`]）与悬停放大预览
//! （[`crate::preview::PreviewCache`]）共享：
//! - 后台线程按路径执行解码闭包并在完成后唤醒 UI 重绘；
//! - UI 线程在 `poll` 中排空解码结果并上传 `TextureHandle`；
//! - 条目数与估算字节数双上限约束，超限时按 LRU 顺序淘汰释放 GPU 纹理。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

/// 后台解码线程产出的 RGBA 图像数据与附加元数据。
pub struct DecodedTexture<M> {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub metadata: M,
}

/// 一次纹理查询结果。
pub enum TextureState<M> {
    /// 纹理已就绪；克隆句柄开销极小。
    Ready { texture: TextureHandle, metadata: M },
    /// 正在后台解码。
    Loading,
    /// 文件缺失或解码失败。
    Failed,
}

/// 异步纹理缓存配置。
pub struct TextureCacheConfig<F> {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub thread_name: &'static str,
    pub texture_prefix: &'static str,
    pub log_tag: &'static str,
    pub spawn_error_label: &'static str,
    pub decode_error_label: &'static str,
    pub decode: F,
}

struct Entry<M> {
    state: EntryState<M>,
    bytes: usize,
}

enum EntryState<M> {
    Loading,
    Ready { texture: TextureHandle, metadata: M },
    Failed,
}

/// 解码线程回传的结果。
struct DecodeResult<M> {
    path: PathBuf,
    result: Result<DecodedTexture<M>, String>,
}

/// 泛型有界 LRU 异步纹理缓存。
pub struct AsyncTextureCache<M> {
    entries: HashMap<PathBuf, Entry<M>>,
    /// 最近使用的在队尾，头部队列最先淘汰。
    order: VecDeque<PathBuf>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    texture_prefix: &'static str,
    log_tag: &'static str,
    decode_error_label: &'static str,
    decode_tx: Option<Sender<PathBuf>>,
    result_rx: Receiver<DecodeResult<M>>,
    pending: HashSet<PathBuf>,
}

impl<M> AsyncTextureCache<M> {
    /// 创建缓存并启动后台解码线程。
    pub fn new<F>(config: TextureCacheConfig<F>, ctx: egui::Context) -> Self
    where
        F: Fn(&Path) -> Result<DecodedTexture<M>, String> + Send + 'static,
        M: Send + 'static,
    {
        let (decode_tx, job_rx) = mpsc::channel::<PathBuf>();
        let (result_tx, result_rx) = mpsc::channel::<DecodeResult<M>>();
        let decode = config.decode;
        let spawned = thread::Builder::new()
            .name(config.thread_name.to_owned())
            .spawn(move || {
                while let Ok(path) = job_rx.recv() {
                    let result = decode(&path);
                    if result_tx.send(DecodeResult { path, result }).is_err() {
                        break;
                    }
                    // 解码完成后唤醒 UI 上传纹理。
                    ctx.request_repaint();
                }
            });
        if let Err(err) = spawned {
            eprintln!("[{}] {}: {err}", config.log_tag, config.spawn_error_label);
        }
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries: config.max_entries,
            max_bytes: config.max_bytes,
            texture_prefix: config.texture_prefix,
            log_tag: config.log_tag,
            decode_error_label: config.decode_error_label,
            decode_tx: Some(decode_tx),
            result_rx,
            pending: HashSet::new(),
        }
    }

    /// 构造不挂解码线程的缓存，仅用于单元测试验证容量与淘汰行为。
    #[cfg(test)]
    pub fn without_decoder(max_entries: usize, max_bytes: usize) -> Self {
        let (_result_tx, result_rx) = mpsc::channel::<DecodeResult<M>>();
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
            texture_prefix: "",
            log_tag: "test",
            decode_error_label: "解码失败",
            decode_tx: None,
            result_rx,
            pending: HashSet::new(),
        }
    }

    /// 查询纹理；未命中时提交异步解码并返回 `Loading`。
    pub fn get(&mut self, path: &str) -> TextureState<M>
    where
        M: Clone,
    {
        if path.is_empty() {
            return TextureState::Failed;
        }
        let key = PathBuf::from(path);

        if let Some(entry) = self.entries.get(&key) {
            let state = match &entry.state {
                EntryState::Ready { texture, metadata } => TextureState::Ready {
                    texture: texture.clone(),
                    metadata: metadata.clone(),
                },
                EntryState::Loading => TextureState::Loading,
                EntryState::Failed => TextureState::Failed,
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
        TextureState::Loading
    }

    /// 排空解码结果并上传纹理；每帧在 logic 中调用。
    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.result_rx.try_recv() {
            self.pending.remove(&result.path);
            match result.result {
                Ok(decoded) => {
                    let bytes = decoded.rgba.len();
                    let image = ColorImage::from_rgba_unmultiplied(
                        [decoded.width as usize, decoded.height as usize],
                        &decoded.rgba,
                    );
                    let texture = ctx.load_texture(
                        format!("{}{}", self.texture_prefix, result.path.display()),
                        image,
                        TextureOptions::LINEAR,
                    );
                    if let Some(entry) = self.entries.get_mut(&result.path) {
                        self.bytes = self.bytes.saturating_sub(entry.bytes) + bytes;
                        entry.state = EntryState::Ready {
                            texture,
                            metadata: decoded.metadata,
                        };
                        entry.bytes = bytes;
                    } else {
                        // 解码期间条目可能已被淘汰，直接丢弃纹理。
                        drop(texture);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "[{}] {} {}: {err}",
                        self.log_tag,
                        self.decode_error_label,
                        result.path.display()
                    );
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
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(entry.bytes);
            }
            self.pending.remove(&key);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn order_len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub fn contains(&self, key: &Path) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(test)]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache_with_manual_channels<M>(
        max_entries: usize,
        max_bytes: usize,
        texture_prefix: &'static str,
    ) -> (
        AsyncTextureCache<M>,
        Receiver<PathBuf>,
        Sender<DecodeResult<M>>,
    ) {
        let (decode_tx, job_rx) = mpsc::channel::<PathBuf>();
        let (result_tx, result_rx) = mpsc::channel::<DecodeResult<M>>();
        let cache = AsyncTextureCache {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
            texture_prefix,
            log_tag: "test",
            decode_error_label: "解码失败",
            decode_tx: Some(decode_tx),
            result_rx,
            pending: HashSet::new(),
        };
        (cache, job_rx, result_tx)
    }

    fn decoded_rgba<M>(width: u32, height: u32, metadata: M) -> DecodedTexture<M> {
        DecodedTexture {
            width,
            height,
            rgba: vec![255; (width * height * 4) as usize],
            metadata,
        }
    }

    #[test]
    fn empty_path_fails_without_inserting_entry() {
        let mut cache = AsyncTextureCache::<()>::without_decoder(4, 1024);
        assert!(matches!(cache.get(""), TextureState::Failed));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.order_len(), 0);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn without_decoder_returns_loading_on_first_miss_and_failed_on_retry() {
        let mut cache = AsyncTextureCache::<()>::without_decoder(4, 1024);
        assert!(matches!(cache.get("a.webp"), TextureState::Loading));
        assert!(matches!(cache.get("a.webp"), TextureState::Failed));
    }

    #[test]
    fn poll_uploads_texture_and_preserves_metadata() {
        let ctx = egui::Context::default();
        let (mut cache, job_rx, result_tx) =
            cache_with_manual_channels::<(u32, u32)>(4, 1024, "preview:");

        assert!(matches!(cache.get("img/a.png"), TextureState::Loading));
        assert_eq!(job_rx.try_recv().unwrap(), PathBuf::from("img/a.png"));

        result_tx
            .send(DecodeResult {
                path: PathBuf::from("img/a.png"),
                result: Ok(decoded_rgba(2, 3, (1920, 1080))),
            })
            .unwrap();
        cache.poll(&ctx);

        assert_eq!(cache.bytes(), 2 * 3 * 4);
        match cache.get("img/a.png") {
            TextureState::Ready { texture, metadata } => {
                assert_eq!(texture.name(), "preview:img/a.png");
                assert_eq!(texture.resolution(), [2, 3]);
                assert_eq!(metadata, (1920, 1080));
            }
            _ => panic!("expected Ready state with preserved metadata"),
        }
    }

    #[test]
    fn byte_limit_evicts_least_recently_used_entries() {
        let ctx = egui::Context::default();
        // 2x2 RGBA = 16 bytes per texture; cap at 32 bytes (2 textures) while max_entries is generous.
        let (mut cache, _job_rx, result_tx) = cache_with_manual_channels::<()>(10, 32, "thumb:");

        for path in ["a.webp", "b.webp"] {
            assert!(matches!(cache.get(path), TextureState::Loading));
            result_tx
                .send(DecodeResult {
                    path: PathBuf::from(path),
                    result: Ok(decoded_rgba(2, 2, ())),
                })
                .unwrap();
        }
        cache.poll(&ctx);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 32);

        // Touch "a.webp" so "b.webp" becomes the least recently used entry.
        assert!(matches!(cache.get("a.webp"), TextureState::Ready { .. }));

        assert!(matches!(cache.get("c.webp"), TextureState::Loading));
        result_tx
            .send(DecodeResult {
                path: PathBuf::from("c.webp"),
                result: Ok(decoded_rgba(2, 2, ())),
            })
            .unwrap();
        cache.poll(&ctx);

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.bytes(), 32);
        assert!(cache.contains(Path::new("a.webp")));
        assert!(!cache.contains(Path::new("b.webp")));
        assert!(cache.contains(Path::new("c.webp")));
    }

    #[test]
    fn decode_error_marks_entry_failed_with_zero_bytes() {
        let ctx = egui::Context::default();
        let (mut cache, _job_rx, result_tx) = cache_with_manual_channels::<()>(4, 1024, "thumb:");

        assert!(matches!(cache.get("broken.webp"), TextureState::Loading));
        result_tx
            .send(DecodeResult {
                path: PathBuf::from("broken.webp"),
                result: Err("corrupt webp".to_owned()),
            })
            .unwrap();
        cache.poll(&ctx);

        assert_eq!(cache.bytes(), 0);
        assert!(matches!(cache.get("broken.webp"), TextureState::Failed));
    }
}
