//! 历史列表的纯状态机：分页、筛选、增量插入与本地变更。
//!
//! 不依赖 egui 与真实数据库，便于单测覆盖分页边界、捕获匹配与收藏/删除语义。

use std::collections::HashSet;

use pyclip_core::{
    CaptureEvent, HistoryEntrySummary, HistoryFilter, MIN_FUZZY_QUERY_CHARS, count_lines,
};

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
    Files,
    Favorites,
    Group(i64),
}

impl Filter {
    /// 按界面顺序排列的全部固定筛选。
    pub const ALL: [Filter; 5] = [
        Filter::All,
        Filter::Text,
        Filter::Image,
        Filter::Files,
        Filter::Favorites,
    ];

    /// 中文界面文案。
    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "全部",
            Filter::Text => "文本",
            Filter::Image => "图片",
            Filter::Files => "文件",
            Filter::Favorites => "收藏",
            Filter::Group(_) => "分组",
        }
    }

    /// 映射到 core 的查询筛选。
    pub fn history_filter(self) -> HistoryFilter {
        match self {
            Filter::All => HistoryFilter::All,
            Filter::Text => HistoryFilter::Text,
            Filter::Image => HistoryFilter::Image,
            Filter::Files => HistoryFilter::Files,
            Filter::Favorites => HistoryFilter::Favorites,
            Filter::Group(id) => HistoryFilter::Group(id),
        }
    }

    /// 若当前为自定义分组筛选则返回分组 id。
    pub fn group_id(self) -> Option<i64> {
        match self {
            Filter::Group(id) => Some(id),
            _ => None,
        }
    }
}

/// 行内操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowAction {
    /// 点击整行或按 Shift+Enter：仅写回剪贴板并隐藏窗口，不发送自动粘贴（富文本保留格式）。
    Paste(i64),
    /// 按 Enter / Ctrl+1..0：写回剪贴板、隐藏窗口并在支持时自动粘贴（富文本保留格式）。
    PasteAuto(i64),
    /// 按 Ctrl+Alt+C 或点击「纯文本」按钮：仅以纯文本写回剪贴板并隐藏窗口，不删除已存富文本。
    CopyPlainText(i64),
    /// 按 Ctrl+Shift+Enter：仅以纯文本写回剪贴板、隐藏窗口并在支持时自动粘贴，不删除已存富文本。
    PastePlainTextAuto(i64),
    /// 切换收藏。
    ToggleFavorite(i64),
    /// 编辑条目内容与备注（F2 或点击编辑按钮）。
    Edit(i64),
    /// 编辑条目备注（Shift+F2）。
    EditNote(i64),
    /// 设置或取消条目的自定义分组归属。
    SetGroup(i64, Option<i64>),
    /// 删除记录。
    Delete(i64),
    /// 拖拽历史卡片到外部应用（Win32 OLE DoDragDrop）。
    StartDrag(i64),
}

/// 列表分页与查询状态。
#[derive(Debug, Default)]
pub struct ListState {
    /// 查询代次；每次重置自增，用于丢弃过期响应。
    pub generation: u64,
    pub filter: Filter,
    /// 已生效（防抖后）的搜索词，空串表示普通列表。
    pub query: String,
    pub entries: Vec<HistoryEntrySummary>,
    /// 当前键盘选中的行索引；列表为空时为 `None`。
    pub selected: Option<usize>,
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

    /// 当前选中的行索引（若列表为空则恒为 `None`）。
    pub fn selected_index(&self) -> Option<usize> {
        self.selected.filter(|&index| index < self.entries.len())
    }

    /// 当前选中的条目。
    pub fn selected_entry(&self) -> Option<&HistoryEntrySummary> {
        self.selected_index()
            .and_then(|index| self.entries.get(index))
    }

    /// 当前选中的条目 id。
    pub fn selected_id(&self) -> Option<i64> {
        self.selected_entry().map(|entry| entry.id)
    }

    /// 返回指定可见槽位（0-based）的条目 id。
    pub fn entry_id_at(&self, index: usize) -> Option<i64> {
        self.entries.get(index).map(|entry| entry.id)
    }

    /// 将选中项重置到首条；列表为空时清空选中。
    pub fn reset_selection(&mut self) {
        self.selected = (!self.entries.is_empty()).then_some(0);
    }

    /// 直接选中指定行（越界时收敛到末尾）；列表为空时返回 `None`。
    pub fn select_index(&mut self, index: usize) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected = None;
            return None;
        }
        let clamped = index.min(self.entries.len() - 1);
        self.selected = Some(clamped);
        Some(clamped)
    }

    /// 相对当前选中行移动 `delta` 步并收敛在 `[0, len - 1]` 范围内。
    pub fn move_selection(&mut self, delta: isize) -> Option<usize> {
        if self.entries.is_empty() {
            self.selected = None;
            return None;
        }
        let max_index = (self.entries.len() - 1) as isize;
        let current = self.selected_index().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, max_index) as usize;
        self.selected = Some(next);
        Some(next)
    }

    /// 跳转到首条。
    pub fn select_first(&mut self) -> Option<usize> {
        self.select_index(0)
    }

    /// 跳转到当前已加载的最后一条。
    pub fn select_last(&mut self) -> Option<usize> {
        let last = self.entries.len().checked_sub(1)?;
        self.select_index(last)
    }

    /// 保持选中索引落在有效范围内；列表非空且尚未选中时默认选中首条。
    fn clamp_selection(&mut self) {
        if self.entries.is_empty() {
            self.selected = None;
        } else {
            let max_index = self.entries.len() - 1;
            self.selected = Some(self.selected.map_or(0, |index| index.min(max_index)));
        }
    }

    /// 在移除了位于 `removed_index` 的条目后调整选中索引。
    fn adjust_selection_after_removal(&mut self, removed_index: Option<usize>) {
        if self.entries.is_empty() {
            self.selected = None;
            return;
        }
        let max_index = self.entries.len() - 1;
        let next = match (self.selected, removed_index) {
            (Some(selected), Some(removed)) if removed < selected => selected - 1,
            (Some(selected), _) => selected.min(max_index),
            (None, _) => 0,
        };
        self.selected = Some(next);
    }

    /// 开始一次首屏查询：generation 自增并重置分页状态。
    pub fn begin_first(&mut self) -> (u64, HistoryFilter, Option<String>) {
        self.generation = self.generation.wrapping_add(1);
        self.loading_first = true;
        self.loading_more = false;
        self.has_more = false;
        self.error = None;
        self.more_error = None;
        self.reset_selection();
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
    pub fn apply_first(&mut self, generation: u64, entries: Vec<HistoryEntrySummary>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.has_more = reached_page_limit(entries.len());
        self.entries = entries;
        self.loading_first = false;
        self.loading_more = false;
        self.error = None;
        self.reset_selection();
        true
    }

    /// 应用下一页响应（按 id 去重）；generation 不匹配时忽略。
    pub fn apply_more(
        &mut self,
        generation: u64,
        _offset: usize,
        page: Vec<HistoryEntrySummary>,
    ) -> bool {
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
    pub fn merge_fuzzy(&mut self, generation: u64, fuzzy: Vec<HistoryEntrySummary>) -> bool {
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

    /// 就地更新一条记录（保持原位置与选中状态）；列表中不存在时返回 `false`。
    pub fn update_entry(&mut self, updated: HistoryEntrySummary) -> bool {
        if let Some(slot) = self.entries.iter_mut().find(|entry| entry.id == updated.id) {
            *slot = updated;
            true
        } else {
            false
        }
    }

    /// 本地更新收藏状态；收藏筛选下取消收藏会立即移出列表。
    pub fn set_favorite(&mut self, id: i64, value: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.is_favorite = value;
        }
        if !value && self.filter == Filter::Favorites {
            let removed_index = self.entries.iter().position(|entry| entry.id == id);
            self.entries.retain(|entry| entry.id != id);
            self.adjust_selection_after_removal(removed_index);
        }
    }

    /// 本地更新条目的分组归属；若当前正在查看某个自定义分组且条目不再属于该分组，立即移出列表。
    pub fn set_entry_group(&mut self, id: i64, group_id: Option<i64>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.group_id = group_id;
        }
        if let Some(active_group) = self.filter.group_id() {
            if group_id != Some(active_group) {
                let removed_index = self.entries.iter().position(|entry| entry.id == id);
                self.entries.retain(|entry| entry.id != id);
                self.adjust_selection_after_removal(removed_index);
            }
        }
    }

    /// 删除某个分组后，清空已加载条目上对应的 `group_id`；若正在查看该分组则回退到 `Filter::All`。
    pub fn clear_group(&mut self, group_id: i64) -> bool {
        for entry in &mut self.entries {
            if entry.group_id == Some(group_id) {
                entry.group_id = None;
            }
        }
        if self.filter == Filter::Group(group_id) {
            self.filter = Filter::All;
            true
        } else {
            false
        }
    }

    /// 本地移除一条记录。
    pub fn remove_entry(&mut self, id: i64) {
        let removed_index = self.entries.iter().position(|entry| entry.id == id);
        self.entries.retain(|entry| entry.id != id);
        self.adjust_selection_after_removal(removed_index);
    }

    /// 本地移除一条记录并返回其原索引与条目，供延迟删除撤销使用。
    pub fn remove_entry_with_index(&mut self, id: i64) -> Option<(usize, HistoryEntrySummary)> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(index);
        self.adjust_selection_after_removal(Some(index));
        Some((index, entry))
    }

    /// 在指定索引（夹紧到当前列表长度）恢复条目，按 id 去重、截断到上限并重新选中恢复行。
    pub fn restore_entry(&mut self, index: usize, entry: HistoryEntrySummary) {
        let id = entry.id;
        self.entries.retain(|existing| existing.id != id);
        let pos = index.min(self.entries.len());
        self.entries.insert(pos, entry);
        self.entries.truncate(MAX_ITEMS);
        self.select_index(pos);
    }

    /// 把条目移到顶部（同 id 先移除），并截断到上限。
    pub fn upsert_entry(&mut self, entry: HistoryEntrySummary) {
        let id = entry.id;
        self.entries.retain(|existing| existing.id != id);
        self.entries.insert(0, entry);
        self.entries.truncate(MAX_ITEMS);
        self.clamp_selection();
    }

    /// 处理一次捕获（文本、图片或文件）；匹配当前筛选/搜索时增量插到顶部并返回 `true`。
    pub fn on_capture(&mut self, event: &CaptureEvent) -> bool {
        let (data_type, content, preview, thumbnail, is_favorite, group_id) = match event {
            CaptureEvent::Text(capture) => (
                "TEXT",
                capture.content.as_str(),
                capture.preview.as_str(),
                None,
                capture.is_favorite,
                capture.group_id,
            ),
            CaptureEvent::Image(capture) => (
                "IMAGE",
                capture.content.as_str(),
                capture.preview.as_str(),
                capture.thumbnail_path.clone(),
                capture.is_favorite,
                capture.group_id,
            ),
            CaptureEvent::Files(capture) => (
                "FILES",
                capture.content.as_str(),
                capture.preview.as_str(),
                None,
                capture.is_favorite,
                capture.group_id,
            ),
        };
        if !capture_matches(
            self.filter,
            &self.query,
            data_type,
            content,
            preview,
            is_favorite,
            group_id,
        ) {
            return false;
        }
        let (
            id,
            timestamp,
            line_count,
            char_count,
            image_path,
            first_file_path,
            has_rich_text,
            has_html,
            has_rtf,
        ) = match event {
            CaptureEvent::Text(capture) => (
                capture.id,
                capture.timestamp.as_str(),
                Some(count_lines(&capture.content)),
                Some(capture.content_len),
                None,
                None,
                capture.has_rich_text,
                capture.has_html,
                capture.has_rtf,
            ),
            CaptureEvent::Image(capture) => (
                capture.id,
                capture.timestamp.as_str(),
                None,
                None,
                Some(capture.content.clone()),
                None,
                false,
                false,
                false,
            ),
            CaptureEvent::Files(capture) => (
                capture.id,
                capture.timestamp.as_str(),
                Some(capture.paths.len()),
                Some(capture.content.chars().count()),
                None,
                capture.paths.first().cloned(),
                false,
                false,
                false,
            ),
        };
        let existing_note = self
            .entries
            .iter()
            .find(|existing| existing.id == id)
            .and_then(|existing| existing.note.clone());
        self.upsert_entry(HistoryEntrySummary {
            id,
            timestamp: timestamp.to_owned(),
            data_type: data_type.to_owned(),
            preview: Some(preview.to_owned()),
            thumbnail_path: thumbnail,
            is_favorite,
            group_id,
            note: existing_note,
            line_count,
            char_count,
            image_path,
            first_file_path,
            has_rich_text,
            has_html,
            has_rtf,
        });
        true
    }
}

/// 当前筛选/搜索是否接受这条新捕获。
///
/// 增量插入不参与模糊兜底；SQL 搜索覆盖 content/preview/pinyin/note 五列，新捕获
/// 条目虽已带拼音列，但这里只做 content/preview 的大小写不敏感子串判断，
/// 与主查询在常见输入下保持一致。
pub fn capture_matches(
    filter: Filter,
    committed_query: &str,
    data_type: &str,
    content: &str,
    preview: &str,
    is_favorite: bool,
    group_id: Option<i64>,
) -> bool {
    let type_matches = match filter {
        Filter::All => true,
        Filter::Text => data_type == "TEXT",
        Filter::Image => data_type == "IMAGE",
        Filter::Files => data_type == "FILES",
        Filter::Favorites => is_favorite,
        Filter::Group(active_group) => group_id == Some(active_group),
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
    use pyclip_core::{FilesCapture, ImageCapture, TextCapture};

    fn entry(id: i64) -> HistoryEntrySummary {
        let preview = format!("preview-{id}");
        let char_count = preview.chars().count();
        HistoryEntrySummary {
            id,
            timestamp: format!("2026-12-07 10:{id:02}:00"),
            data_type: "TEXT".to_owned(),
            preview: Some(preview),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(1),
            char_count: Some(char_count),
            image_path: None,
            first_file_path: None,
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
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
            group_id: None,
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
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
            group_id: None,
            duplicate: false,
        })
    }

    fn files_capture(id: i64, paths: &[&str], favorite: bool) -> CaptureEvent {
        let owned: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let content = pyclip_core::serialize_file_paths(&owned);
        let preview = pyclip_core::files_preview(&owned);
        CaptureEvent::Files(FilesCapture {
            id,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            preview,
            content,
            paths: owned,
            is_favorite: favorite,
            group_id: None,
        })
    }

    fn page(count: usize) -> Vec<HistoryEntrySummary> {
        (1..=count as i64).map(entry).collect()
    }

    #[test]
    fn filter_maps_to_core_history_filter() {
        assert_eq!(Filter::All.history_filter(), HistoryFilter::All);
        assert_eq!(Filter::Text.history_filter(), HistoryFilter::Text);
        assert_eq!(Filter::Image.history_filter(), HistoryFilter::Image);
        assert_eq!(Filter::Files.history_filter(), HistoryFilter::Files);
        assert_eq!(Filter::Favorites.history_filter(), HistoryFilter::Favorites);
        assert_eq!(Filter::Group(42).history_filter(), HistoryFilter::Group(42));
        assert_eq!(Filter::Group(42).group_id(), Some(42));
        assert_eq!(Filter::All.group_id(), None);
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
            false,
            None
        ));
        assert!(capture_matches(
            Filter::Text,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));
        assert!(!capture_matches(
            Filter::Image,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));
        assert!(!capture_matches(
            Filter::Favorites,
            "",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));
        assert!(capture_matches(
            Filter::All,
            "hello",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));
        assert!(capture_matches(
            Filter::All,
            "世界",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));
        assert!(!capture_matches(
            Filter::All,
            "不存在",
            "TEXT",
            "Hello 世界",
            "Hello 世界",
            false,
            None
        ));

        assert!(capture_matches(
            Filter::Image,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            false,
            None
        ));
        assert!(!capture_matches(
            Filter::Text,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            false,
            None
        ));
        assert!(capture_matches(
            Filter::Favorites,
            "",
            "IMAGE",
            "/img.png",
            "[Image]",
            true,
            None
        ));

        assert!(capture_matches(
            Filter::Favorites,
            "收藏",
            "TEXT",
            "收藏过的文本",
            "收藏过的文本",
            true,
            None
        ));
    }

    #[test]
    fn on_capture_upserts_to_top_and_replaces_same_id() {
        let mut state = ListState::new();
        state.entries = vec![entry(1), entry(2)];

        assert!(state.on_capture(&text_capture(2, "updated", false)));
        let ids: Vec<i64> = state.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![2, 1]);
        assert_eq!(state.entries[0].preview.as_deref(), Some("updated"));
        assert_eq!(state.entries[0].line_count, Some(1));
        assert_eq!(state.entries[0].char_count, Some(7));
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
        assert_eq!(entry.image_path.as_deref(), Some("/tmp/images/img_1.png"));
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
    fn on_files_capture_matches_files_filter_and_search() {
        let mut state = ListState::new();
        let event = files_capture(
            42,
            &[
                r"C:\Users\Alice\Docs\report.pdf",
                r"C:\Users\Alice\Docs\slides.pptx",
            ],
            false,
        );

        assert!(state.on_capture(&event));
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].data_type, "FILES");
        assert_eq!(
            state.entries[0].preview.as_deref(),
            Some("report.pdf 等 2 项")
        );

        state.filter = Filter::Text;
        assert!(!state.on_capture(&files_capture(43, &[r"C:\a.txt"], false)));

        state.filter = Filter::Files;
        assert!(state.on_capture(&files_capture(43, &[r"C:\a.txt"], false)));

        state.query = "slides".to_owned();
        assert!(state.on_capture(&event));
        assert!(!state.on_capture(&files_capture(44, &[r"C:\unrelated.txt"], false)));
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
    fn remove_with_index_and_restore_preserves_position_and_clamps() {
        let mut state = ListState::new();
        let mut fav = entry(2);
        fav.is_favorite = true;
        state.entries = vec![entry(1), fav.clone(), entry(3)];

        let (index, removed) = state.remove_entry_with_index(2).expect("应找到并移除 id=2");
        assert_eq!(index, 1);
        assert_eq!(removed.id, 2);
        assert!(removed.is_favorite);
        assert_eq!(
            state.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert!(state.remove_entry_with_index(999).is_none());

        // 恢复到原索引 1，保持收藏标记不变。
        state.restore_entry(index, removed);
        assert_eq!(
            state.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(state.entries[1].is_favorite);

        // 当列表缩短后，索引应夹紧到当前长度末尾，不越界。
        let (_, removed) = state.remove_entry_with_index(3).unwrap();
        state.entries.clear();
        state.restore_entry(5, removed);
        assert_eq!(
            state.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![3]
        );

        // 重复 id 恢复时应去重。
        state.restore_entry(0, entry(3));
        assert_eq!(state.entries.len(), 1);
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
        let page: Vec<HistoryEntrySummary> = (1..=5).map(entry).collect();
        state.apply_first(generation, page);
        let extra: Vec<HistoryEntrySummary> = (6..=PAGE_SIZE).map(entry).collect();
        assert!(state.merge_fuzzy(generation, extra));
        assert!(state.has_more);
        assert_eq!(state.entries.len(), PAGE_SIZE as usize);
    }

    #[test]
    fn selection_initializes_on_first_load_and_resets_on_reload() {
        let mut state = ListState::new();
        assert_eq!(state.selected_index(), None);
        assert_eq!(state.selected_id(), None);

        // 首屏非空：默认选中第 0 项。
        let (generation, _, _) = state.begin_first();
        assert!(state.apply_first(generation, page(5)));
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(1));

        // 移动选中后，切换筛选或搜索重查第一页时必须重置回第 0 项。
        state.move_selection(3);
        assert_eq!(state.selected_index(), Some(3));
        state.filter = Filter::Text;
        state.query = "content".to_owned();
        let (generation, _, _) = state.begin_first();
        assert!(state.apply_first(generation, page(4)));
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(1));

        // 空结果时选中项清空为 None。
        let (generation, _, _) = state.begin_first();
        assert!(state.apply_first(generation, Vec::new()));
        assert_eq!(state.selected_index(), None);
        assert_eq!(state.selected_id(), None);
    }

    #[test]
    fn selection_moves_within_bounds_and_supports_first_last() {
        let mut state = ListState::new();
        assert_eq!(state.move_selection(1), None);
        assert_eq!(state.select_first(), None);
        assert_eq!(state.select_last(), None);

        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, page(6));

        // 向上越界收敛到 0。
        assert_eq!(state.move_selection(-5), Some(0));
        // 正常向下移动与 PageDown。
        assert_eq!(state.move_selection(1), Some(1));
        assert_eq!(state.move_selection(3), Some(4));
        // 向下越界收敛到末尾。
        assert_eq!(state.move_selection(10), Some(5));
        assert_eq!(state.selected_id(), Some(6));
        // Home / End。
        assert_eq!(state.select_first(), Some(0));
        assert_eq!(state.select_last(), Some(5));
        // 槽位 id 查询。
        assert_eq!(state.entry_id_at(0), Some(1));
        assert_eq!(state.entry_id_at(5), Some(6));
        assert_eq!(state.entry_id_at(6), None);
    }

    #[test]
    fn selection_clamps_and_adjusts_cleanly_on_delete_and_unfavorite() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(10), entry(20), entry(30), entry(40)]);
        state.select_index(2); // 选中 id=30

        // 删除选中项之前的条目（id=10）：选中索引前移，仍指向 id=30。
        state.remove_entry(10);
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(30));

        // 删除当前选中项（id=30）：选中落到下一个有效条目（id=40）。
        state.remove_entry(30);
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(40));

        // 删除最后一项（id=40）：选中收敛到新的最后一项（id=20）。
        state.remove_entry(40);
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(20));

        // 删空列表：选中变为 None。
        state.remove_entry(20);
        assert_eq!(state.selected_index(), None);

        // 收藏筛选下取消收藏导致条目移出时同样收敛。
        state.filter = Filter::Favorites;
        let mut fav1 = entry(1);
        fav1.is_favorite = true;
        let mut fav2 = entry(2);
        fav2.is_favorite = true;
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![fav1, fav2]);
        state.select_index(1);
        state.set_favorite(2, false);
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(1));
    }

    #[test]
    fn selection_survives_pagination_fuzzy_merge_and_incremental_capture() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2)]);
        state.has_more = true;
        state.select_index(1);

        // 加载更多保留当前选中。
        let (_, _, _, offset) = state.begin_more().expect("允许加载更多");
        assert!(state.apply_more(generation, offset, vec![entry(3), entry(4)]));
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(2));

        // 模糊合并在列表原本为空时初始化选中为 0。
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, Vec::new());
        assert_eq!(state.selected_index(), None);
        assert!(state.merge_fuzzy(generation, vec![entry(9), entry(10)]));
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(9));

        // 空列表增量捕获后选中第 0 条。
        let mut empty = ListState::new();
        assert!(empty.on_capture(&text_capture(5, "hello", false)));
        assert_eq!(empty.selected_index(), Some(0));
        assert_eq!(empty.selected_id(), Some(5));
    }

    #[test]
    fn remove_entry_with_index_keeps_selection_valid_and_restore_reselects() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(10), entry(20), entry(30), entry(40)]);

        // 删除首行：选中停留在新的第 0 行（id=20）。
        state.select_index(0);
        let (first_idx, first) = state.remove_entry_with_index(10).expect("应移除首行");
        assert_eq!(first_idx, 0);
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(20));

        // 撤销恢复首行：重新选中索引 0（id=10）。
        state.restore_entry(first_idx, first);
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(10));

        // 删除当前选中项之前的条目（selected=2 指向 id=30，删除 id=10）：选中索引前移但仍指向 id=30。
        state.select_index(2);
        let (before_idx, before) = state.remove_entry_with_index(10).expect("应移除前置行");
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(30));
        state.restore_entry(before_idx, before);
        assert_eq!(state.selected_index(), Some(0));
        assert_eq!(state.selected_id(), Some(10));

        // 删除中间行（selected=1 指向 id=20）：选中停留在同索引的下一项（id=30）。
        state.select_index(1);
        let (mid_idx, mid) = state.remove_entry_with_index(20).expect("应移除中间行");
        assert_eq!(mid_idx, 1);
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(30));

        // 恢复中间行：重新选中索引 1（id=20）。
        state.restore_entry(mid_idx, mid);
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.selected_id(), Some(20));

        // 删除最后一行（selected=3 指向 id=40）：选中收敛到新的最后一行（index=2, id=30）。
        state.select_index(3);
        let (last_idx, last) = state.remove_entry_with_index(40).expect("应移除末行");
        assert_eq!(last_idx, 3);
        assert_eq!(state.selected_index(), Some(2));
        assert_eq!(state.selected_id(), Some(30));

        // 恢复最后一行：重新选中索引 3（id=40）。
        state.restore_entry(last_idx, last);
        assert_eq!(state.selected_index(), Some(3));
        assert_eq!(state.selected_id(), Some(40));

        // 列表只剩一条时删除：选中变为 None，恢复后重新选中 0。
        let mut single = ListState::new();
        let (generation, _, _) = single.begin_first();
        single.apply_first(generation, vec![entry(99)]);
        let (only_idx, only) = single.remove_entry_with_index(99).expect("应移除唯一条目");
        assert_eq!(single.selected_index(), None);
        assert_eq!(single.selected_id(), None);
        single.restore_entry(only_idx, only);
        assert_eq!(single.selected_index(), Some(0));
        assert_eq!(single.selected_id(), Some(99));
    }

    #[test]
    fn update_entry_replaces_in_place_and_capture_preserves_existing_note() {
        let mut state = ListState::new();
        let (generation, _, _) = state.begin_first();
        state.apply_first(generation, vec![entry(1), entry(2), entry(3)]);
        state.select_index(1);

        let mut edited = entry(2);
        edited.preview = Some("edited content".to_owned());
        edited.note = Some("important label".to_owned());
        assert!(state.update_entry(edited));
        assert_eq!(state.selected_index(), Some(1));
        assert_eq!(state.entries[1].preview.as_deref(), Some("edited content"));
        assert_eq!(state.entries[1].note.as_deref(), Some("important label"));
        assert!(!state.update_entry(entry(999)));

        // 重复复制同一条记录时应保留已附加的备注。
        assert!(state.on_capture(&text_capture(2, "edited content", false)));
        assert_eq!(state.entries[0].id, 2);
        assert_eq!(state.entries[0].note.as_deref(), Some("important label"));
    }

    #[test]
    fn group_filter_resets_pagination_removes_unassigned_and_filters_captures() {
        let mut state = ListState::new();
        state.filter = Filter::Group(7);
        let (gen1, filter, _) = state.begin_first();
        assert_eq!(filter, HistoryFilter::Group(7));

        let mut e1 = entry(1);
        e1.group_id = Some(7);
        let mut e2 = entry(2);
        e2.group_id = Some(7);
        state.apply_first(gen1, vec![e1, e2]);
        state.has_more = true;
        state.select_index(1);

        // 实时新捕获（无分组）不应出现在自定义分组视图中。
        assert!(!state.on_capture(&text_capture(3, "fresh ungrouped", false)));
        assert_eq!(state.entries.len(), 2);

        // 重复复制的条目若已属于当前分组，应置顶并保留 group_id。
        let dup_in_group = CaptureEvent::Text(TextCapture {
            id: 2,
            timestamp: "2026-12-07 10:59:00".to_owned(),
            preview: "preview-2".to_owned(),
            content_len: 9,
            content: "preview-2".to_owned(),
            is_favorite: false,
            group_id: Some(7),
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        });
        assert!(state.on_capture(&dup_in_group));
        assert_eq!(state.entries[0].id, 2);
        assert_eq!(state.entries[0].group_id, Some(7));

        // 在当前分组视图中取消条目归组，应立即从列表移除并收敛选中。
        state.set_entry_group(2, None);
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries[0].id, 1);
        assert_eq!(state.selected_id(), Some(1));

        // 切换到另一个分组时，begin_first 重置分页代次与 has_more。
        state.filter = Filter::Group(8);
        let (gen2, next_filter, _) = state.begin_first();
        assert_ne!(gen1, gen2);
        assert_eq!(next_filter, HistoryFilter::Group(8));
        assert!(!state.has_more);

        // 删除当前正在查看的分组会回退到 Filter::All 并清空条目的 group_id。
        let mut e8 = entry(8);
        e8.group_id = Some(8);
        state.apply_first(gen2, vec![e8]);
        assert!(state.clear_group(8));
        assert_eq!(state.filter, Filter::All);
        assert_eq!(state.entries[0].group_id, None);
    }
}
