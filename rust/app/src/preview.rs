//! 卡片的悬停预览：悬停意图状态机、图片后台解码与 LRU 纹理缓存、文本预览格式化与浮层布局。
//!
//! 设计要点：
//! - 悬停状态机（[`HoverState`]）与 egui 解耦：指针停留超过 [`HOVER_DELAY`]
//!   才展开预览，快速掠过列表时既不弹窗也不提交解码；
//! - 图片解码线程读取原图 PNG，把最长边缩到 [`PREVIEW_MAX_PX`] 以内再回传，
//!   布局尺寸由 [`panel_layout`] / [`text_panel_layout`] 等纯函数计算，便于单测；
//! - 预览纹理按 LRU 缓存（条目数/字节双上限），来回悬停同一张图不重复解码；
//! - 文本预览保留原始换行、展开制表符并施加字符/行数上限，避免超大剪贴板卡顿渲染。

use std::path::Path;
use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, Rect, TextureHandle, Vec2};
use pyclip_core::ImageStore;

use crate::texture_cache::{AsyncTextureCache, DecodedTexture, TextureCacheConfig, TextureState};

/// 指针在卡片上停留多久后展开悬停预览。
pub const HOVER_DELAY: Duration = Duration::from_millis(300);
/// 预览纹理最长边（像素）：覆盖 360 逻辑像素在 125% 缩放下的物理像素需求。
pub const PREVIEW_MAX_PX: u32 = 480;
/// 预览缓存条目数上限。
pub const MAX_ENTRIES: usize = 8;
/// 预览缓存估算字节上限（32MB）。
pub const MAX_BYTES: usize = 32 * 1024 * 1024;

/// 行内单行预览的最大字符数（与 `app::preview_text` 一致）。
pub const INLINE_PREVIEW_MAX_CHARS: usize = 240;
/// 文本悬停预览展示的字符上限，防止多 MB 剪贴板条目拖慢渲染。
pub const TEXT_PREVIEW_MAX_CHARS: usize = 1_500;
/// 文本悬停预览展示的行数上限。
pub const TEXT_PREVIEW_MAX_LINES: usize = 24;
/// 文本悬停预览中制表符展开的固定空格数。
pub const TAB_SPACES: usize = 4;

/// 放大预览展示尺寸的下限（逻辑像素，最长边）。
pub const MIN_DISPLAY_SIDE: f32 = 160.0;
/// 放大预览展示尺寸的上限（逻辑像素，最长边）。
pub const MAX_DISPLAY_SIDE: f32 = 360.0;
/// 文本/错误浮层宽度下限（逻辑像素）。
pub const TEXT_PANEL_MIN_WIDTH: f32 = 180.0;
/// 文本/错误浮层宽度上限（逻辑像素）。
pub const TEXT_PANEL_MAX_WIDTH: f32 = 388.0;
/// 文本/错误浮层高度上限（逻辑像素）。
pub const TEXT_PANEL_MAX_HEIGHT: f32 = 420.0;
/// 预览浮层内边距（逻辑像素）。
const PANEL_PADDING: f32 = 6.0;
/// 文本/错误浮层内边距（逻辑像素）。
pub const TEXT_PANEL_PADDING: f32 = 10.0;
/// 预览浮层与悬停卡片之间的间距（逻辑像素）。
const PANEL_GAP: f32 = 8.0;
/// 预览浮层距窗口边缘的最小留白（逻辑像素）。
pub const SCREEN_MARGIN: f32 = 8.0;
/// 底部说明文字所占高度（逻辑像素）。
const CAPTION_HEIGHT: f32 = 18.0;
/// 文本正文与底部说明文字之间的间距（逻辑像素）。
const CAPTION_GAP: f32 = 4.0;

/// 一帧悬停状态机的输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverOutcome {
    /// 本帧不展示预览；`wake_in` 表示需在多久后唤醒重绘以完成延迟展开
    /// （`None` 表示无需唤醒）。
    Hidden { wake_in: Option<Duration> },
    /// 本帧展示该条目的放大预览。
    Show(i64),
}

/// 卡片悬停状态机：记录开始悬停的条目与时刻，决定何时展开预览。
#[derive(Debug, Default)]
pub struct HoverState {
    /// 当前悬停的条目 id 与开始悬停时刻。
    hovered: Option<(i64, Instant)>,
    /// 已展开预览的条目 id。
    active: Option<i64>,
}

impl HoverState {
    /// 每帧调用：`hovered_entry` 为本帧指针所在的可预览条目 id。
    pub fn update(&mut self, hovered_entry: Option<i64>, now: Instant) -> HoverOutcome {
        let Some(id) = hovered_entry else {
            self.hovered = None;
            self.active = None;
            return HoverOutcome::Hidden { wake_in: None };
        };
        match self.hovered {
            Some((current, since)) if current == id => {
                if self.active == Some(id) {
                    return HoverOutcome::Show(id);
                }
                let elapsed = now.saturating_duration_since(since);
                if elapsed >= HOVER_DELAY {
                    self.active = Some(id);
                    HoverOutcome::Show(id)
                } else {
                    HoverOutcome::Hidden {
                        wake_in: Some(HOVER_DELAY - elapsed),
                    }
                }
            }
            _ => {
                self.hovered = Some((id, now));
                self.active = None;
                HoverOutcome::Hidden {
                    wake_in: Some(HOVER_DELAY),
                }
            }
        }
    }
}

/// 一次放大预览查询结果。
pub enum PreviewState {
    /// 纹理已就绪；`original_width` / `original_height` 为原图像素尺寸。
    Ready {
        texture: TextureHandle,
        original_width: u32,
        original_height: u32,
    },
    /// 正在后台解码。
    Loading,
    /// 原图缺失或解码失败。
    Failed,
}

/// 有界 LRU 放大预览缓存。
pub struct PreviewCache {
    inner: AsyncTextureCache<(u32, u32)>,
}

impl PreviewCache {
    /// 创建缓存并启动预览解码线程。
    pub fn new(store: ImageStore, ctx: egui::Context) -> Self {
        let inner = AsyncTextureCache::new(
            TextureCacheConfig {
                max_entries: MAX_ENTRIES,
                max_bytes: MAX_BYTES,
                thread_name: "pyclip-preview-decode",
                texture_prefix: "preview:",
                log_tag: "preview",
                spawn_error_label: "无法启动预览解码线程",
                decode_error_label: "解码原图失败",
                decode: move |path: &Path| {
                    store
                        .decode_preview_rgba(path, PREVIEW_MAX_PX)
                        .map(|preview| DecodedTexture {
                            width: preview.width,
                            height: preview.height,
                            rgba: preview.rgba,
                            metadata: (preview.original_width, preview.original_height),
                        })
                        .map_err(|err| err.to_string())
                },
            },
            ctx,
        );
        Self { inner }
    }

    /// 查询放大预览；未命中时提交后台解码并返回 `Loading`。
    pub fn get(&mut self, path: &str) -> PreviewState {
        match self.inner.get(path) {
            TextureState::Ready {
                texture,
                metadata: (original_width, original_height),
            } => PreviewState::Ready {
                texture,
                original_width,
                original_height,
            },
            TextureState::Loading => PreviewState::Loading,
            TextureState::Failed => PreviewState::Failed,
        }
    }

    /// 排空解码结果并上传纹理；每帧在 logic 中调用。
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.inner.poll(ctx);
    }
}

/// 放大预览的展示尺寸（逻辑像素）：按原图的逻辑尺寸展示，
/// 小图放大到最长边至少 [`MIN_DISPLAY_SIDE`]，大图缩小到最长边不超过
/// [`MAX_DISPLAY_SIDE`]，宽高比保持不变。
pub fn display_size(native: Vec2) -> Vec2 {
    let longest = native.x.max(native.y);
    if longest <= 0.0 || !longest.is_finite() {
        return native;
    }
    let scale = if longest > MAX_DISPLAY_SIDE {
        MAX_DISPLAY_SIDE / longest
    } else if longest < MIN_DISPLAY_SIDE {
        MIN_DISPLAY_SIDE / longest
    } else {
        1.0
    };
    native * scale
}

/// 放大预览浮层的几何布局（逻辑像素、屏幕坐标）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelLayout {
    /// 整个浮层面板矩形。
    pub panel: Rect,
    /// 图片绘制矩形。
    pub image: Rect,
    /// 原图尺寸说明文字的绘制中心点；不显示说明文字时为 `None`。
    pub caption_pos: Option<Pos2>,
}

/// 计算放大预览浮层的布局。
///
/// `texture_px` 为纹理的物理像素尺寸；`pixels_per_point` 为当前 DPI 缩放。
/// 浮层优先放在悬停卡片正下方，下方放不下时放到正上方，最后夹紧在
/// `screen` 范围内，水平方向以卡片中心对齐。
pub fn panel_layout(
    card: Rect,
    texture_px: [u32; 2],
    pixels_per_point: f32,
    screen: Rect,
    with_caption: bool,
) -> PanelLayout {
    let dpi = if pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let native = Vec2::new(texture_px[0] as f32 / dpi, texture_px[1] as f32 / dpi);
    let size = display_size(native);
    let caption_height = if with_caption { CAPTION_HEIGHT } else { 0.0 };
    let panel_size = Vec2::new(
        size.x + 2.0 * PANEL_PADDING,
        size.y + 2.0 * PANEL_PADDING + caption_height,
    );
    let pos = place_panel(card, panel_size, screen, PANEL_GAP, SCREEN_MARGIN);
    let panel = Rect::from_min_size(pos, panel_size);
    let image = Rect::from_min_size(pos + Vec2::splat(PANEL_PADDING), size);
    let caption_pos = with_caption.then(|| {
        Pos2::new(
            panel.center().x,
            panel.bottom() - PANEL_PADDING - caption_height / 2.0,
        )
    });
    PanelLayout {
        panel,
        image,
        caption_pos,
    }
}

/// 文本/文件悬停预览的格式化结果与统计信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPreviewContent {
    /// 保留 `\n`、制表符展开为空格、并受字符与行数上限约束的正文。
    pub body: String,
    /// 原始文本的总行数（文件条目为路径总数）。
    pub total_lines: usize,
    /// 原始文本的总字符数（Unicode 标量值个数）。
    pub total_chars: usize,
    /// 是否因超出字符或行数上限而被截断。
    pub truncated: bool,
    /// 可选自定义底部说明文字（例如 `FILES` 条目显示 `"共 3 项"`）。
    pub caption_override: Option<String>,
}

impl TextPreviewContent {
    /// 生成浮层底部说明文字（总行数、字符数与截断提示，或文件项数说明）。
    pub fn caption(&self) -> String {
        if let Some(custom) = &self.caption_override {
            return custom.clone();
        }
        if self.truncated {
            format!(
                "{} 行 · {} 字符 · 预览已截断",
                self.total_lines, self.total_chars
            )
        } else {
            format!("{} 行 · {} 字符", self.total_lines, self.total_chars)
        }
    }
}

pub use pyclip_core::count_lines;

/// 判断轻量摘要卡片在悬停时是否需要展开文本预览浮层（无需读取完整 `content`）。
pub fn should_show_text_preview_for_summary(
    preview: &str,
    line_count: Option<usize>,
    char_count: Option<usize>,
    single_line_width: f32,
    available_width: f32,
) -> bool {
    if preview.is_empty() && char_count.unwrap_or(0) == 0 {
        return false;
    }
    if line_count.is_some_and(|n| n > 1) {
        return true;
    }
    if char_count.is_some_and(|n| n > INLINE_PREVIEW_MAX_CHARS) {
        return true;
    }
    for (idx, ch) in preview.chars().enumerate() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            return true;
        }
        if idx >= INLINE_PREVIEW_MAX_CHARS {
            return true;
        }
    }
    single_line_width > available_width
}

/// 格式化文本悬停预览内容：统一换行符为 `\n`，将 `\t` 展开为 [`TAB_SPACES`] 个空格，
/// 并在达到 `max_chars` 或 `max_lines` 时截断。
pub fn format_text_preview(raw: &str, max_chars: usize, max_lines: usize) -> TextPreviewContent {
    let total_lines = count_lines(raw);
    let total_chars = raw.chars().count();
    let max_lines = max_lines.max(1);

    let mut body = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    let mut chars_emitted = 0usize;
    let mut lines_emitted = if raw.is_empty() { 0 } else { 1 };
    let mut truncated = false;

    let mut iter = raw.chars().peekable();
    while let Some(ch) = iter.next() {
        if ch == '\r' || ch == '\n' {
            if ch == '\r' && iter.peek() == Some(&'\n') {
                iter.next();
            }
            // 末尾换行直接结束，不追加多余空行也不标记截断。
            if iter.peek().is_none() {
                break;
            }
            if lines_emitted >= max_lines || chars_emitted + 1 > max_chars {
                truncated = true;
                break;
            }
            body.push('\n');
            lines_emitted += 1;
            chars_emitted += 1;
        } else if ch == '\t' {
            if chars_emitted + TAB_SPACES > max_chars {
                truncated = true;
                break;
            }
            for _ in 0..TAB_SPACES {
                body.push(' ');
            }
            chars_emitted += TAB_SPACES;
        } else {
            if chars_emitted >= max_chars {
                truncated = true;
                break;
            }
            body.push(ch);
            chars_emitted += 1;
        }
    }

    if truncated {
        body.push('…');
    }

    TextPreviewContent {
        body,
        total_lines,
        total_chars,
        truncated,
        caption_override: None,
    }
}

/// 格式化 `FILES` 条目的悬停预览：逐行展示完整路径列表，底部标注总项数与截断状态。
pub fn format_files_preview(raw: &str, max_chars: usize, max_lines: usize) -> TextPreviewContent {
    let mut formatted = format_text_preview(raw, max_chars, max_lines);
    let count = formatted.total_lines;
    formatted.caption_override = Some(if formatted.truncated {
        format!("共 {count} 项 · 预览已截断")
    } else {
        format!("共 {count} 项")
    });
    formatted
}

/// 文本/错误提示浮层的几何布局（逻辑像素、屏幕坐标）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextPanelLayout {
    /// 整个浮层面板矩形（夹紧在 `screen` 内）。
    pub panel: Rect,
    /// 正文绘制与裁剪矩形（位于内边距之内、说明文字之上）。
    pub content: Rect,
    /// 底部说明文字的绘制中心点；不显示说明文字时为 `None`。
    pub caption_pos: Option<Pos2>,
}

/// 计算文本或错误提示浮层的最大可用正文宽度（逻辑像素）。
pub fn text_panel_max_content_width(screen: Rect) -> f32 {
    let max_panel_width = (screen.width() - 2.0 * SCREEN_MARGIN).clamp(0.0, TEXT_PANEL_MAX_WIDTH);
    (max_panel_width - 2.0 * TEXT_PANEL_PADDING).max(40.0)
}

/// 计算文本或错误提示浮层的布局：优先放在卡片正下方，放不下时翻到正上方，
/// 最终尺寸与位置均夹紧在 `screen` 范围内（四周留 [`SCREEN_MARGIN`]）。
pub fn text_panel_layout(
    card: Rect,
    content_size: Vec2,
    screen: Rect,
    with_caption: bool,
) -> TextPanelLayout {
    let max_panel_width = (screen.width() - 2.0 * SCREEN_MARGIN).clamp(0.0, TEXT_PANEL_MAX_WIDTH);
    let max_panel_height =
        (screen.height() - 2.0 * SCREEN_MARGIN).clamp(0.0, TEXT_PANEL_MAX_HEIGHT);
    let caption_block = if with_caption {
        CAPTION_HEIGHT + CAPTION_GAP
    } else {
        0.0
    };
    let min_width = TEXT_PANEL_MIN_WIDTH.min(max_panel_width);
    let panel_width = (content_size.x + 2.0 * TEXT_PANEL_PADDING).clamp(min_width, max_panel_width);
    let panel_height =
        (content_size.y + 2.0 * TEXT_PANEL_PADDING + caption_block).min(max_panel_height);
    let panel_size = Vec2::new(panel_width, panel_height);

    let pos = place_panel(card, panel_size, screen, PANEL_GAP, SCREEN_MARGIN);
    let panel = Rect::from_min_size(pos, panel_size);
    let content_min = pos + Vec2::splat(TEXT_PANEL_PADDING);
    let content_max = Pos2::new(
        (panel.right() - TEXT_PANEL_PADDING).max(content_min.x),
        (panel.bottom() - TEXT_PANEL_PADDING - caption_block).max(content_min.y),
    );
    let content = Rect::from_min_max(content_min, content_max);
    let caption_pos = with_caption.then(|| {
        Pos2::new(
            panel.center().x,
            panel.bottom() - TEXT_PANEL_PADDING - CAPTION_HEIGHT / 2.0,
        )
    });
    TextPanelLayout {
        panel,
        content,
        caption_pos,
    }
}

/// 把宽 `panel_size` 的预览面板放到悬停卡片的正下方；下方放不下时放到正上方，
/// 最后夹紧在 `screen` 范围内（四周留 `margin`）。
fn place_panel(card: Rect, panel_size: Vec2, screen: Rect, gap: f32, margin: f32) -> Pos2 {
    let min_x = screen.left() + margin;
    let max_x = (screen.right() - margin - panel_size.x).max(min_x);
    let x = (card.center().x - panel_size.x / 2.0).clamp(min_x, max_x);

    let min_y = screen.top() + margin;
    let max_y = (screen.bottom() - margin - panel_size.y).max(min_y);
    let below = card.bottom() + gap;
    let above = card.top() - gap - panel_size.y;
    let y = if below <= max_y {
        below
    } else if above >= min_y {
        above
    } else {
        below
    };
    Pos2::new(x, y.clamp(min_y, max_y))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn key(index: usize) -> PathBuf {
        PathBuf::from(format!("C:/images/img_{index:03}.png"))
    }

    #[test]
    fn hover_shows_only_after_delay_and_resets_when_moving_to_another_card() {
        let start = Instant::now() + Duration::from_secs(10);
        let mut hover = HoverState::default();

        // 无悬停：无预览，也不需要唤醒。
        assert_eq!(
            hover.update(None, start),
            HoverOutcome::Hidden { wake_in: None }
        );

        // 刚开始悬停：等待 HOVER_DELAY 后唤醒。
        assert_eq!(
            hover.update(Some(1), start),
            HoverOutcome::Hidden {
                wake_in: Some(HOVER_DELAY)
            }
        );
        // 未到时限：返回剩余等待时间，保持隐藏。
        let at_200ms = start + Duration::from_millis(200);
        assert_eq!(
            hover.update(Some(1), at_200ms),
            HoverOutcome::Hidden {
                wake_in: Some(Duration::from_millis(100))
            }
        );
        // 到时限：展开。
        let at_300ms = start + HOVER_DELAY;
        assert_eq!(hover.update(Some(1), at_300ms), HoverOutcome::Show(1));
        // 已展开后继续保持。
        assert_eq!(
            hover.update(Some(1), at_300ms + Duration::from_secs(5)),
            HoverOutcome::Show(1)
        );

        // 移到另一张图片卡片：重新计时，不沿用上一张的展开状态。
        assert_eq!(
            hover.update(Some(2), at_300ms + Duration::from_millis(500)),
            HoverOutcome::Hidden {
                wake_in: Some(HOVER_DELAY)
            }
        );
        // 移出图片卡片：立即收起。
        assert_eq!(
            hover.update(None, at_300ms + Duration::from_secs(1)),
            HoverOutcome::Hidden { wake_in: None }
        );
    }

    #[test]
    fn hover_does_not_show_early_when_clock_goes_backwards() {
        let start = Instant::now();
        let mut hover = HoverState::default();
        hook_hover(&mut hover, 9, start);
        // 时钟异常（早于开始时刻）时按 0 经过处理，剩余时间不超过 HOVER_DELAY。
        let outcome = hover.update(Some(9), start - Duration::from_millis(50));
        assert_eq!(
            outcome,
            HoverOutcome::Hidden {
                wake_in: Some(HOVER_DELAY)
            }
        );
    }

    fn hook_hover(hover: &mut HoverState, id: i64, now: Instant) {
        let _ = hover.update(Some(id), now);
    }

    #[test]
    fn hover_click_away_and_come_back_restarts_delay() {
        let start = Instant::now();
        let mut hover = HoverState::default();
        let _ = hover.update(Some(4), start);
        assert_eq!(
            hover.update(Some(4), start + HOVER_DELAY),
            HoverOutcome::Show(4)
        );
        let _ = hover.update(None, start + HOVER_DELAY);
        assert_eq!(
            hover.update(Some(4), start + HOVER_DELAY + Duration::from_millis(10)),
            HoverOutcome::Hidden {
                wake_in: Some(HOVER_DELAY)
            }
        );
    }

    #[test]
    fn cache_capacity_holds_a_full_hover_window_and_evicts_lru() {
        let mut cache = PreviewCache {
            inner: AsyncTextureCache::without_decoder(MAX_ENTRIES, MAX_BYTES),
        };
        for index in 0..MAX_ENTRIES {
            assert!(matches!(
                cache.get(&key(index).to_string_lossy()),
                PreviewState::Loading
            ));
        }
        assert_eq!(cache.inner.len(), MAX_ENTRIES);

        // 重新访问最早的一条：它应被移到 MRU 端，不再最先淘汰。
        cache.get(&key(0).to_string_lossy());
        cache.get("C:/images/img_over.png");
        assert_eq!(cache.inner.len(), MAX_ENTRIES);
        assert!(cache.inner.contains(&key(0)));
        assert!(!cache.inner.contains(&key(1)));
        assert!(
            cache
                .inner
                .contains(&PathBuf::from("C:/images/img_over.png"))
        );

        // 已命中缓存的失败条目不会再次提交解码（保持 Failed）。
        assert!(matches!(
            cache.get(&key(0).to_string_lossy()),
            PreviewState::Failed
        ));
    }

    #[test]
    fn display_size_clamps_small_and_large_images_but_keeps_aspect_ratio() {
        // 大图：最长边缩到 MAX_DISPLAY_SIDE，宽高比不变。
        let big = display_size(Vec2::new(1920.0, 1080.0));
        assert!((big.x - MAX_DISPLAY_SIDE).abs() < 0.01);
        assert!((big.y - MAX_DISPLAY_SIDE * 1080.0 / 1920.0).abs() < 0.01);

        // 中等尺寸：按原尺寸展示。
        assert_eq!(
            display_size(Vec2::new(300.0, 200.0)),
            Vec2::new(300.0, 200.0)
        );

        // 小图：最长边放大到 MIN_DISPLAY_SIDE，宽高比不变。
        let small = display_size(Vec2::new(80.0, 40.0));
        assert!((small.x - MIN_DISPLAY_SIDE).abs() < 0.01);
        assert!((small.y - MIN_DISPLAY_SIDE / 2.0).abs() < 0.01);

        // 退化输入不 panic。
        assert_eq!(display_size(Vec2::ZERO), Vec2::ZERO);
    }

    #[test]
    fn panel_goes_below_card_and_flips_above_when_no_room() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let panel_size = Vec2::new(372.0, 240.0);

        // 卡片在列表中部：面板出现在卡片正下方，水平居中。
        let card = Rect::from_min_size(Pos2::new(16.0, 200.0), Vec2::new(388.0, 68.0));
        let pos = place_panel(card, panel_size, screen, PANEL_GAP, SCREEN_MARGIN);
        assert!((pos.y - (card.bottom() + PANEL_GAP)).abs() < 0.01);
        assert!((pos.x - (card.center().x - panel_size.x / 2.0)).abs() < 0.01);
        assert!(pos.x >= SCREEN_MARGIN && pos.x + panel_size.x <= screen.right() - SCREEN_MARGIN);

        // 卡片靠近底部：下方放不下，翻到卡片正上方。
        let card = Rect::from_min_size(Pos2::new(16.0, 700.0), Vec2::new(388.0, 68.0));
        let pos = place_panel(card, panel_size, screen, PANEL_GAP, SCREEN_MARGIN);
        assert!((pos.y - (card.top() - PANEL_GAP - panel_size.y)).abs() < 0.01);

        // 上下都放不下（卡片在窗口正中且面板很高）：夹紧在窗口内。
        let tall = Vec2::new(372.0, 700.0);
        let card = Rect::from_min_size(Pos2::new(16.0, 380.0), Vec2::new(388.0, 68.0));
        let pos = place_panel(card, tall, screen, PANEL_GAP, SCREEN_MARGIN);
        assert!(pos.y >= SCREEN_MARGIN);
        assert!(pos.y + tall.y <= screen.bottom() - SCREEN_MARGIN + 0.01);
    }

    #[test]
    fn panel_layout_reserves_caption_height_and_scales_by_dpi() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let card = Rect::from_min_size(Pos2::new(16.0, 100.0), Vec2::new(388.0, 68.0));

        // 480x270 的预览纹理在 125% DPI 下原生逻辑尺寸为 384x216，经上限夹紧后为 360x202.5。
        let layout = panel_layout(card, [480, 270], 1.25, screen, true);
        let image = layout.image.size();
        assert!((image.x - MAX_DISPLAY_SIDE).abs() < 0.01);
        assert!((image.y - MAX_DISPLAY_SIDE * 270.0 / 480.0).abs() < 0.01);
        assert_eq!(
            layout.panel.size(),
            Vec2::new(
                image.x + 2.0 * PANEL_PADDING,
                image.y + 2.0 * PANEL_PADDING + CAPTION_HEIGHT
            )
        );
        assert!(layout.panel.contains_rect(layout.image));
        let caption = layout.caption_pos.expect("带说明文字时应有绘制位置");
        assert!(caption.y > layout.image.bottom() && caption.y < layout.panel.bottom());
        assert!((caption.x - layout.panel.center().x).abs() < 0.01);

        // 不带说明文字时不预留文字高度。
        let plain = panel_layout(card, [480, 270], 1.25, screen, false);
        assert!(plain.caption_pos.is_none());
        assert!((layout.panel.height() - plain.panel.height() - CAPTION_HEIGHT).abs() < 0.01);
        assert!(plain.panel.contains_rect(plain.image));
    }

    #[test]
    fn count_lines_handles_lf_crlf_cr_and_trailing_newlines() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("single line"), 1);
        assert_eq!(count_lines("single line\n"), 1);
        assert_eq!(count_lines("single line\r\n"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\nb\n"), 2);
        assert_eq!(count_lines("a\n\nb"), 3);
        assert_eq!(count_lines("a\r\nb\r\nc"), 3);
        assert_eq!(count_lines("a\rb\rc"), 3);
        assert_eq!(count_lines("\n"), 1);
    }

    #[test]
    fn format_text_preview_preserves_newlines_expands_tabs_and_caps_output() {
        let sample = "fn main() {\r\n\tprintln!(\"hi\");\n}\n";
        let formatted = format_text_preview(sample, TEXT_PREVIEW_MAX_CHARS, TEXT_PREVIEW_MAX_LINES);
        assert_eq!(formatted.body, "fn main() {\n    println!(\"hi\");\n}");
        assert_eq!(formatted.total_lines, 3);
        assert_eq!(formatted.total_chars, sample.chars().count());
        assert!(!formatted.truncated);
        assert_eq!(
            formatted.caption(),
            format!("3 行 · {} 字符", sample.chars().count())
        );

        // 超出行数上限时截断并标注。
        let many_lines = (1..=30)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped_lines = format_text_preview(&many_lines, TEXT_PREVIEW_MAX_CHARS, 5);
        assert!(capped_lines.truncated);
        assert_eq!(capped_lines.total_lines, 30);
        assert_eq!(capped_lines.body.lines().count(), 5);
        assert!(capped_lines.body.ends_with('…'));
        assert!(capped_lines.caption().contains("30 行"));
        assert!(capped_lines.caption().contains("预览已截断"));

        // 超出字符上限时截断并标注。
        let long_text = "x".repeat(2_000);
        let capped_chars = format_text_preview(&long_text, 100, TEXT_PREVIEW_MAX_LINES);
        assert!(capped_chars.truncated);
        assert_eq!(capped_chars.total_lines, 1);
        assert_eq!(capped_chars.total_chars, 2_000);
        assert_eq!(capped_chars.body.chars().count(), 101);
        assert!(capped_chars.body.ends_with('…'));
        assert!(capped_chars.caption().contains("2000 字符"));
        assert!(capped_chars.caption().contains("预览已截断"));
    }

    #[test]
    fn should_show_text_preview_suppresses_short_fitting_single_line() {
        // 空文本不展示。
        assert!(!should_show_text_preview_for_summary(
            "",
            Some(0),
            Some(0),
            0.0,
            360.0
        ));
        assert!(!should_show_text_preview_for_summary(
            "", None, None, 0.0, 360.0
        ));
        // 短单行且完整显示在卡片内：不展示冗余浮层。
        assert!(!should_show_text_preview_for_summary(
            "hello world",
            Some(1),
            Some(11),
            72.0,
            360.0
        ));
        assert!(!should_show_text_preview_for_summary(
            "exact fit",
            Some(1),
            Some(9),
            360.0,
            360.0
        ));

        // 单行超宽被截断：展示。
        assert!(should_show_text_preview_for_summary(
            "a long url or command",
            Some(1),
            Some(21),
            420.0,
            360.0
        ));
        // 含换行符或持久化行数 > 1：即使很短也展示。
        assert!(should_show_text_preview_for_summary(
            "a\nb", None, None, 20.0, 360.0
        ));
        assert!(should_show_text_preview_for_summary(
            "a\rb", None, None, 20.0, 360.0
        ));
        assert!(should_show_text_preview_for_summary(
            "short preview",
            Some(2),
            Some(20),
            20.0,
            360.0
        ));
        // 含制表符：展示（恢复缩进）。
        assert!(should_show_text_preview_for_summary(
            "a\tb",
            Some(1),
            Some(3),
            20.0,
            360.0
        ));
        // 超过行内 240 字符上限（通过 char_count 或 preview 本身）：展示。
        assert!(should_show_text_preview_for_summary(
            "short preview",
            Some(1),
            Some(INLINE_PREVIEW_MAX_CHARS + 1),
            100.0,
            360.0
        ));
        let over_inline = "a".repeat(INLINE_PREVIEW_MAX_CHARS + 1);
        assert!(should_show_text_preview_for_summary(
            &over_inline,
            None,
            None,
            100.0,
            360.0
        ));
    }

    #[test]
    fn text_panel_layout_clamps_inside_viewport_and_flips_near_bottom() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));

        // 卡片靠上：浮层出现在卡片下方且包含正文与说明文字。
        let top_card = Rect::from_min_size(Pos2::new(16.0, 140.0), Vec2::new(388.0, 68.0));
        let layout = text_panel_layout(top_card, Vec2::new(320.0, 120.0), screen, true);
        assert!((layout.panel.top() - (top_card.bottom() + PANEL_GAP)).abs() < 0.01);
        assert!(layout.panel.left() >= SCREEN_MARGIN);
        assert!(layout.panel.right() <= screen.right() - SCREEN_MARGIN + 0.01);
        assert!(layout.panel.contains_rect(layout.content));
        let caption = layout.caption_pos.expect("应包含底部说明位置");
        assert!(caption.y > layout.content.bottom() && caption.y < layout.panel.bottom());

        // 卡片靠近底部：浮层翻转到卡片上方，不超出 420x800 视口。
        let bottom_card = Rect::from_min_size(Pos2::new(16.0, 710.0), Vec2::new(388.0, 68.0));
        let flipped = text_panel_layout(bottom_card, Vec2::new(360.0, 200.0), screen, true);
        assert!(flipped.panel.bottom() <= bottom_card.top() - PANEL_GAP + 0.01);
        assert!(flipped.panel.top() >= SCREEN_MARGIN);
        assert!(flipped.panel.right() <= screen.right() - SCREEN_MARGIN + 0.01);

        // 超大内容：面板尺寸被夹紧在上限与视口范围内。
        let oversized = text_panel_layout(top_card, Vec2::new(900.0, 1200.0), screen, true);
        assert!(oversized.panel.width() <= TEXT_PANEL_MAX_WIDTH + 0.01);
        assert!(oversized.panel.height() <= TEXT_PANEL_MAX_HEIGHT + 0.01);
        assert!(oversized.panel.left() >= SCREEN_MARGIN);
        assert!(oversized.panel.right() <= screen.right() - SCREEN_MARGIN + 0.01);
        assert!(oversized.panel.top() >= SCREEN_MARGIN);
        assert!(oversized.panel.bottom() <= screen.bottom() - SCREEN_MARGIN + 0.01);
    }

    #[test]
    fn format_files_preview_shows_item_count_caption_and_truncation() {
        let raw = "C:\\Users\\Alice\\a.txt\nC:\\Users\\Alice\\b.txt\nC:\\Users\\Alice\\c.txt";
        let full = format_files_preview(raw, TEXT_PREVIEW_MAX_CHARS, TEXT_PREVIEW_MAX_LINES);
        assert_eq!(full.body, raw);
        assert!(!full.truncated);
        assert_eq!(full.caption(), "共 3 项");

        let capped = format_files_preview(raw, TEXT_PREVIEW_MAX_CHARS, 2);
        assert!(capped.truncated);
        assert_eq!(capped.caption(), "共 3 项 · 预览已截断");
    }
}
