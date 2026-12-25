//! 历史列表的纯状态机：分页、筛选、增量插入与本地变更。
//!
//! 不依赖 egui 与真实数据库，便于单测覆盖分页边界、捕获匹配与收藏/删除语义。

use std::collections::HashSet;

use pyclip_core::{CaptureEvent, HistoryEntry, HistoryFilter, MIN_FUZZY_QUERY_CHARS};

/// 每页条数（与 Electron 版一致）。
pub const PAGE_SIZE: i64 = 50;
/// 单次会话最多保留的条目数（与 Electron 版一致，避免无限增长）。
pub const MAX_ITEMS: usize = 500;
/// SQL 子串结果少于此值时才启用模糊兜底（对齐 Electron 的 `< 5`）。
pub const FUZZY_TRIGGER_MAX_RESULTS: usize = 5;

/// UI 筛选胶囊。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Text,
    Image,
    Favorites,
}

impl Filter {
    /// 按界面顺序排列的全部筛选。
    pub const ALL: [Filter; 4] = [Filter::All, Filter::Text, Filter::Image, Filter::Favorites];

    /// 中文界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "全部",
            Filter::Text => "文本",
            Filter::Image => "图片",
            Filter::Favorites => "收藏",
        }
    }

    /// 映射到 core 的查询筛选。
    pub fn history_filter(self) -> HistoryFilter {
        match self {
            Filter::All => HistoryFilter::All,
            Filter::Text => HistoryFilter::Text,
            Filter::Image => HistoryFilter::Image,
            Filter::Favorites => HistoryFilter::Favorites,
        }
    }
}

/// 行内操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// 点击整行：写回剪贴板并隐藏窗口。
    Paste(i64),
    /// 切换收藏。
    ToggleFavorite(i64),
    /// 删除记录。
    Delete(i64),
}

/// 列表分页与查询状态。
#[derive(Debug, Default)]
pub struct ListState {
    /// 查询代次；每次重置自增，用于丢弃过期响应。
    pub generation: u64,
    pub filter: Filter,
    /// 已生效（防抖后）的搜索词，空串表示普通列表。
    pub query: String,
    pub entries: Vec<HistoryEntry>,
    /// 当前键盘选中的行下标；列表为空时为 `None`。
    pub selected_index: Option<usize>,
    pub has_more: bool,
    pub loading_first: bool,
    pub loading_more: bool,
    /// 首屏查询错误（列表为空时展示错误页，非空时展示横幅）。
    pub error: Option<String>,
    /// 加载更多错误；存在时暂停自动加载，等待用户重试。
    pub more_error: Option<String>,
}

impl ListState {
    /// 新建空状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回当前键盘选中的条目。
    pub fn selected_entry(&self) -> Option<&HistoryEntry> {
        self.selected_index.and_then(|idx| self.entries.get(idx))
    }

    /// 向下移动选中项（到达末尾时钳制在最后一行）。
    pub fn select_next(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected_index = None;
            return None;
        }
        let last = self.entries.len() - 1;
        let next = self
            .selected_index
            .map_or(0, |idx| idx.saturating_add(1).min(last));
        self.selected_index = Some(next);
        Some(next)
    }

    /// 向上移动选中项（到达顶部时钳制在第 0 行）。
    pub fn select_prev(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected_index = None;
            return None;
        }
        let prev = self.selected_index.map_or(0, |idx| idx.saturating_sub(1));
        self.selected_index = Some(prev);
        Some(prev)
    }

    /// 跳转到第一行。
    pub fn select_first(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected_index = None;
            return None;
        }
        self.selected_index = Some(0);
        Some(0)
    }

    /// 跳转到最后一行。
    pub fn select_last(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected_index = None;
            return None;
        }
        let last = self.entries.len() - 1;
        self.selected_index = Some(last);
        Some(last)
    }

    /// 将 `selected_index` 钳制在合法范围内；列表为空时置为 `None`。
    fn clamp_selection(&mut self) {
        if self.entries.is_empty() {
            self.selected_index = None;
        } else {
            let last = self.entries.len() - 1;
            self.selected_index = Some(self.selected_index.map_or(0, |idx| idx.min(last)));
        }
    }

    /// 开始一次首屏查询：generation 自增并重置分页状态。
    pub fn begin_first(&mut self) -> (u64, HistoryFilter, Option<String>) {
        self.generation = self.generation.wrapping_add(1);
        self.loading_first = true;
        self.loading_more = false;
        self.has_more = false;
        self.error = None;
        self.more_error = None;
        self.clamp_selection();
        let query = non_empty(&self.query);
        (self.generation, self.filter.history_filter(), query)
    }

    /// 开始加载下一页；不满足条件时返回 `None`。
    pub fn begin_more(&mut self) -> Option<(u64, HistoryFilter, Option<String>, usize)> {
        if !self.has_more
            || self.loading_first
            || self.loading_more
            || self.more_error.is_some()
            || self.entries.len() >= MAX_ITEMS
        {
            return None;
        }
        self.loading_more = true;
        Some((
            self.generation,
            self.filter.history_filter(),
            non_empty(&self.query),
            self.entries.len(),
        ))
    }

    /// 应用首屏响应；generation 不匹配时忽略。
    pub fn apply_first(&mut self, generation: u64, entries: Vec<HistoryEntry>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.has_more = reached_page_limit(entries.len());
        self.entries = entries;
        self.selected_index = (!self.entries.is_empty()).then_some(0);
        self.loading_first = false;
        self.loading_more = false;
        self.error = None;
        true
    }

    /// 应用下一页响应（按 id 去重）；generation 不匹配时忽略。
    pub fn apply_more(&mut self, generation: u64, _offset: usize, page: Vec<HistoryEntry>) -> bool {
        if generation != self.generation {
            return false;
        }
        let page_len = page.len();
        let mut seen: HashSet<i64> = self.entries.iter().map(|entry| entry.id).collect();
        for entry in page {
            if seen.insert(entry.id) {
                self.entries.push(entry);
            }
        }
        self.entries.truncate(MAX_ITEMS);
        self.has_more = reached_page_limit(page_len) && self.entries.len() < MAX_ITEMS;
        self.loading_more = false;
        self.clamp_selection();
        true
    }

    /// 首屏查询失败。
    pub fn fail_first(&mut self, generation: u64, message: String) {
        if generation != self.generation {
            return;
        }
        self.loading_first = false;
        self.error = Some(message);
    }

    /// 合并模糊兜底结果：按 id 去重追加，并重算 `has_more`。
    ///
    /// generation 不匹配（过期响应）或没有新条目时返回 `false`。
    pub fn merge_fuzzy(&mut self, generation: u64, fuzzy: Vec<HistoryEntry>) -> bool {
        if generation != self.generation {
            return false;
        }
        let mut seen: HashSet<i64> = self.entries.iter().map(|entry| entry.id).collect();
        let mut added = 0;
        for entry in fuzzy {
            if seen.insert(entry.id) {
                self.entries.push(entry);
                added += 1;
            }
        }
        if added == 0 {
            return false;
        }
        self.entries.truncate(MAX_ITEMS);
        // 与 Electron 一致：合并后达到一页才允许继续加载更多。
        self.has_more = self.entries.len() >= PAGE_SIZE as usize;
        self.clamp_selection();
        true
    }

    /// 加载更多失败：标记错误并暂停自动加载，等待用户重试。
    pub fn fail_more(&mut self, generation: u64, message: String) {
        if generation != self.generation {
            return;
        }
        self.loading_more = false;
        self.more_error = Some(message);
    }

    /// 清除“加载更多”错误，允许重试。
    pub fn retry_more(&mut self) {
        self.more_error = None;
    }

    /// 本地更新收藏状态；收藏筛选下取消收藏会立即移出列表。
    pub fn set_favorite(&mut self, id: i64, value: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.is_favorite = value;
        }
        if !value && self.filter == Filter::Favorites {
            self.entries.retain(|entry| entry.id != id);
        }
        self.clamp_selection();
    }

    /// 本地移除一条记录。
    pub fn remove_entry(&mut self, id: i64) {
        self.entries.retain(|entry| entry.id != id);
        self.clamp_selection();
    }

    /// 把条目移到顶部（同 id 先移除），并截断到上限。
    pub fn upsert_entry(&mut self, entry: HistoryEntry) {
        let id = entry.id;
        self.entries.retain(|existing| existing.id != id);
        self.entries.insert(0, entry);
        self.entries.truncate(MAX_ITEMS);
        self.clamp_selection();
    }

    /// 处理一次捕获（文本或图片）；匹配当前筛选/搜索时增量插到顶部并返回 `true`。
    pub fn on_capture(&mut self, event: &CaptureEvent) -> bool {
        let (data_type, content, preview, thumbnail, is_favorite) = match event {
            CaptureEvent::Text(capture) => (
                "TEXT",
                capture.content.as_str(),
                capture.preview.as_str(),
                None,
                capture.is_favorite,
            ),
            CaptureEvent::Image(capture) => (
                "IMAGE",
                capture.content.as_str(),
                capture.preview.as_str(),
                capture.thumbnail_path.clone(),
                capture.is_favorite,
            ),
        };
        if !capture_matches(
            self.filter,
            &self.query,
            data_type,
            content,
            preview,
            is_favorite,
        ) {
            return false;
        }
        let (id, timestamp) = match event {
            CaptureEvent::Text(capture) => (capture.id, capture.timestamp.as_str()),
            CaptureEvent::Image(capture) => (capture.id, capture.timestamp.as_str()),
        };
        self.upsert_entry(HistoryEntry {
            id,
            timestamp: timestamp.to_owned(),
            data_type: data_type.to_owned(),
            content: content.to_owned(),
            preview: Some(preview.to_owned()),
            thumbnail_path: thumbnail,
            is_favorite,
        });
        true
    }
}

/// 当前筛选/搜索是否接受这条新捕获。
///
/// 增量插入不参与模糊兜底；SQL 搜索覆盖 content/preview/pinyin 四列，新捕获
/// 条目虽已带拼音列，但这里只做 content/preview 的大小写不敏感子串判断，
/// 与主查询在常见输入下保持一致。
pub fn capture_matches(
    filter: Filter,
    committed_query: &str,
    data_type: &str,
    content: &str,
    preview: &str,
    is_favorite: bool,
) -> bool {
    let type_matches = match filter {
        Filter::All => true,
        Filter::Text => data_type == "TEXT",
        Filter::Image => data_type == "IMAGE",
        Filter::Favorites => is_favorite,
    };
    if !type_matches {
        return false;
    }

    let needle = committed_query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    content.to_lowercase().contains(&needle) || preview.to_lowercase().contains(&needle)
}

fn non_empty(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn reached_page_limit(page_len: usize) -> bool {
    page_len as i64 == PAGE_SIZE
}

/// 是否应在首屏结果之后触发模糊兜底（纯函数，便于单测）。
///
/// 条件对齐 Electron：仅第一页、查询 trim 后长度 ≥ 4、SQL 结果 < 5。
/// 另外尊重当前筛选：IMAGE 永不触发（Rust 版有意修正 Electron 混入文本的怪癖）。
pub fn should_trigger_fuzzy(filter: Filter, query: &str, sql_len: usize) -> bool {
    if filter == Filter::Image {
        return false;
    }
    if query.trim().chars().count() < MIN_FUZZY_QUERY_CHARS {
        return false;
    }
    sql_len < FUZZY_TRIGGER_MAX_RESULTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyclip_core::{ImageCapture, TextCapture};

    fn entry(id: i64) -> HistoryEntry {
        HistoryEntry {
            id,
            timestamp: format!("2026-12-07 10:{id:02}:00"),
            data_type: "TEXT".to_owned(),
            content: format!("content-{id}"),
            preview: Some(format!("preview-{id}")),
            thumbnail_path: None,
            is_favorite: false,
        }
    }

    fn text_capture(id: i64, text: &str, favorite: bool) -> CaptureEvent {
        CaptureEvent::Text(TextCapture {
            id,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            preview: text.to_owned(),
            content_len: text.chars().count(),
            content: text.to_owned(),
            is_favorite: favorite,
        })
    }

    fn image_capture(id: i64, path: &str, favorite: bool) -> CaptureEvent {
        CaptureEvent::Image(ImageCapture {
            id,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            preview: "[Image]".to_owned(),
            content: path.to_owned(),
            thumbnail_path: Some(format!("{path}.thumb.webp")),
            width: 10,
            height: 10,
            is_favorite: favorite,
            duplicate: false,
        })
    }

    fn page(count: usize) -> Vec<HistoryEntry> {
        (1..=count as i64).map(entry).collect()
    }

    #[test]
    fn filter_maps_to_core_history_filter() {
        assert_eq!(Filter::All.history_filter(), HistoryFilter::All);
        assert_eq!(Filter::Text.history_filter(), HistoryFilter::Text);
        assert_eq!(Filter::Image.history_filter(), HistoryFilter::Image);
        assert_eq!(Filter::Favorites.history_filter(), HistoryFilter::Favorites);
    }

    #[test]
    fn first_page_sets_has_more_only_for_full_page() {
        let mut state = ListState::new();
        let (generation, _, query) = state.begin_first();
        assert!(query.is_none());
        assert!(state.loading_first);
        assert!(state.apply_first(generation, page(PAGE_SIZE as usize)));
        assert!(state.has_more);
        assert!(!state.loading_first);

        let (generation, _, _) = state.begin_first();
        assert!(state.apply_first(generation, page(PAGE_SIZE as usize - 1)));
        assert!(!state.has_more);
    }

    #[test]
    fn caps_entries_at_max_items() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, page(MAX_ITEMS));

        assert!(!state.has_more);
        assert!(state.begin_more().is_none());
        assert_eq!(state.entries.len(), MAX_ITEMS);
    }

    #[test]
    fn more_page_deduplicates_by_id() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, page(2));
        state.has_more = true;

        let (_generation, _, _, offset) = state.begin_more().expect("允许加载更多");
        assert_eq!(offset, 2);
        assert!(state.apply_more(generation, offset, vec![entry(2), entry(3)]));
        let ids: Vec<i64> = state.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[test]
    fn stale_generation_is_ignored() {
        let mut state = ListState::new();
        let (old_generation, _, _) = state.begin_first();
        let (new_generation, _, _) = state.begin_first();
        assert_ne!(old_generation, new_generation);

        assert!(!state.apply_first(old_generation, page(1)));
        assert!(state.entries.is_empty());
        assert!(state.apply_first(new_generation, page(3)));
        assert_eq!(state.entries.len(), 3);
    }

    #[test]
    fn begin_more_is_blocked_while_loading_or_after_error() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, page(PAGE_SIZE as usize));
        state.has_more = true;

        state.loading_first = true;
        assert!(state.begin_more().is_none());
        state.loading_first = false;

        state.more_error = Some("失败".to_owned());
        assert!(state.begin_more().is_none());
        state.retry_more();
        assert!(state.begin_more().is_some());
    }

    #[test]
    fn capture_matching_obeys_filter_and_query() {
        assert!(capture_matches(
            Filter::All,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(capture_matches(
            Filter::Text,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(!capture_matches(
            Filter::Image,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(!capture_matches(
            Filter::Favorites,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(capture_matches(
            Filter::All,
            "hello",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(capture_matches(
            Filter::All,
            "世界",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));
        assert!(!capture_matches(
            Filter::All,
            "不存在",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false
        ));

        assert!(capture_matches(
            Filter::Image,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            false
        ));
        assert!(!capture_matches(
            Filter::Text,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            false
        ));
        assert!(capture_matches(
            Filter::Favorites,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            true
        ));

        assert!(capture_matches(
            Filter::Favorites,
            "收藏",
            "TEXT",
            "收藏过的文本",
            "收藏过的文本",
            true
        ));
    }

    #[test]
    fn on_capture_upserts_to_top_and_replaces_same_id() {
        let mut state = ListState::new();
        state.entries = vec![entry(1), entry(2)];

        assert!(state.on_capture(&text_capture(2, "updated", false)));
        let ids: Vec<i64> = state.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![2, 1]);
        assert_eq!(state.entries[0].content, "updated");
        assert_eq!(state.entries.len(), 2);
    }

    #[test]
    fn on_capture_skips_non_matching_filter() {
        let mut state = ListState::new();
        state.filter = Filter::Image;
        assert!(!state.on_capture(&text_capture(1, "文本", false)));
        assert!(state.entries.is_empty());

        state.filter = Filter::All;
        state.query = "needle".to_owned();
        assert!(!state.on_capture(&text_capture(2, "unrelated", false)));
        assert!(state.on_capture(&text_capture(3, "a needle here", false)));
    }

    #[test]
    fn on_image_capture_sets_thumbnail_and_type() {
        let mut state = ListState::new();
        assert!(state.on_capture(&image_capture(9, "/tmp/images/img_1.png", false)));
        assert_eq!(state.entries.len(), 1);
        let entry = &state.entries[0];
        assert_eq!(entry.data_type, "IMAGE");
        assert_eq!(entry.preview.as_deref(), Some("[Image]"));
        assert_eq!(entry.content, "/tmp/images/img_1.png");
        assert_eq!(
            entry.thumbnail_path.as_deref(),
            Some("/tmp/images/img_1.png.thumb.webp")
        );

        state.filter = Filter::Text;
        assert!(!state.on_capture(&image_capture(10, "/tmp/images/img_2.png", false)));

        state.filter = Filter::Image;
        assert!(state.on_capture(&image_capture(10, "/tmp/images/img_2.png", false)));
    }

    #[test]
    fn unfavoriting_in_favorites_filter_removes_entry() {
        let mut state = ListState::new();
        state.filter = Filter::Favorites;
        let mut favorite = entry(1);
        favorite.is_favorite = true;
        state.entries = vec![favorite];

        state.set_favorite(1, false);
        assert!(state.entries.is_empty());

        state.filter = Filter::All;
        state.entries = vec![entry(2)];
        state.set_favorite(2, true);
        assert!(state.entries[0].is_favorite);
    }

    #[test]
    fn remove_entry_deletes_by_id() {
        let mut state = ListState::new();
        state.entries = vec![entry(1), entry(2)];
        state.remove_entry(1);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].id, 2);
    }

    #[test]
    fn fuzzy_trigger_requires_page_query_and_few_sql_results() {
        // 第一页、长度 ≥ 4、SQL < 5 才触发。
        assert!(should_trigger_fuzzy(Filter::All, "welocme", 0));
        assert!(should_trigger_fuzzy(Filter::Text, "nihoa", 4));
        // SQL 结果达到 5 条不触发。
        assert!(!should_trigger_fuzzy(Filter::All, "welocme", 5));
        // 查询过短不触发（含 trim 后长度）。
        assert!(!should_trigger_fuzzy(Filter::All, "wel", 0));
        assert!(!should_trigger_fuzzy(Filter::All, "  abc  ", 0));
        // IMAGE 筛选永不触发；收藏筛选允许（仅并入收藏项由 core 处理）。
        assert!(!should_trigger_fuzzy(Filter::Image, "welocme", 0));
        assert!(should_trigger_fuzzy(Filter::Favorites, "welocme", 0));
        // 空查询不触发。
        assert!(!should_trigger_fuzzy(Filter::All, "", 0));
    }

    #[test]
    fn merge_fuzzy_dedupes_ignores_stale_and_recomputes_has_more() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2)]);
        // 合并：id 2 已存在，只追加 3、4。
        assert!(state.merge_fuzzy(generation, vec![entry(2), entry(3), entry(4)]));
        let ids: Vec<i64> = state.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        assert!(!state.has_more, "不足一页不应开启加载更多");

        // 过期 generation 的响应被丢弃。
        assert!(!state.merge_fuzzy(generation + 1, vec![entry(5)]));
        assert_eq!(state.entries.len(), 4);

        // 合并到一页后允许继续加载。
        let (generation, _, _) = state.begin_first();
        let page: Vec<HistoryEntry> = (1..=5).map(entry).collect();
        state.apply_first(generation, page);
        let extra: Vec<HistoryEntry> = (6..=PAGE_SIZE).map(entry).collect();
        assert!(state.merge_fuzzy(generation, extra));
        assert!(state.has_more);
        assert_eq!(state.entries.len(), PAGE_SIZE as usize);
    }

    #[test]
    fn selection_initializes_on_non_empty_first_page_and_resets_when_empty() {
        let mut state = ListState::new();
        assert_eq!(state.selected_index, None);
        assert!(state.selected_entry().is_none());

        let (gen1, _, _) = state.begin_first();
        assert!(state.apply_first(gen1, vec![entry(10), entry(20), entry(30)]));
        assert_eq!(state.selected_index, Some(0));
        assert_eq!(state.selected_entry().map(|e| e.id), Some(10));

        // 移动选中项后重新加载首屏应重置到第 0 行。
        state.select_last();
        assert_eq!(state.selected_index, Some(2));
        let (gen2, _, _) = state.begin_first();
        assert!(state.apply_first(gen2, vec![entry(100), entry(200)]));
        assert_eq!(state.selected_index, Some(0));
        assert_eq!(state.selected_entry().map(|e| e.id), Some(100));

        // 过期 generation 不得覆盖选中项。
        state.select_next();
        assert_eq!(state.selected_index, Some(1));
        assert!(!state.apply_first(gen1, vec![entry(1)]));
        assert_eq!(state.selected_index, Some(1));

        // 首屏为空时选中项回到 None。
        let (gen3, _, _) = state.begin_first();
        assert!(state.apply_first(gen3, Vec::new()));
        assert_eq!(state.selected_index, None);
        assert!(state.selected_entry().is_none());
    }

    #[test]
    fn selection_stepping_clamps_at_list_bounds_and_handles_empty() {
        let mut state = ListState::new();
        assert_eq!(state.select_next(), None);
        assert_eq!(state.select_prev(), None);
        assert_eq!(state.select_first(), None);
        assert_eq!(state.select_last(), None);

        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2), entry(3)]);
        assert_eq!(state.selected_index, Some(0));

        // 顶部继续向上仍停留在 0。
        assert_eq!(state.select_prev(), Some(0));
        assert_eq!(state.select_next(), Some(1));
        assert_eq!(state.select_next(), Some(2));
        // 底部继续向下仍停留在末尾。
        assert_eq!(state.select_next(), Some(2));
        assert_eq!(state.select_first(), Some(0));
        assert_eq!(state.select_last(), Some(2));
        assert_eq!(state.select_prev(), Some(1));
    }

    #[test]
    fn selection_preserves_and_clamps_across_pagination_and_fuzzy_merge() {
        let mut state = ListState::new();
        let (gen1, _, _) = state.begin_first();
        state.apply_first(gen1, vec![entry(1), entry(2), entry(3)]);
        state.has_more = true;
        state.select_last();
        assert_eq!(state.selected_index, Some(2));

        // 加载更多保留当前选中下标。
        let (_, _, _, offset) = state.begin_more().expect("允许加载更多");
        assert!(state.apply_more(gen1, offset, vec![entry(4), entry(5)]));
        assert_eq!(state.selected_index, Some(2));

        // 首屏 SQL 为空时，模糊兜底并入结果后应自动选中第 0 行。
        let (gen2, _, _) = state.begin_first();
        state.apply_first(gen2, Vec::new());
        assert_eq!(state.selected_index, None);
        assert!(state.merge_fuzzy(gen2, vec![entry(11), entry(12)]));
        assert_eq!(state.selected_index, Some(0));
        assert_eq!(state.selected_entry().map(|e| e.id), Some(11));
    }

    #[test]
    fn selection_clamps_on_delete_unfavorite_and_capture() {
        // 删除末尾选中项时向前钳制，删空后变为 None。
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2), entry(3)]);
        state.select_last();
        assert_eq!(state.selected_index, Some(2));

        state.remove_entry(3);
        assert_eq!(state.selected_index, Some(1));
        state.remove_entry(1);
        assert_eq!(state.selected_index, Some(0));
        state.remove_entry(2);
        assert_eq!(state.selected_index, None);

        // 从空列表收到新捕获时自动选中第 0 行。
        assert!(state.on_capture(&text_capture(10, "first", true)));
        assert_eq!(state.selected_index, Some(0));
        assert!(state.on_capture(&text_capture(11, "second", true)));
        state.select_last();
        assert_eq!(state.selected_index, Some(1));

        // 收藏筛选下取消收藏移出列表时钳制选中项并在清空后置为 None。
        state.filter = Filter::Favorites;
        state.set_favorite(10, false);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.selected_index, Some(0));
        state.set_favorite(11, false);
        assert!(state.entries.is_empty());
        assert_eq!(state.selected_index, None);
    }

    #[test]
    fn begin_first_after_clear_entries_clears_selection() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2)]);
        assert_eq!(state.selected_index, Some(0));

        state.entries.clear();
        state.begin_first();
        assert_eq!(state.selected_index, None);
    }
}
