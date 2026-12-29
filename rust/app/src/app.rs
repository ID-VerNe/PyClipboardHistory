//! GUI 主界面：历史列表、搜索、筛选与自定义分组、悬停预览、应用内编辑、设置中心与核心交互。
//!
//! 架构要点：
//! - 查询与写入在独立线程通过 `DbSession` 异步执行，UI 线程不阻塞；
//! - `IMAGE` / `FILES` 回贴通过 `RestoreWorker` 异步执行，整卡拖出走原生 Win32 OLE `DoDragDrop`；
//! - 剪贴板捕获通过 mpsc + `request_repaint` 增量刷新列表；
//! - 列表使用 `ScrollArea::show_rows` 虚拟化，仅渲染可视行，并提供语义化 WCAG 2.2 AA / 高对比度配色与可见焦点环。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Stroke, Vec2, pos2};
use pyclip_core::{
    CaptureEvent, ClearMode, ClipGroup, HistoryEntrySummary, PrivacyConfig, RetentionPolicy,
    StorageStats, file_display_name, parse_file_paths, partition_existing_paths,
};

use crate::debounce::{DEFAULT_DEBOUNCE, QueryDebounce};
use crate::drag::{self, CARD_DRAG_THRESHOLD_PX, DragOutcome, DragPayload, should_start_card_drag};
use crate::fonts;
use crate::format::TimestampFormatter;
use crate::list::{Filter, ListState, RowAction, should_trigger_fuzzy};
use crate::platform;
use crate::preview::{
    HoverOutcome, HoverState, PreviewCache, PreviewState, TEXT_PREVIEW_MAX_CHARS,
    TEXT_PREVIEW_MAX_LINES, TextPreviewContent, format_files_preview, format_text_preview,
    panel_layout, should_show_text_preview_for_summary, text_panel_layout,
    text_panel_max_content_width,
};
use crate::restore::{
    FILES_EXISTENCE_TIMEOUT, RestoreJob, RestoreOutcome, RestorePayload, RestoreResult,
    RestoreWorker, check_paths_with_timeout,
};
use crate::session::{AppEvent, DbRequest, DbSession};
use crate::system::{self, SystemAction};
use crate::theme::{self, Palette, ThemeMode};
use crate::thumbnails::{ThumbnailCache, ThumbnailState};
use crate::updater::{self, CheckTrigger, UpdateInfo, UpdateState, Updater};

pub const WINDOW_WIDTH: f32 = 420.0;
pub const WINDOW_HEIGHT: f32 = 800.0;

/// 单行卡片高度（不含 egui 自动插入的行间距）。
const ROW_HEIGHT: f32 = 68.0;
/// 距列表底部剩余行数达到该值时预取下一页。
const PREFETCH_ROWS: usize = 5;
/// 程序化显示窗口后的自动隐藏抑制期。
///
/// egui 在同一帧读到的是隐藏时的旧焦点状态，且 winit 的 Focus 命令要下一两帧
/// 才生效；显示后短暂抑制可避免窗口被立即再次隐藏。
const AUTO_HIDE_SUPPRESS_AFTER_SHOW: Duration = Duration::from_millis(300);
/// 普通提示的自动消失时长。
const NOTICE_DURATION: Duration = Duration::from_secs(4);
/// 删除操作的撤销窗口时长；到期后才真正提交 `DbRequest::Delete`。
const UNDO_DELETE_WINDOW: Duration = Duration::from_secs(5);
/// 卡片内“删除”与“收藏”按钮之间的额外水平间距，降低误触概率。
const DELETE_FAVORITE_GAP: f32 = 8.0;
/// `app_settings` 表中已保存全局快捷键的设置键。
const HOTKEY_SETTING_KEY: &str = "ui.hotkey";

/// 提示条样式：普通状态提示 vs 错误警告。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeKind {
    Info,
    Error,
}

/// 提示栏附带的交互动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoticeAction {
    UndoDelete,
}

/// 键盘导航与快捷操作命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardAction {
    MoveSelection(isize),
    SelectFirst,
    SelectLast,
    PasteSelected,
    CopySelectedOnly,
    PasteSelectedPlainText,
    CopySelectedPlainTextOnly,
    DeleteSelected,
    ToggleFavorite,
    EditSelected,
    EditSelectedNote,
    PasteSlot(usize),
}

/// 编辑器打开后的初始焦点目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorFocusTarget {
    Content,
    Note,
}

/// 应用内剪贴板编辑浮层状态。
#[derive(Debug, Clone)]
struct ClipEditorState {
    entry_id: i64,
    data_type: String,
    content: String,
    note: String,
    group_id: Option<i64>,
    initial_content: String,
    initial_note: String,
    initial_group_id: Option<i64>,
    confirm_discard: bool,
    thumbnail_path: Option<String>,
    files_summary: Option<FilesRowSummary>,
    validation_error: Option<String>,
    saving: bool,
    pending_focus: Option<EditorFocusTarget>,
}

impl ClipEditorState {
    fn is_dirty(&self) -> bool {
        let content_dirty = self.data_type == "TEXT" && self.content != self.initial_content;
        let note_dirty = self.note != self.initial_note;
        let group_dirty = self.group_id != self.initial_group_id;
        content_dirty || note_dirty || group_dirty
    }
}

/// 分组栏内联管理模式（留在主弹窗内，避免系统模态对话框抢焦点触发自动隐藏）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupInlineMode {
    Create {
        name: String,
        error: Option<String>,
        pending_focus: bool,
    },
    Rename {
        id: i64,
        name: String,
        error: Option<String>,
        pending_focus: bool,
    },
    DeleteConfirm {
        id: i64,
        name: String,
    },
}

/// 应用内编辑浮层上的按钮操作（绘制结束后统一处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorOverlayAction {
    Save,
    SaveAndCopy,
    Cancel,
    ConfirmDiscard,
    ContinueEditing,
}

/// 一条短暂提示（普通提示 4 秒消失，删除撤销提示 5 秒消失）。
struct Notice {
    text: String,
    kind: NoticeKind,
    until: Instant,
    action: Option<NoticeAction>,
}

/// 文本/文件悬停预览的异步加载状态。
enum HoverTextState {
    Loading,
    Ready(TextPreviewContent),
    Failed,
}

/// 待提交的延迟删除记录：5 秒窗口内保留原条目与索引，期间不触碰数据库与磁盘文件。
#[derive(Debug, Clone)]
struct PendingDelete {
    entry: HistoryEntrySummary,
    index: usize,
    until: Instant,
}

/// 内联清空确认条的交互结果（便于无头 egui 单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearConfirmAction {
    Confirm,
    Cancel,
}

/// 更新横幅上可触发的动作（绘制阶段只记录，绘制结束后统一处理以避开借用冲突）。
enum UpdateBannerAction {
    Download(UpdateInfo),
    Dismiss(String),
    ResetIdle,
    RetryCheck,
    OpenReleasePage(String),
    Install {
        installer: PathBuf,
        version: String,
        expected_sha256: Option<String>,
    },
}

/// 分级批量清空的界面档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ClearTier {
    #[default]
    NonFavorites,
    OlderThanDays,
    AllIncludingFavorites,
}

/// “按天数清空”提供的常用时间窗口（天）。
const CLEAR_AGE_PRESETS: [i64; 4] = [7, 14, 30, 90];

impl ClearTier {
    const ALL: [ClearTier; 3] = [
        ClearTier::NonFavorites,
        ClearTier::OlderThanDays,
        ClearTier::AllIncludingFavorites,
    ];

    fn label(self) -> &'static str {
        match self {
            ClearTier::NonFavorites => "清空非收藏",
            ClearTier::OlderThanDays => "按天数清空",
            ClearTier::AllIncludingFavorites => "全部（含收藏）",
        }
    }

    fn to_clear_mode(self, age_days: i64) -> ClearMode {
        match self {
            ClearTier::NonFavorites => ClearMode::NonFavorites,
            ClearTier::OlderThanDays => ClearMode::OlderThanDays {
                days: age_days.max(1),
                protect_favorites: true,
            },
            ClearTier::AllIncludingFavorites => ClearMode::AllIncludingFavorites,
        }
    }

    fn confirm_message(self, age_days: i64) -> String {
        match self {
            ClearTier::NonFavorites => {
                "将删除所有非收藏记录及关联图片，收藏条目将被保留。".to_owned()
            }
            ClearTier::OlderThanDays => {
                format!("将删除超过 {age_days} 天的非收藏记录及关联图片，收藏条目将被保留。")
            }
            ClearTier::AllIncludingFavorites => {
                "危险操作：将永久删除全部历史记录（包括收藏条目）及所有关联图片，无法撤销！"
                    .to_owned()
            }
        }
    }

    fn confirm_button_label(self) -> &'static str {
        match self {
            ClearTier::AllIncludingFavorites => "确认清空全部（含收藏）",
            ClearTier::NonFavorites | ClearTier::OlderThanDays => "确认清空",
        }
    }
}

/// 设置面板中的可编辑保留策略表单（保存前做严格数值校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RetentionForm {
    max_entries: String,
    max_age_days: String,
    max_image_storage_mb: String,
    protect_favorites: bool,
    validation_error: Option<String>,
}

impl RetentionForm {
    fn from_policy(policy: RetentionPolicy) -> Self {
        Self {
            max_entries: policy.max_entries.to_string(),
            max_age_days: policy.max_age_days.max(0).to_string(),
            max_image_storage_mb: policy.max_image_storage_mb.to_string(),
            protect_favorites: policy.protect_favorites,
            validation_error: None,
        }
    }

    fn validate(&self) -> Result<RetentionPolicy, String> {
        RetentionPolicy::parse_inputs(
            &self.max_entries,
            &self.max_age_days,
            &self.max_image_storage_mb,
            self.protect_favorites,
        )
    }

    fn is_dirty(&self, policy: RetentionPolicy) -> bool {
        let baseline = Self::from_policy(policy);
        self.max_entries != baseline.max_entries
            || self.max_age_days != baseline.max_age_days
            || self.max_image_storage_mb != baseline.max_image_storage_mb
            || self.protect_favorites != baseline.protect_favorites
    }
}

/// GUI 应用状态。
pub struct PyClipApp {
    db_path: Option<PathBuf>,
    session: Option<DbSession>,
    thumbnails: Option<ThumbnailCache>,
    /// 悬停放大预览的纹理缓存（后台解码原图并缩放）。
    preview: Option<PreviewCache>,
    /// 悬停预览状态机：停留超过延迟才展开，离开卡片立即收起。
    hover_preview: HoverState,
    /// 当前活跃悬停文本/文件条目的按需加载与格式化缓存。
    text_preview_cache: Option<(i64, HoverTextState)>,
    /// 后台图片/文件剪贴板回贴工作线程（单通道 latest-wins）。
    restore_worker: Option<RestoreWorker>,
    /// 回贴代次：每次新的回贴请求、隐藏窗口或关闭会话递增，用于丢弃过期异步结果。
    restore_generation: Arc<AtomicU64>,
    db_open_error: Option<String>,
    list: ListState,
    /// 自定义分组列表（按 `sort_order ASC, id ASC` 排序）。
    groups: Vec<ClipGroup>,
    /// 分组栏内联创建/重命名/删除确认状态。
    group_inline_mode: Option<GroupInlineMode>,
    /// 后台正在执行分组创建/重命名/删除，防止重复提交。
    group_busy: bool,
    /// 搜索框实时文本；防抖后才写入 `list.query`。
    query: String,
    debounce: QueryDebounce,
    ime_composing: bool,
    ime_commit_frame: bool,
    auto_hide: bool,
    theme: ThemeMode,
    font_warning: Option<String>,
    /// 等待窗口真正获得焦点后再聚焦搜索框。
    pending_focus: bool,
    was_focused: bool,
    was_visible: bool,
    /// 窗口确实经历过隐藏后，才在下一次重新显示并聚焦时重置列表状态。
    pending_shown_reset: bool,
    /// 至少获得过一次焦点后才允许区分首次显示与重新显示。
    ever_focused: bool,
    /// 在此之前不允许失焦自动隐藏（程序化显示后的抑制期）。
    suppress_auto_hide_until: Option<Instant>,
    /// 原生 OLE `DoDragDrop` 进行期间抑制自动隐藏与悬停预览；结束后必重置为 `false`。
    drag_active: bool,
    /// 当前鼠标按下会话中已触发过拖拽的按压起点，避免同一次拖拽重复发起。
    drag_attempted_origin: Option<egui::Pos2>,
    /// 启动后等待一次“补隐藏”：eframe 会在首帧渲染后强制显示窗口，
    /// 这里等它真正可见后再隐藏，确保开机自启时只驻留托盘。
    startup_hide_pending: bool,
    window_configured: bool,
    flags_reapplied: bool,
    scroll_to_top: bool,
    /// 键盘移动选中行后，下一帧将选中行滚入可视区域。
    scroll_to_selected: bool,
    /// 上一帧历史列表的垂直滚动偏移。
    list_scroll_offset: f32,
    /// 上一帧历史列表可视区域可容纳的行数（用于 PageUp/PageDown 步长）。
    list_visible_rows: usize,
    /// 搜索框的 egui 控件 id，用于判断焦点状态。
    search_id: Option<egui::Id>,
    notice: Option<Notice>,
    /// 内联批量清空确认条是否展开（留在主窗口内，避免失焦自动隐藏）。
    clear_confirm_open: bool,
    /// 托盘“Clear History”触发显示窗口时，跨过首帧焦点切换保留确认条展开。
    pending_clear_confirm: bool,
    /// 当前选中的分级批量清空档位。
    clear_tier: ClearTier,
    /// “按天数清空”档位选中的天数。
    clear_age_days: i64,
    /// “全部（含收藏）”档位是否已进入二次确认步骤。
    clear_confirm_all_armed: bool,
    /// 后台正在执行批量清空，防止重复提交。
    clearing_history: bool,
    /// 应用内条目编辑浮层状态（打开时阻止列表快捷键与失焦隐藏）。
    editor: Option<ClipEditorState>,
    /// 内联保留策略与存储设置页是否展开（留在主窗口内，避免失焦自动隐藏）。
    settings_open: bool,
    /// 托盘“Settings...”触发显示窗口时，跨过首帧焦点切换保留设置页展开。
    pending_settings_open: bool,
    /// 设置页中的批量清空卡片是否展开。
    settings_clear_expanded: bool,
    /// 后台正在保存保留策略并执行清理。
    saving_retention: bool,
    /// 最近一次从数据库加载/保存的保留策略。
    retention_policy: RetentionPolicy,
    /// 设置页中的编辑表单状态。
    retention_form: RetentionForm,
    /// 最近一次从数据库与图片目录汇总的实时统计。
    storage_stats: Option<StorageStats>,
    /// 是否正在录制新的全局快捷键（期间暂停所有普通快捷键）。
    recording_hotkey: bool,
    /// 快捷键录制或重绑失败时的内联错误提示。
    hotkey_error: Option<String>,
    /// 快捷键重绑成功后的内联确认提示。
    hotkey_status: Option<String>,
    /// 最近一次读取的开机自启生效状态（计划任务 + 用户注册表项）。
    autostart_state: system::AutostartState,
    /// 开机自启状态读取/写入失败时的内联错误提示。
    autostart_error: Option<String>,
    /// 当前生效的隐私配置（隐私格式过滤 + 按应用排除列表）。
    privacy_config: PrivacyConfig,
    /// 隐私配置保存失败时的内联错误提示。
    privacy_error: Option<String>,
    /// 隐私设置中待添加的排除规则输入框内容。
    privacy_new_pattern: String,
    /// 隐私设置“恢复默认”是否处于二次确认态。
    privacy_reset_confirm: bool,
    pending_delete: Option<PendingDelete>,
    /// 托盘、全局快捷键与单实例集成。
    system: Option<system::SystemIntegration>,
    /// 应用内自动更新状态与后台调度。
    updater: Updater,
    /// 是否处于暂停剪贴板捕获状态（由托盘菜单或窗口横幅切换）。
    capture_paused: bool,
    shutdown_done: bool,
    startup_frame_logged: bool,
    startup_paint_logged: bool,
    startup_visible_logged: bool,
    #[cfg(test)]
    dispatched_row_actions: Vec<RowAction>,
}

impl PyClipApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        no_auto_hide: bool,
        db_path: Option<PathBuf>,
    ) -> Self {
        let font = fonts::install(&cc.egui_ctx);
        let theme = theme::read_system_theme_mode();
        cc.egui_ctx.set_theme(theme.egui_theme());
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
            style.spacing.button_padding = Vec2::new(10.0, 4.0);
        });

        match &font.loaded {
            Some(path) => println!("[font] 已加载中文字体: {path}"),
            None => {
                if let Some(warning) = &font.warning {
                    eprintln!("[font] {warning}");
                }
            }
        }
        println!("[theme] 系统主题: {}", theme::theme_mode_name(theme));

        let system = system::SystemIntegration::install(&cc.egui_ctx, None);
        let initial_hotkey_error = system.hotkey_error().map(str::to_owned);

        let mut app = Self {
            db_path,
            session: None,
            thumbnails: None,
            preview: None,
            hover_preview: HoverState::default(),
            text_preview_cache: None,
            restore_worker: None,
            restore_generation: Arc::new(AtomicU64::new(0)),
            db_open_error: None,
            list: ListState::new(),
            groups: Vec::new(),
            group_inline_mode: None,
            group_busy: false,
            query: String::new(),
            debounce: QueryDebounce::new(DEFAULT_DEBOUNCE),
            ime_composing: false,
            ime_commit_frame: false,
            auto_hide: !no_auto_hide,
            theme,
            font_warning: font.warning,
            pending_focus: true,
            was_focused: false,
            was_visible: false,
            pending_shown_reset: false,
            ever_focused: false,
            suppress_auto_hide_until: None,
            drag_active: false,
            drag_attempted_origin: None,
            startup_hide_pending: true,
            window_configured: false,
            flags_reapplied: false,
            scroll_to_top: true,
            scroll_to_selected: false,
            list_scroll_offset: 0.0,
            list_visible_rows: 8,
            search_id: None,
            notice: None,
            clear_confirm_open: false,
            pending_clear_confirm: false,
            clear_tier: ClearTier::NonFavorites,
            clear_age_days: 30,
            clear_confirm_all_armed: false,
            clearing_history: false,
            editor: None,
            settings_open: false,
            pending_settings_open: false,
            settings_clear_expanded: false,
            saving_retention: false,
            retention_policy: RetentionPolicy::default(),
            retention_form: RetentionForm::from_policy(RetentionPolicy::default()),
            storage_stats: None,
            recording_hotkey: false,
            hotkey_error: initial_hotkey_error,
            hotkey_status: None,
            autostart_state: system::AutostartState::default(),
            autostart_error: None,
            privacy_config: PrivacyConfig::default(),
            privacy_error: None,
            privacy_new_pattern: String::new(),
            privacy_reset_confirm: false,
            pending_delete: None,
            system: Some(system),
            updater: {
                let updater = Updater::new();
                updater.start_scheduler(cc.egui_ctx.clone());
                updater
            },
            capture_paused: false,
            shutdown_done: false,
            startup_frame_logged: false,
            startup_paint_logged: false,
            startup_visible_logged: false,
            #[cfg(test)]
            dispatched_row_actions: Vec::new(),
        };
        app.try_open_db(&cc.egui_ctx);
        // 启动时校验用户 Run 自启项：便携版 exe 被移动后自动同步路径。
        match std::env::current_exe() {
            Ok(exe_path) => match system::reconcile_autostart(&exe_path) {
                Ok(true) => println!(
                    "[autostart] 已更新开机自启路径为 {}",
                    system::format_autostart_command(&exe_path)
                ),
                Ok(false) => {}
                Err(err) => eprintln!("[autostart] 启动校验开机自启失败: {err}"),
            },
            Err(err) => eprintln!("[autostart] 无法确定当前程序路径: {err}"),
        }
        app.refresh_autostart_state();
        app
    }

    fn bump_restore_generation(&self) -> u64 {
        self.restore_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn current_restore_generation(&self) -> u64 {
        self.restore_generation.load(Ordering::Acquire)
    }

    /// 打开（或重新打开）数据库并启动后台会话。
    fn try_open_db(&mut self, ctx: &egui::Context) {
        // 先提交旧会话中尚未落盘的延迟删除，再释放旧会话。
        self.commit_pending_delete(false);
        self.bump_restore_generation();
        // 先释放旧会话（停止监听与查询线程），再重新打开。
        self.restore_worker = None;
        self.session = None;
        self.thumbnails = None;
        self.preview = None;
        self.hover_preview = HoverState::default();
        self.text_preview_cache = None;
        self.editor = None;
        self.db_open_error = None;

        let Some(path) = self.db_path.clone() else {
            let message = "无法确定默认数据库路径（找不到用户主目录）".to_owned();
            eprintln!("[db] {message}");
            self.db_open_error = Some(message);
            return;
        };

        match DbSession::open(&path, ctx) {
            Ok(session) => {
                println!("[db] 已打开数据库: {}", path.display());
                self.thumbnails = Some(ThumbnailCache::new(
                    session.image_store().clone(),
                    ctx.clone(),
                ));
                self.preview = Some(PreviewCache::new(
                    session.image_store().clone(),
                    ctx.clone(),
                ));
                self.restore_worker = Some(RestoreWorker::new(
                    session.image_store().clone(),
                    session.db_handle(),
                    Arc::clone(&self.restore_generation),
                    ctx.clone(),
                ));
                session.set_paused(self.capture_paused);
                self.privacy_config = session.privacy_config().clone();
                self.privacy_error = None;
                self.session = Some(session);
                self.list = ListState::new();
                self.groups.clear();
                self.group_inline_mode = None;
                self.group_busy = false;
                self.query.clear();
                self.debounce.reset();
                self.reload_first(true);
                self.request_groups();
                self.request_retention_state();
                self.restore_saved_hotkey();
            }
            Err(err) => {
                eprintln!("[db] 打开数据库失败 {}: {err}", path.display());
                self.db_open_error = Some(format!("无法打开数据库\n{}\n{err}", path.display()));
            }
        }
    }

    /// 重置分页并查询第一页（使用已生效的筛选与搜索词）。
    fn reload_first(&mut self, clear_entries: bool) {
        // 切换筛选、搜索或重新加载前先提交待删除项，确保新查询结果不包含该条目。
        self.commit_pending_delete(false);
        if clear_entries {
            self.list.entries.clear();
        }
        // 列表内容即将整体更换，悬停预览的旧状态不再有效。
        self.hover_preview = HoverState::default();
        self.text_preview_cache = None;
        let (generation, filter, query) = self.list.begin_first();
        self.scroll_to_top = true;

        let Some(session) = self.session.as_ref() else {
            self.list
                .fail_first(generation, "数据库尚未打开".to_owned());
            return;
        };
        let result = session.send(DbRequest::LoadFirst {
            generation,
            filter,
            query,
        });
        if let Err(err) = result {
            self.list.fail_first(generation, err);
        } else {
            println!(
                "[list] 查询第一页: 筛选={:?} 搜索={:?} generation={generation}",
                self.list.filter, self.list.query
            );
        }
    }

    /// 加载下一页。
    fn load_more(&mut self) {
        let Some((generation, filter, query, offset)) = self.list.begin_more() else {
            return;
        };
        let Some(session) = self.session.as_ref() else {
            self.list.fail_more(generation, "数据库尚未打开".to_owned());
            return;
        };
        let result = session.send(DbRequest::LoadMore {
            generation,
            filter,
            query,
            offset,
        });
        if let Err(err) = result {
            self.list.fail_more(generation, err);
        } else {
            println!("[list] 加载更多: offset={offset} generation={generation}");
        }
    }

    /// 排空后台事件。
    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut events = Vec::new();
        if let Some(session) = self.session.as_ref() {
            while let Some(event) = session.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.handle_event(ctx, event);
        }
    }

    fn handle_event(&mut self, ctx: &egui::Context, event: AppEvent) {
        match event {
            AppEvent::FirstPage { generation, result } => match result {
                Ok(entries) => {
                    let count = entries.len();
                    if self.list.apply_first(generation, entries) {
                        self.filter_pending_delete_from_list();
                        println!(
                            "[list] 首屏返回 {count} 条（has_more={}，generation={generation}）",
                            self.list.has_more
                        );
                        self.maybe_request_fuzzy(generation, count);
                    }
                }
                Err(message) => self.list.fail_first(generation, message),
            },
            AppEvent::FuzzyResults { generation, result } => match result {
                Ok(entries) => {
                    if generation != self.list.generation {
                        println!("[search] 丢弃过期的模糊响应（generation={generation}）");
                        return;
                    }
                    let count = entries.len();
                    if self.list.merge_fuzzy(generation, entries) {
                        self.filter_pending_delete_from_list();
                        println!(
                            "[search] 模糊兜底并入 {count} 条（共 {} 条，generation={generation}）",
                            self.list.entries.len()
                        );
                    }
                }
                // 模糊兜底失败不得影响已经展示的 SQL 结果。
                Err(message) => eprintln!("[search] 模糊兜底失败（已忽略）: {message}"),
            },
            AppEvent::MorePage {
                generation,
                offset,
                result,
            } => match result {
                Ok(entries) => {
                    let count = entries.len();
                    if self.list.apply_more(generation, offset, entries) {
                        self.filter_pending_delete_from_list();
                        println!(
                            "[list] 追加 {count} 条（共 {} 条，has_more={}，generation={generation}）",
                            self.list.entries.len(),
                            self.list.has_more
                        );
                    }
                }
                Err(message) => self.list.fail_more(generation, message),
            },
            AppEvent::FavoriteToggled { id, result } => match result {
                Ok(value) => self.list.set_favorite(id, value),
                Err(message) => {
                    self.set_notice(format!("收藏操作失败：{message}"));
                    self.reload_first(false);
                }
            },
            AppEvent::Deleted { id, result } => match result {
                Ok(()) => self.list.remove_entry(id),
                Err(message) => {
                    self.set_notice(format!("删除失败：{message}"));
                    self.reload_first(false);
                }
            },
            AppEvent::EntryUpdated {
                id,
                copy_after_save,
                result,
            } => match result {
                Ok(entry) => {
                    if self.editor.as_ref().is_some_and(|e| e.entry_id == id) {
                        self.editor = None;
                    }
                    self.list.update_entry(entry);
                    self.invalidate_entry_caches(id);
                    if !copy_after_save {
                        self.set_info_notice("已保存修改");
                    }
                    if copy_after_save {
                        self.copy_entry_to_clipboard(ctx, id, false, false);
                    }
                }
                Err(message) => {
                    if let Some(editor) = self.editor.as_mut().filter(|e| e.entry_id == id) {
                        editor.saving = false;
                        editor.validation_error = Some(message);
                    } else {
                        self.set_notice(format!("保存失败：{message}"));
                    }
                }
            },
            AppEvent::RetentionStateLoaded { result } => match result {
                Ok((policy, stats)) => {
                    self.retention_policy = policy;
                    if !self.settings_open {
                        self.retention_form = RetentionForm::from_policy(policy);
                    }
                    self.storage_stats = Some(stats);
                }
                Err(message) => {
                    eprintln!("[retention] 读取保留策略与统计失败: {message}");
                }
            },
            AppEvent::RetentionPolicySaved { result } => {
                self.saving_retention = false;
                match result {
                    Ok((policy, report, stats)) => {
                        self.retention_policy = policy;
                        self.retention_form = RetentionForm::from_policy(policy);
                        self.storage_stats = Some(stats);
                        self.reload_first(true);
                        if report.removed > 0 {
                            self.set_info_notice(format!(
                                "保留策略已保存，已自动清理 {} 条记录（含 {} 张图片）",
                                report.removed, report.images_removed
                            ));
                        } else {
                            self.set_info_notice("保留策略已保存并生效");
                        }
                        println!(
                            "[retention] 保留策略已保存：max_entries={} max_age_days={} max_image_storage_mb={} protect_favorites={}，清理 {} 条",
                            policy.max_entries,
                            policy.max_age_days,
                            policy.max_image_storage_mb,
                            policy.protect_favorites,
                            report.removed
                        );
                    }
                    Err(message) => {
                        self.set_notice(format!("保存保留策略失败：{message}"));
                    }
                }
            }
            AppEvent::BulkCleared { mode, result } => {
                self.clearing_history = false;
                match result {
                    Ok((removed, stats)) => {
                        self.storage_stats = Some(stats);
                        self.reload_first(true);
                        let summary = match mode {
                            ClearMode::NonFavorites => {
                                if removed > 0 {
                                    format!("已清空 {removed} 条非收藏记录（收藏已保留）")
                                } else {
                                    "没有可清空的非收藏记录（收藏已保留）".to_owned()
                                }
                            }
                            ClearMode::OlderThanDays { days, .. } => {
                                if removed > 0 {
                                    format!("已清空 {removed} 条超过 {days} 天的记录（收藏已保留）")
                                } else {
                                    format!("没有超过 {days} 天的可清空记录（收藏已保留）")
                                }
                            }
                            ClearMode::AllIncludingFavorites => {
                                if removed > 0 {
                                    format!("已清空全部 {removed} 条历史记录（含收藏）")
                                } else {
                                    "历史记录已为空".to_owned()
                                }
                            }
                        };
                        self.set_info_notice(summary);
                        println!("[clear] 分级批量清空完成（{mode:?}）：删除 {removed} 条");
                    }
                    Err(message) => {
                        self.set_notice(format!("清空历史失败：{message}"));
                        self.reload_first(false);
                    }
                }
            }
            AppEvent::HoverContentLoaded { id, result } => {
                if matches!(
                    &self.text_preview_cache,
                    Some((cached_id, HoverTextState::Loading)) if *cached_id == id
                ) {
                    let is_files = self
                        .list
                        .entries
                        .iter()
                        .find(|entry| entry.id == id)
                        .is_some_and(|entry| entry.data_type == "FILES");
                    match result {
                        Ok(Some(raw)) if !raw.is_empty() => {
                            let formatted = if is_files {
                                format_files_preview(
                                    &raw,
                                    TEXT_PREVIEW_MAX_CHARS,
                                    TEXT_PREVIEW_MAX_LINES,
                                )
                            } else {
                                format_text_preview(
                                    &raw,
                                    TEXT_PREVIEW_MAX_CHARS,
                                    TEXT_PREVIEW_MAX_LINES,
                                )
                            };
                            self.text_preview_cache = Some((id, HoverTextState::Ready(formatted)));
                        }
                        _ => {
                            self.text_preview_cache = Some((id, HoverTextState::Failed));
                        }
                    }
                }
            }
            AppEvent::GroupsLoaded { result } => match result {
                Ok(groups) => {
                    self.groups = groups;
                    if let Some(active_id) = self.list.filter.group_id() {
                        if !self.groups.iter().any(|group| group.id == active_id) {
                            self.list.filter = Filter::All;
                            self.reload_first(false);
                        }
                    }
                }
                Err(message) => {
                    eprintln!("[group] 加载自定义分组失败: {message}");
                }
            },
            AppEvent::GroupCreated { result } => {
                self.group_busy = false;
                match result {
                    Ok(group) => {
                        let name = group.name.clone();
                        self.groups.push(group);
                        self.group_inline_mode = None;
                        self.set_info_notice(format!("已创建分组「{name}」"));
                    }
                    Err(message) => {
                        if let Some(GroupInlineMode::Create { error, .. }) =
                            self.group_inline_mode.as_mut()
                        {
                            *error = Some(message);
                        } else {
                            self.set_notice(format!("创建分组失败：{message}"));
                        }
                    }
                }
            }
            AppEvent::GroupRenamed { id, result } => {
                self.group_busy = false;
                match result {
                    Ok(group) => {
                        let name = group.name.clone();
                        if let Some(slot) = self.groups.iter_mut().find(|g| g.id == id) {
                            *slot = group;
                        }
                        self.group_inline_mode = None;
                        self.set_info_notice(format!("分组已重命名为「{name}」"));
                    }
                    Err(message) => {
                        if let Some(GroupInlineMode::Rename {
                            id: target_id,
                            error,
                            ..
                        }) = self.group_inline_mode.as_mut()
                            && *target_id == id
                        {
                            *error = Some(message);
                        } else {
                            self.set_notice(format!("重命名分组失败：{message}"));
                        }
                    }
                }
            }
            AppEvent::GroupDeleted { id, result } => {
                self.group_busy = false;
                match result {
                    Ok(()) => {
                        self.groups.retain(|group| group.id != id);
                        self.group_inline_mode = None;
                        let was_active = self.list.clear_group(id);
                        if was_active {
                            self.reload_first(true);
                        }
                        self.set_info_notice("已删除分组（组内条目已保留）");
                    }
                    Err(message) => {
                        self.group_inline_mode = None;
                        self.set_notice(format!("删除分组失败：{message}"));
                    }
                }
            }
            AppEvent::EntryGroupUpdated { id, result } => match result {
                Ok(summary) => {
                    self.list.set_entry_group(id, summary.group_id);
                }
                Err(message) => {
                    self.set_notice(format!("更新分组失败：{message}"));
                    self.reload_first(false);
                }
            },
            AppEvent::Captured(event) => {
                let (id, kind) = match &event {
                    CaptureEvent::Text(capture) => (capture.id, "文本"),
                    CaptureEvent::Image(capture) => (capture.id, "图片"),
                    CaptureEvent::Files(capture) => (capture.id, "文件"),
                };
                if self.list.on_capture(&event) {
                    println!("[list] 捕获{kind} #{id} 已增量插入列表");
                } else {
                    println!("[list] 捕获{kind} #{id} 不匹配当前筛选/搜索，忽略");
                }
            }
        }
    }

    /// 首屏 SQL 结果过少时提交一次模糊兜底请求（仅第一页）。
    fn maybe_request_fuzzy(&mut self, generation: u64, sql_count: usize) {
        if !should_trigger_fuzzy(self.list.filter, &self.list.query, sql_count) {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let request = DbRequest::FuzzyFallback {
            generation,
            filter: self.list.filter.history_filter(),
            query: self.list.query.clone(),
        };
        match session.send(request) {
            Ok(()) => println!(
                "[search] 触发模糊兜底: {:?}（SQL {sql_count} 条，generation={generation}）",
                self.list.query
            ),
            Err(err) => eprintln!("[search] 模糊兜底请求失败（已忽略）: {err}"),
        }
    }

    /// 清空搜索词并立即重新加载当前筛选下的第一页（跳过防抖并保持搜索框聚焦）。
    fn clear_search(&mut self) {
        self.query.clear();
        self.list.query.clear();
        self.debounce.reset();
        self.pending_focus = true;
        self.reload_first(false);
    }

    /// 窗口重新获得焦点：重置搜索/筛选并刷新第一页。
    ///
    /// egui 0.38 没有独立的“窗口已显示”事件，用焦点 false→true 近似；
    /// Step 7 接入托盘/快捷键后，真实的重新唤起也会触发同一逻辑。
    fn on_window_shown(&mut self) {
        self.query.clear();
        self.debounce.reset();
        self.list.filter = Filter::All;
        self.list.query.clear();
        self.list.reset_selection();
        self.scroll_to_top = true;
        self.scroll_to_selected = false;
        self.pending_focus = true;
        self.notice = None;
        self.editor = None;
        self.group_inline_mode = None;
        self.clear_confirm_open = std::mem::take(&mut self.pending_clear_confirm);
        self.clear_confirm_all_armed = false;
        self.settings_open = std::mem::take(&mut self.pending_settings_open);
        self.settings_clear_expanded = false;
        self.privacy_reset_confirm = false;
        self.recording_hotkey = false;
        if self.settings_open {
            self.retention_form = RetentionForm::from_policy(self.retention_policy);
            self.refresh_autostart_state();
            self.request_retention_state();
        }
        self.reload_first(false);
        println!("[list] 窗口重新显示：已重置搜索/筛选并刷新第一页");
    }

    /// 使指定条目的文本悬停预览缓存失效（条目就地编辑后调用）。
    fn invalidate_entry_caches(&mut self, id: i64) {
        if self
            .text_preview_cache
            .as_ref()
            .is_some_and(|(cached_id, _)| *cached_id == id)
        {
            self.text_preview_cache = None;
        }
    }

    /// 打开应用内编辑浮层；非文本条目固定聚焦备注输入框。
    fn open_editor(&mut self, id: i64, requested_focus: EditorFocusTarget) {
        let Some(entry) = self
            .list
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
        else {
            return;
        };
        let is_text = entry.data_type == "TEXT";
        let content = if is_text {
            match self.session.as_ref() {
                Some(session) => match session.get_entry_content(entry.id) {
                    Ok(Some(full)) => full,
                    Ok(None) => entry.preview.clone().unwrap_or_default(),
                    Err(err) => {
                        self.set_notice(format!("读取条目正文失败：{err}"));
                        return;
                    }
                },
                None => entry.preview.clone().unwrap_or_default(),
            }
        } else {
            String::new()
        };
        let focus = if is_text {
            requested_focus
        } else {
            EditorFocusTarget::Note
        };
        let is_image = entry.data_type == "IMAGE";
        let is_files = entry.data_type == "FILES";
        let thumbnail_path = is_image.then(|| entry.thumbnail_path.clone()).flatten();
        let files_summary = is_files.then(|| files_row_summary(&entry));
        let note = entry.note.unwrap_or_default();
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.hover_preview = HoverState::default();
        self.editor = Some(ClipEditorState {
            entry_id: entry.id,
            data_type: entry.data_type,
            initial_content: content.clone(),
            initial_note: note.clone(),
            initial_group_id: entry.group_id,
            content,
            note,
            group_id: entry.group_id,
            confirm_discard: false,
            thumbnail_path,
            files_summary,
            validation_error: None,
            saving: false,
            pending_focus: Some(focus),
        });
    }

    /// 请求关闭编辑浮层：未修改直接关闭，有未保存修改时展示内联放弃确认。
    fn request_editor_close(&mut self) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if editor.saving {
            return;
        }
        if editor.is_dirty() {
            editor.confirm_discard = true;
        } else {
            self.editor = None;
        }
    }

    /// 校验并提交编辑器更改到后台数据库线程。
    fn submit_editor_save(&mut self, copy_after_save: bool) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if editor.saving {
            return;
        }
        let is_text = editor.data_type == "TEXT";
        if is_text && editor.content.trim().is_empty() {
            editor.validation_error = Some("文本内容不能为空".to_owned());
            return;
        }
        let id = editor.entry_id;
        let content = is_text.then(|| editor.content.clone());
        let trimmed_note = editor.note.trim();
        let note = (!trimmed_note.is_empty()).then(|| trimmed_note.to_owned());
        let group_changed = editor.group_id != editor.initial_group_id;
        let target_group_id = editor.group_id;
        editor.validation_error = None;
        editor.saving = true;

        let result = match self.session.as_ref() {
            Some(session) => {
                let group_res = if group_changed {
                    session.send(DbRequest::SetEntryGroup {
                        id,
                        group_id: target_group_id,
                    })
                } else {
                    Ok(())
                };
                group_res.and_then(|()| {
                    session.send(DbRequest::UpdateEntry {
                        id,
                        content,
                        note,
                        copy_after_save,
                    })
                })
            }
            None => Err("数据库尚未打开".to_owned()),
        };
        if let Err(err) = result {
            if let Some(editor) = self.editor.as_mut() {
                editor.saving = false;
                editor.validation_error = Some(format!("保存失败：{err}"));
            }
        }
    }

    /// 异步请求最新的自定义分组列表。
    fn request_groups(&self) {
        if let Some(session) = self.session.as_ref() {
            let _ = session.send(DbRequest::LoadGroups);
        }
    }

    /// 打开内联新建分组输入框。
    fn open_create_group_inline(&mut self) {
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.group_inline_mode = Some(GroupInlineMode::Create {
            name: String::new(),
            error: None,
            pending_focus: true,
        });
    }

    /// 打开内联重命名分组输入框。
    fn open_rename_group_inline(&mut self, id: i64, current_name: String) {
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.group_inline_mode = Some(GroupInlineMode::Rename {
            id,
            name: current_name,
            error: None,
            pending_focus: true,
        });
    }

    /// 打开内联删除分组确认条。
    fn open_delete_group_confirm(&mut self, id: i64, name: String) {
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.group_inline_mode = Some(GroupInlineMode::DeleteConfirm { id, name });
    }

    /// 提交内联新建分组请求。
    fn submit_create_group(&mut self) {
        if self.group_busy {
            return;
        }
        let Some(GroupInlineMode::Create { name, error, .. }) = self.group_inline_mode.as_mut()
        else {
            return;
        };
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            *error = Some("分组名称不能为空".to_owned());
            return;
        }
        *error = None;
        self.group_busy = true;
        let result = match self.session.as_ref() {
            Some(session) => session.send(DbRequest::CreateGroup { name: trimmed }),
            None => Err("数据库尚未打开".to_owned()),
        };
        if let Err(err) = result {
            self.group_busy = false;
            if let Some(GroupInlineMode::Create { error, .. }) = self.group_inline_mode.as_mut() {
                *error = Some(err);
            }
        }
    }

    /// 提交内联重命名分组请求。
    fn submit_rename_group(&mut self) {
        if self.group_busy {
            return;
        }
        let Some(GroupInlineMode::Rename {
            id, name, error, ..
        }) = self.group_inline_mode.as_mut()
        else {
            return;
        };
        let target_id = *id;
        let trimmed = name.trim().to_owned();
        if trimmed.is_empty() {
            *error = Some("分组名称不能为空".to_owned());
            return;
        }
        *error = None;
        self.group_busy = true;
        let result = match self.session.as_ref() {
            Some(session) => session.send(DbRequest::RenameGroup {
                id: target_id,
                name: trimmed,
            }),
            None => Err("数据库尚未打开".to_owned()),
        };
        if let Err(err) = result {
            self.group_busy = false;
            if let Some(GroupInlineMode::Rename { error, .. }) = self.group_inline_mode.as_mut() {
                *error = Some(err);
            }
        }
    }

    /// 提交删除分组请求。
    fn submit_delete_group(&mut self, id: i64) {
        if self.group_busy {
            return;
        }
        self.group_busy = true;
        let result = match self.session.as_ref() {
            Some(session) => session.send(DbRequest::DeleteGroup { id }),
            None => Err("数据库尚未打开".to_owned()),
        };
        if let Err(err) = result {
            self.group_busy = false;
            self.group_inline_mode = None;
            self.set_notice(format!("删除分组失败：{err}"));
        }
    }

    /// 当前是否正在内联输入分组名称（创建或重命名）。
    fn is_group_text_input_active(&self) -> bool {
        matches!(
            self.group_inline_mode,
            Some(GroupInlineMode::Create { .. } | GroupInlineMode::Rename { .. })
        )
    }

    /// 异步请求最新的保留策略与存储占用统计。
    fn request_retention_state(&self) {
        if let Some(session) = self.session.as_ref() {
            let _ = session.send(DbRequest::LoadRetentionState);
        }
    }

    /// 打开内联设置页并刷新统计信息；若设置页已打开则保留未保存草稿。
    fn open_settings(&mut self) {
        let was_open = self.settings_open;
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.settings_open = true;
        if !was_open {
            self.retention_form = RetentionForm::from_policy(self.retention_policy);
            self.settings_clear_expanded = false;
            self.privacy_reset_confirm = false;
        }
        self.recording_hotkey = false;
        self.refresh_autostart_state();
        self.request_retention_state();
    }

    /// 关闭内联设置页并返回历史列表；若快捷键仍未注册则保留错误提示。
    fn close_settings(&mut self) {
        self.settings_open = false;
        self.pending_settings_open = false;
        self.settings_clear_expanded = false;
        self.clear_confirm_all_armed = false;
        self.privacy_reset_confirm = false;
        self.retention_form.validation_error = None;
        self.recording_hotkey = false;
        let hotkey_registered = self
            .system
            .as_ref()
            .is_some_and(|system| system.hotkey_registered());
        if hotkey_registered {
            self.hotkey_error = None;
        }
        self.pending_focus = true;
    }

    /// 取消快捷键录制时恢复持久快捷键错误（若当前仍未注册）。
    fn cancel_hotkey_recording(&mut self) {
        self.recording_hotkey = false;
        let persistent_err = self.system.as_ref().and_then(|system| {
            (!system.hotkey_registered())
                .then(|| system.hotkey_error().map(str::to_owned))
                .flatten()
        });
        if persistent_err.is_some() {
            self.hotkey_error = persistent_err;
        }
    }

    /// 从数据库恢复已保存的全局快捷键；环境变量覆盖期间不覆盖当前生效值。
    fn restore_saved_hotkey(&mut self) {
        if self
            .system
            .as_ref()
            .is_none_or(|system| system.hotkey_env_override())
        {
            return;
        }
        let saved = match self.session.as_ref() {
            Some(session) => session.get_app_setting(HOTKEY_SETTING_KEY),
            None => return,
        };
        let saved = match saved {
            Ok(value) => value,
            Err(err) => {
                eprintln!("[settings] 读取已保存快捷键失败: {err}");
                return;
            }
        };
        let Some(saved) = saved.filter(|value| !value.trim().is_empty()) else {
            return;
        };
        let saved = saved.trim().to_owned();
        if self
            .system
            .as_ref()
            .is_some_and(|system| system.hotkey_label() == saved)
        {
            return;
        }
        self.apply_hotkey_change_inner(&saved, true);
    }

    /// 应用新的全局快捷键：先在系统层实时重绑（失败自动回滚），成功后再持久化。
    fn apply_hotkey_change(&mut self, spec: &str) {
        self.apply_hotkey_change_inner(spec, false);
    }

    /// 重绑实现；`quiet` 为真时（启动恢复）不显示成功提示。
    fn apply_hotkey_change_inner(&mut self, spec: &str, quiet: bool) {
        self.recording_hotkey = false;
        self.hotkey_error = None;
        if !quiet {
            self.hotkey_status = None;
        }

        let result = match self.system.as_mut() {
            Some(system) => system.rebind_hotkey(spec),
            None => Err("系统集成尚未初始化".to_owned()),
        };

        match result {
            Ok(bound) => {
                let persisted = match self.session.as_ref() {
                    Some(session) => session.set_app_setting(HOTKEY_SETTING_KEY, Some(&bound)),
                    None => Err("数据库尚未打开".to_owned()),
                };
                let display_bound = system::format_hotkey_display(&bound);
                match persisted {
                    Ok(()) => {
                        if !quiet {
                            self.hotkey_status =
                                Some(format!("快捷键已更新为 {display_bound} 并已保存"));
                        }
                    }
                    Err(err) => {
                        self.hotkey_error =
                            Some(format!("快捷键 {display_bound} 已生效，但保存失败：{err}"));
                    }
                }
            }
            Err(err) => self.hotkey_error = Some(err),
        }
    }

    /// 读取当前开机自启生效状态（计划任务或用户注册表项任一存在即视为开启）。
    fn refresh_autostart_state(&mut self) {
        let exe_path = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                self.autostart_error = Some(format!("无法确定当前程序路径：{err}"));
                return;
            }
        };
        match system::autostart_state(&exe_path) {
            Ok(state) => {
                self.autostart_state = state;
                self.autostart_error = None;
            }
            Err(err) => {
                eprintln!("[autostart] 读取开机自启状态失败: {err}");
                self.autostart_error = Some(err);
            }
        }
    }

    /// 开关开机自启：开启写入用户 Run 项，关闭同时清理 Run 项与安装器计划任务。
    fn set_launch_at_startup(&mut self, enabled: bool) {
        self.autostart_error = None;
        let exe_path = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                let message = format!("无法确定当前程序路径：{err}");
                self.autostart_error = Some(message.clone());
                self.set_notice(message);
                return;
            }
        };

        match system::set_autostart(enabled, &exe_path) {
            Ok(state) => {
                self.autostart_state = state;
                self.set_info_notice(if enabled {
                    "已开启开机自启（登录时静默驻留托盘）"
                } else {
                    "已关闭开机自启"
                });
            }
            Err(err) => {
                eprintln!("[autostart] 更新开机自启失败: {err}");
                self.autostart_error = Some(err.clone());
                self.set_notice(format!("更新开机自启失败：{err}"));
                // 失败后重新读取真实状态，避免复选框显示与系统不一致。
                self.refresh_autostart_state();
            }
        }
    }

    /// 保存隐私配置到数据库并立即热更新监听器。
    fn persist_privacy_config(&mut self) {
        self.privacy_error = None;
        let config = self.privacy_config.clone();
        let result = match self.session.as_mut() {
            Some(session) => session.save_privacy_config(config),
            None => Err("数据库尚未打开".to_owned()),
        };
        match result {
            Ok(()) => self.set_info_notice("隐私设置已保存并即时生效"),
            Err(err) => {
                eprintln!("[privacy] 保存隐私设置失败: {err}");
                self.privacy_error = Some(format!("保存隐私设置失败：{err}"));
            }
        }
    }

    /// 校验设置表单并提交到后台保存与立即清理。
    fn submit_retention_form(&mut self) {
        if self.saving_retention {
            return;
        }
        let policy = match self.retention_form.validate() {
            Ok(policy) => policy,
            Err(message) => {
                self.retention_form.validation_error = Some(message);
                return;
            }
        };
        self.retention_form.validation_error = None;
        self.commit_pending_delete(false);
        let Some(session) = self.session.as_ref() else {
            self.set_notice("数据库尚未打开，无法保存保留策略");
            return;
        };
        self.saving_retention = true;
        if let Err(err) = session.send(DbRequest::SaveRetentionPolicy { policy }) {
            self.saving_retention = false;
            self.set_notice(format!("保存保留策略失败：{err}"));
        }
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            kind: NoticeKind::Error,
            until: Instant::now() + NOTICE_DURATION,
            action: None,
        });
    }

    fn set_info_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            kind: NoticeKind::Info,
            until: Instant::now() + NOTICE_DURATION,
            action: None,
        });
    }

    /// 手动触发一次更新检查（托盘“检查更新”或横幅“重试”）。
    fn spawn_manual_update_check(&mut self, ctx: &egui::Context) {
        if !self.updater.is_enabled() {
            self.set_info_notice("当前会话已禁用自动检查更新");
            return;
        }
        if self.updater.state().is_busy() {
            self.set_info_notice("正在检查或下载更新…");
            return;
        }
        self.updater
            .spawn_check(ctx.clone(), CheckTrigger::Manual, false);
    }

    /// 提交后台分级批量清空请求。
    fn request_bulk_clear(&mut self, mode: ClearMode) {
        if self.clearing_history {
            return;
        }
        // 批量清空前先把待删除项落盘，避免撤销后恢复出已被清空的条目。
        self.commit_pending_delete(false);
        self.clear_confirm_open = false;
        self.pending_clear_confirm = false;
        self.clear_confirm_all_armed = false;
        self.settings_clear_expanded = false;
        let Some(session) = self.session.as_ref() else {
            self.set_notice("数据库尚未打开，无法清空历史");
            return;
        };
        self.clearing_history = true;
        if let Err(err) = session.send(DbRequest::BulkClear { mode }) {
            self.clearing_history = false;
            self.set_notice(format!("清空历史失败：{err}"));
        }
    }

    /// 如果存在待删除项，确保后台加载回来的页面不会重新把它插回可见列表。
    fn filter_pending_delete_from_list(&mut self) {
        if let Some(pending) = &self.pending_delete {
            self.list.remove_entry(pending.entry.id);
        }
    }

    /// 将删除操作挂起 5 秒：立即从列表隐藏并弹出撤销横幅，暂不删库与磁盘文件。
    fn schedule_delete(&mut self, ctx: &egui::Context, id: i64) {
        self.schedule_delete_at(ctx, id, Instant::now());
    }

    fn schedule_delete_at(&mut self, ctx: &egui::Context, id: i64, now: Instant) {
        if self.pending_delete.is_some() {
            self.commit_pending_delete(true);
        }
        let Some((index, entry)) = self.list.remove_entry_with_index(id) else {
            return;
        };
        let label = if entry.data_type == "IMAGE" {
            "已删除图片"
        } else {
            "已删除记录"
        };
        let until = now + UNDO_DELETE_WINDOW;
        self.pending_delete = Some(PendingDelete {
            entry,
            index,
            until,
        });
        self.notice = Some(Notice {
            text: label.to_owned(),
            kind: NoticeKind::Info,
            until,
            action: Some(NoticeAction::UndoDelete),
        });
        ctx.request_repaint_after(next_countdown_repaint(UNDO_DELETE_WINDOW));
    }

    /// 撤销待删除项：恢复到原列表位置（夹紧到当前长度）、重新选中并取消定时提交。
    fn undo_pending_delete(&mut self) {
        let Some(pending) = self.pending_delete.take() else {
            return;
        };
        let id = pending.entry.id;
        self.list.restore_entry(pending.index, pending.entry);
        self.scroll_to_selected = true;
        self.clear_undo_notice();
        println!("[list] 已撤销删除 #{id}");
    }

    /// 提交待删除项到后台数据库线程执行物理删除。
    fn commit_pending_delete(&mut self, reload_on_error: bool) {
        let Some(pending) = self.pending_delete.take() else {
            return;
        };
        self.clear_undo_notice();
        let id = pending.entry.id;
        let result = match self.session.as_ref() {
            Some(session) => session.send(DbRequest::Delete { id }),
            None => Err("数据库尚未打开".to_owned()),
        };
        if let Err(err) = result {
            if self.shutdown_done {
                eprintln!("[list] 退出时提交待删除项 #{id} 失败: {err}");
            } else {
                self.set_notice(format!("删除失败：{err}"));
                if reload_on_error {
                    self.reload_first(false);
                }
            }
        }
    }

    fn clear_undo_notice(&mut self) {
        if matches!(
            &self.notice,
            Some(notice) if notice.action == Some(NoticeAction::UndoDelete)
        ) {
            self.notice = None;
        }
    }

    /// 隐藏窗口前先提交任何待删除项并作废进行中的异步回贴，确保敏感条目不会滞留未删。
    fn hide_window(&mut self, ctx: &egui::Context) {
        self.bump_restore_generation();
        self.commit_pending_delete(false);
        self.pending_shown_reset = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    /// 冷启动测量：记录首帧与窗口可见时的进程启动耗时。
    fn log_startup(&mut self, hwnd: isize) {
        if !self.startup_frame_logged {
            self.startup_frame_logged = true;
            if let Some(ms) = platform::process_age_ms() {
                println!("[startup] 首帧 logic 完成，进程启动后 {ms} ms");
            }
        }
        if !self.startup_visible_logged && platform::is_window_visible(hwnd) {
            self.startup_visible_logged = true;
            if let Some(ms) = platform::process_age_ms() {
                println!("[startup] 窗口已可见，进程启动后 {ms} ms");
            }
        }
    }

    /// 设置剪贴板捕获暂停状态，同步监听线程与托盘状态。
    fn set_capture_paused(&mut self, paused: bool) {
        if self.capture_paused == paused {
            return;
        }
        self.capture_paused = paused;
        if let Some(session) = &self.session {
            session.set_paused(paused);
        }
        if let Some(system) = &self.system {
            system.set_paused(paused);
        }
        println!(
            "[monitor] 剪贴板捕获已{}",
            if paused { "暂停" } else { "恢复" }
        );
    }

    /// 处理托盘、全局快捷键与第二实例事件。
    ///
    /// 返回本帧是否执行了“显示窗口”。调用方用它在同一帧排除自动隐藏，
    /// 否则会紧接着下发 `Visible(false)` 抵消刚发出的显示命令。
    fn poll_system(&mut self, ctx: &egui::Context) -> bool {
        let (
            activation,
            was_visible,
            was_focused,
            shown,
            open_clear_confirm,
            open_settings,
            hid,
            toggle_pause,
            check_updates,
        ) = {
            let Some(system) = self.system.as_ref() else {
                return false;
            };
            let events = system.drain_events();
            if events.is_empty() {
                return false;
            }
            let was_visible = system.is_window_visible();
            let was_focused = ctx.input(|input| input.focused);
            let mut visible = was_visible;
            let mut shown = false;
            let mut open_clear_confirm = false;
            let mut open_settings = false;
            let mut hid = false;
            let mut toggle_pause = false;
            let mut check_updates = false;
            // 录制新快捷键期间忽略全局快捷键事件，避免旧组合键触发窗口隐藏/显示。
            let recording_hotkey = self.recording_hotkey;
            for event in events {
                if recording_hotkey && event == system::SystemEvent::HotkeyPressed {
                    continue;
                }
                match system::plan_action(event, visible) {
                    SystemAction::ShowWindow => {
                        system.show_window(event.label());
                        visible = true;
                        shown = true;
                    }
                    SystemAction::ShowClearConfirm => {
                        system.show_window(event.label());
                        visible = true;
                        shown = true;
                        open_clear_confirm = true;
                        open_settings = false;
                    }
                    SystemAction::ShowSettings => {
                        system.show_window(event.label());
                        visible = true;
                        shown = true;
                        open_settings = true;
                        open_clear_confirm = false;
                    }
                    SystemAction::HideWindow => {
                        system.hide_window(event.label());
                        visible = false;
                        hid = true;
                    }
                    SystemAction::TogglePause => {
                        toggle_pause = !toggle_pause;
                    }
                    SystemAction::ShowCheckUpdates => {
                        system.show_window(event.label());
                        visible = true;
                        shown = true;
                        check_updates = true;
                    }
                    SystemAction::RequestClose => system.request_quit(event.label()),
                }
            }
            (
                system.take_activation(),
                was_visible,
                was_focused,
                shown,
                open_clear_confirm,
                open_settings,
                hid,
                toggle_pause,
                check_updates,
            )
        };

        if toggle_pause {
            self.set_capture_paused(!self.capture_paused);
        }
        if hid {
            self.commit_pending_delete(false);
            self.pending_shown_reset = true;
        }
        if open_settings {
            self.open_settings();
            self.pending_settings_open = true;
        } else if open_clear_confirm {
            self.settings_open = false;
            self.pending_settings_open = false;
            self.clear_confirm_open = true;
            self.pending_clear_confirm = true;
            self.clear_confirm_all_armed = false;
        } else if shown {
            self.pending_clear_confirm = false;
            self.pending_settings_open = false;
        }
        if check_updates {
            self.spawn_manual_update_check(ctx);
        }

        // 窗口本来可见且聚焦时不会产生焦点切换，需要在这里主动重置；
        // 但若编辑器或设置页正处于打开状态，必须保留未保存草稿而不执行销毁性重置。
        // 隐藏 → 显示的焦点切换由 `follow_focus_and_theme` 处理，避免重复刷新。
        if activation && was_visible && was_focused && self.editor.is_none() && !self.settings_open
        {
            self.on_window_shown();
        }
        if shown {
            self.suppress_auto_hide_until = Some(Instant::now() + AUTO_HIDE_SUPPRESS_AFTER_SHOW);
        }
        shown
    }

    /// 按固定顺序执行退出清理（幂等）。
    fn shutdown(&mut self, reason: &str) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        self.bump_restore_generation();
        self.restore_worker = None;
        // 在关闭查询线程前提交待删除项；`CloseSession` 会等待查询线程处理完队列再退出。
        self.commit_pending_delete(false);
        println!("[system] 开始退出清理（{reason}）");
        for step in system::shutdown_plan() {
            match step {
                system::ShutdownStep::StopMonitor => {
                    if let Some(session) = &mut self.session {
                        session.stop_monitor();
                    }
                }
                system::ShutdownStep::CloseSession => {
                    if let Some(session) = &mut self.session {
                        session.close();
                    }
                }
                system::ShutdownStep::CheckpointDb => {
                    if let Some(session) = &mut self.session {
                        session.checkpoint();
                        session.mark_shutdown_done();
                    }
                }
                system::ShutdownStep::UnregisterHotkey => {
                    if let Some(system) = &mut self.system {
                        system.unregister_hotkey();
                    }
                }
                system::ShutdownStep::RemoveTray => {
                    if let Some(system) = &mut self.system {
                        system.remove_tray();
                    }
                }
                system::ShutdownStep::DestroyActivator => {
                    if let Some(system) = &mut self.system {
                        system.destroy_activator();
                    }
                }
            }
        }
        self.session = None;
        self.thumbnails = None;
        self.preview = None;
        self.restore_worker = None;
        println!("[system] 退出清理完成");
    }

    fn expire_notice(&mut self, ctx: &egui::Context) {
        self.expire_notice_at(ctx, Instant::now());
    }

    fn expire_notice_at(&mut self, ctx: &egui::Context, now: Instant) {
        let mut wake_in: Option<Duration> = None;

        if let Some(pending) = &self.pending_delete {
            if now >= pending.until {
                self.commit_pending_delete(true);
            } else {
                let remaining = pending.until.saturating_duration_since(now);
                wake_in = Some(next_countdown_repaint(remaining));
            }
        }

        if let Some(notice) = &self.notice {
            if now >= notice.until {
                self.notice = None;
            } else {
                let remaining = notice.until.saturating_duration_since(now);
                let delay = if notice.action == Some(NoticeAction::UndoDelete) {
                    next_countdown_repaint(remaining)
                } else {
                    remaining
                };
                wake_in = Some(match wake_in {
                    Some(existing) => existing.min(delay),
                    None => delay,
                });
            }
        }

        if let Some(delay) = wake_in {
            ctx.request_repaint_after(delay);
        }
    }

    fn configure_window_once(&mut self, frame: &eframe::Frame) {
        if self.window_configured {
            return;
        }
        let Some(hwnd) = window_hwnd(frame) else {
            return;
        };

        match platform::apply_shell_behavior(hwnd) {
            Ok(diag) => {
                println!(
                    "[window] rect={}x{} at ({}, {}) · 鼠标=({}, {}) · 工作区=({}, {}, {}x{}) · 计算左上角=({}, {}) · DPI={} · ex_style=0x{:08X} · WS_EX_TOPMOST={} · WS_EX_TOOLWINDOW={} · WS_EX_APPWINDOW={} · WS_CAPTION={} · 已移出任务栏={}",
                    diag.rect.2,
                    diag.rect.3,
                    diag.rect.0,
                    diag.rect.1,
                    diag.cursor.0,
                    diag.cursor.1,
                    diag.work_area.0,
                    diag.work_area.1,
                    diag.work_area.2,
                    diag.work_area.3,
                    diag.placed.0,
                    diag.placed.1,
                    diag.dpi,
                    diag.ex_style,
                    diag.has_topmost(),
                    diag.has_toolwindow(),
                    diag.has_appwindow(),
                    diag.has_caption(),
                    diag.taskbar_removed,
                );
                self.window_configured = true;
            }
            Err(err) => eprintln!("[window] 应用原生窗口行为失败: {err}"),
        }
    }

    fn follow_focus_and_theme(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|input| input.focused);
        if focused && !self.was_focused {
            if self.ever_focused && self.pending_shown_reset {
                self.pending_shown_reset = false;
                self.on_window_shown();
            }
            self.ever_focused = true;

            let theme = theme::read_system_theme_mode();
            if theme != self.theme {
                self.theme = theme;
                ctx.set_theme(theme.egui_theme());
                println!("[theme] 跟随系统切换为: {}", theme::theme_mode_name(theme));
            }
        }
        self.was_focused = focused;
    }

    /// 当前是否允许失焦自动隐藏（编辑浮层、设置页、内联分组操作打开或 OLE 拖拽进行中时保持窗口可见）。
    fn can_auto_hide(&self) -> bool {
        self.editor.is_none()
            && !self.settings_open
            && !self.drag_active
            && self.group_inline_mode.is_none()
    }

    /// 当前列表是否尚未反映最新搜索输入（防抖待触发、首屏查询中或搜索框与已生效查询不一致）。
    fn search_results_stale(&self) -> bool {
        self.debounce.has_pending() || self.list.loading_first || self.query != self.list.query
    }

    /// 立即冲刷待触发的搜索输入并重查第一页（用于 Enter / Shift+Enter 跳过 300ms 防抖等待）。
    fn flush_pending_search(&mut self, ime_busy: bool) -> bool {
        if ime_busy {
            return false;
        }
        if self.debounce.flush(ime_busy).is_some() || self.query != self.list.query {
            println!("[search] 回车立即触发查询: {:?}", self.query);
            self.list.query = self.query.clone();
            self.reload_first(true);
            return true;
        }
        false
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        // 录制新快捷键时暂停所有普通快捷键（包括 Esc 隐藏、Ctrl+F 搜索与列表导航）。
        if self.settings_open && self.recording_hotkey {
            if let Some(capture) = capture_recorded_hotkey(ctx) {
                match capture {
                    HotkeyCapture::Cancelled => self.cancel_hotkey_recording(),
                    HotkeyCapture::Captured(spec) => self.apply_hotkey_change(&spec),
                    HotkeyCapture::Invalid(err) => {
                        self.hotkey_error = Some(err);
                        self.hotkey_status = None;
                    }
                }
            }
            return;
        }

        let ime_busy = self.ime_composing || self.ime_commit_frame;
        if self.editor.is_some() {
            // 编辑器打开时屏蔽所有列表导航快捷键（方向键、回车、删除、Ctrl+1..0 等）；
            // IME 组合态下不拦截 Esc 与保存快捷键，交由输入法取消候选或上屏。
            if !ime_busy {
                if ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.request_editor_close();
                } else if ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::S))
                {
                    self.submit_editor_save(false);
                } else if ctx.input_mut(|input| {
                    input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
                }) {
                    self.submit_editor_save(true);
                }
            }
            return;
        }

        let escape_pressed =
            ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if escape_pressed && self.group_inline_mode.is_some() {
            self.group_inline_mode = None;
            return;
        } else if escape_pressed && self.clear_confirm_open {
            self.clear_confirm_open = false;
            self.pending_clear_confirm = false;
            self.clear_confirm_all_armed = false;
            return;
        } else if escape_pressed && self.settings_open {
            self.close_settings();
            return;
        } else if escape_hides_window(self.auto_hide, escape_pressed) {
            // Esc 只在自动隐藏模式下隐藏窗口；`--no-auto-hide` 用于调试/常驻可见，不应被 Esc 关闭。
            self.hide_window(ctx);
            return;
        }

        if self.settings_open {
            // 设置页包含多个数值输入框，期间不拦截列表导航与快捷回贴按键。
            return;
        }
        // Ctrl+N 打开内联新建分组输入框；IME 组合态、快捷键录制与设置页期间不触发。
        if !ime_busy
            && !self.recording_hotkey
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::N))
        {
            self.open_create_group_inline();
            return;
        }
        if self.is_group_text_input_active() {
            // 正在内联输入分组名时，屏蔽列表导航与快捷回贴按键以免误触发。
            return;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
            self.pending_focus = true;
            return;
        }

        let focused_id = ctx.memory(|memory| memory.focused());
        let search_focused = self.search_id.is_some() && focused_id == self.search_id;
        let non_search_focused = focused_id.is_some() && !search_focused;
        let query_empty = self.query.is_empty();

        if let Some(action) = consume_list_keyboard_action(
            ctx,
            ime_busy,
            self.list_visible_rows,
            search_focused,
            non_search_focused,
            query_empty,
        ) {
            match action {
                KeyboardAction::MoveSelection(delta) => {
                    if self.list.move_selection(delta).is_some() {
                        self.scroll_to_selected = true;
                    }
                }
                KeyboardAction::SelectFirst => {
                    if self.list.select_first().is_some() {
                        self.scroll_to_selected = true;
                    }
                }
                KeyboardAction::SelectLast => {
                    if self.list.select_last().is_some() {
                        self.scroll_to_selected = true;
                    }
                }
                KeyboardAction::PasteSelected => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::PasteAuto(id));
                    }
                }
                KeyboardAction::CopySelectedOnly => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::Paste(id));
                    }
                }
                KeyboardAction::PasteSelectedPlainText => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::PastePlainTextAuto(id));
                    }
                }
                KeyboardAction::CopySelectedPlainTextOnly => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::CopyPlainText(id));
                    }
                }
                KeyboardAction::DeleteSelected => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::Delete(id));
                        self.scroll_to_selected = true;
                    }
                }
                KeyboardAction::ToggleFavorite => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.selected_id()
                    {
                        self.handle_row_action(ctx, RowAction::ToggleFavorite(id));
                    }
                }
                KeyboardAction::EditSelected => {
                    if let Some(id) = self.list.selected_id() {
                        self.handle_row_action(ctx, RowAction::Edit(id));
                    }
                }
                KeyboardAction::EditSelectedNote => {
                    if let Some(id) = self.list.selected_id() {
                        self.handle_row_action(ctx, RowAction::EditNote(id));
                    }
                }
                KeyboardAction::PasteSlot(slot) => {
                    if !self.flush_pending_search(ime_busy)
                        && !self.search_results_stale()
                        && let Some(id) = self.list.entry_id_at(slot)
                    {
                        self.list.select_index(slot);
                        self.handle_row_action(ctx, RowAction::PasteAuto(id));
                    }
                }
            }
        }
        if should_undo_delete(
            self.pending_delete.is_some(),
            ctx.egui_wants_keyboard_input(),
            search_focused,
            self.query.is_empty(),
            ime_busy,
        ) && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z))
        {
            self.undo_pending_delete();
        }
    }

    /// 维护 IME 组合状态：Preedit 非空表示组合中，Commit/空 Preedit 表示结束。
    fn track_ime(&mut self, ctx: &egui::Context) {
        let mut preedit_active: Option<bool> = None;
        let mut committed = false;
        ctx.input(|input| {
            for event in &input.events {
                if let egui::Event::Ime(ime) = event {
                    match ime {
                        egui::ImeEvent::Preedit { text, .. } => {
                            preedit_active = Some(!text.is_empty());
                        }
                        egui::ImeEvent::Commit(_) => {
                            preedit_active = Some(false);
                            committed = true;
                        }
                        _ => {}
                    }
                }
            }
        });
        if let Some(active) = preedit_active {
            self.ime_composing = active;
        }
        self.ime_commit_frame = committed;
    }

    /// 轮询防抖：到期且不在 IME 组合中时以最新文本重查第一页。
    fn poll_search(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let ime_busy = self.ime_composing || self.ime_commit_frame;
        if let Some(text) = self.debounce.poll(now, ime_busy) {
            println!("[search] 防抖触发查询: {text:?}");
            self.list.query = text;
            self.reload_first(false);
            return;
        }
        if self.debounce.has_pending() {
            // IME 组合/提交帧会顺延截止时间；这里必须继续安排重绘，
            // 否则最终查询要等到光标闪烁或下一次输入才会触发。
            ctx.request_repaint_after(self.debounce.remaining(now));
        }
    }

    fn handle_row_action(&mut self, ctx: &egui::Context, action: RowAction) {
        #[cfg(test)]
        self.dispatched_row_actions.push(action);
        match action {
            RowAction::Paste(id) => self.copy_entry_to_clipboard(ctx, id, false, false),
            RowAction::PasteAuto(id) => self.copy_entry_to_clipboard(ctx, id, true, false),
            RowAction::CopyPlainText(id) => self.copy_entry_to_clipboard(ctx, id, false, true),
            RowAction::PastePlainTextAuto(id) => self.copy_entry_to_clipboard(ctx, id, true, true),
            RowAction::ToggleFavorite(id) => {
                let Some(current) = self
                    .list
                    .entries
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| entry.is_favorite)
                else {
                    return;
                };
                // 乐观更新，数据库结果回写后以服务端状态为准。
                self.list.set_favorite(id, !current);
                let result = match self.session.as_ref() {
                    Some(session) => session.send(DbRequest::ToggleFavorite { id }),
                    None => Err("数据库尚未打开".to_owned()),
                };
                if let Err(err) = result {
                    self.set_notice(format!("收藏失败：{err}"));
                    self.reload_first(false);
                }
            }
            RowAction::Edit(id) => {
                self.open_editor(id, EditorFocusTarget::Content);
            }
            RowAction::EditNote(id) => {
                self.open_editor(id, EditorFocusTarget::Note);
            }
            RowAction::SetGroup(id, group_id) => {
                // 乐观更新本地列表，后台落盘后由 AppEvent::EntryGroupUpdated 对齐。
                self.list.set_entry_group(id, group_id);
                let result = match self.session.as_ref() {
                    Some(session) => session.send(DbRequest::SetEntryGroup { id, group_id }),
                    None => Err("数据库尚未打开".to_owned()),
                };
                if let Err(err) = result {
                    self.set_notice(format!("更新分组失败：{err}"));
                    self.reload_first(false);
                }
            }
            RowAction::Delete(id) => {
                self.schedule_delete(ctx, id);
            }
            RowAction::StartDrag(id) => {
                self.start_card_drag(ctx, id);
            }
        }
    }

    /// 为指定历史卡片构造 OLE 拖拽负载并在 UI 线程启动原生 `DoDragDrop`。
    ///
    /// 期间通过 `self.drag_active = true` 抑制自动隐藏与悬停预览，退出前必复位，
    /// 避免在 Esc 取消、无效目标释放或错误返回后将自动隐藏卡在关闭状态。
    fn start_card_drag(&mut self, ctx: &egui::Context, id: i64) {
        let Some(entry) = self
            .list
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
        else {
            return;
        };

        let (payload, partial_missing_notice) = match self.prepare_drag_payload(&entry) {
            Ok(ready) => ready,
            Err(err) => {
                self.set_notice(err);
                return;
            }
        };

        // 发起拖拽前立即收起悬停预览并抑制自动隐藏。
        self.hover_preview.update(None, Instant::now());
        self.text_preview_cache = None;
        self.drag_active = true;
        let outcome = drag::start_ole_drag(payload);
        self.drag_active = false;

        match outcome {
            DragOutcome::Dropped => {
                if let Some(info) = partial_missing_notice {
                    self.set_info_notice(info);
                }
                if self.auto_hide {
                    self.hide_window(ctx);
                }
            }
            DragOutcome::Cancelled | DragOutcome::Unsupported => {}
            DragOutcome::Failed(err) => {
                self.set_notice(err);
            }
        }
    }

    /// 按条目类型准备纯字节拖拽负载；返回 `(payload, 可选部分缺失文件提示)`。
    fn prepare_drag_payload(
        &self,
        entry: &HistoryEntrySummary,
    ) -> Result<(DragPayload, Option<String>), String> {
        if entry.data_type == "FILES" {
            let content = match self.session.as_ref() {
                Some(session) => match session.get_entry_content(entry.id)? {
                    Some(content) => content,
                    None => return Err("文件条目不存在，无法拖拽".to_owned()),
                },
                None => entry.first_file_path.clone().unwrap_or_default(),
            };
            let paths = parse_file_paths(&content);
            if paths.is_empty() {
                return Err("文件条目为空，无法拖拽".to_owned());
            }
            // 复用 200 ms 超时预算，防止离线 UNC / 网络路径阻塞 UI 线程。
            let split =
                check_paths_with_timeout(&paths, FILES_EXISTENCE_TIMEOUT, partition_existing_paths);
            if split.existing.is_empty() {
                return Err("原文件或文件夹已不存在，剪贴板未更改".to_owned());
            }
            let payload = drag::build_files_payload(&split.existing)?;
            let notice = (!split.missing.is_empty()).then(|| {
                format!(
                    "已拖出 {} 项，跳过 {} 个不存在的路径",
                    split.existing.len(),
                    split.missing.len()
                )
            });
            return Ok((payload, notice));
        }

        if entry.data_type == "IMAGE" {
            let Some(session) = self.session.as_ref() else {
                return Err("数据库尚未打开，无法拖拽图片".to_owned());
            };
            let Some(path_str) = entry.image_path.as_deref().filter(|path| !path.is_empty()) else {
                return Err("读取原图失败：图片路径缺失".to_owned());
            };
            let path = std::path::Path::new(path_str);
            let store = session.image_store();
            if !store.is_within_images(path) {
                return Err("读取原图失败：图片路径无效或文件已不存在".to_owned());
            }
            let png_bytes = store
                .read_original(path)
                .map_err(|err| format!("读取原图失败：{err}"))?;
            let (width, height, rgba) = store
                .decode_original_rgba(path)
                .map_err(|err| format!("解码原图失败：{err}"))?;
            let payload = drag::build_image_payload(path_str, png_bytes, width, height, &rgba)?;
            return Ok((payload, None));
        }

        let text = match self.session.as_ref() {
            Some(session) => match session.get_entry_content(entry.id) {
                Ok(Some(content)) => content,
                Ok(None) => entry.preview.clone().unwrap_or_default(),
                Err(err) => return Err(format!("读取文本内容失败：{err}")),
            },
            None => entry.preview.clone().unwrap_or_default(),
        };
        Ok((drag::build_text_payload(&text), None))
    }

    /// 将指定条目写回系统剪贴板并隐藏窗口；`auto_paste` 为 true 时在支持环境下恢复焦点并发送 `Ctrl+V`。
    /// `plain_text_only` 为 true 时对富文本条目仅写入 `CF_UNICODETEXT` 纯文本，且不修改库中富文本列。
    fn copy_entry_to_clipboard(
        &mut self,
        ctx: &egui::Context,
        id: i64,
        auto_paste: bool,
        plain_text_only: bool,
    ) {
        let Some(entry) = self
            .list
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
        else {
            return;
        };
        let generation = self.bump_restore_generation();
        if entry.data_type == "IMAGE" {
            self.dispatch_image_restore(&entry, generation, auto_paste);
            return;
        }
        if entry.data_type == "FILES" {
            self.dispatch_files_restore(&entry, generation, auto_paste);
            return;
        }
        let text = match self.session.as_ref() {
            Some(session) => match session.get_entry_content(entry.id) {
                Ok(Some(content)) => content,
                Ok(None) => entry.preview.clone().unwrap_or_default(),
                Err(err) => {
                    self.set_notice(format!("读取文本内容失败：{err}"));
                    return;
                }
            },
            None => entry.preview.clone().unwrap_or_default(),
        };
        let (html, rtf) = if !plain_text_only && entry.has_rich_text {
            match self.session.as_ref() {
                Some(session) => match session.get_rich_formats(entry.id) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("[paste] 读取富文本格式失败，回退为纯文本: {err}");
                        (None, None)
                    }
                },
                None => (None, None),
            }
        } else {
            (None, None)
        };
        match platform::write_rich_text_to_clipboard(&text, html.as_deref(), rtf.as_deref()) {
            Ok(()) => self.finish_clipboard_write(ctx, entry.id, auto_paste),
            Err(err) => self.set_notice(format!("写入剪贴板失败：{err}")),
        }
    }

    /// 剪贴板写入成功后隐藏窗口，并在允许自动粘贴时恢复先前焦点并发送 `Ctrl+V`。
    fn finish_clipboard_write(&mut self, ctx: &egui::Context, entry_id: i64, auto_paste: bool) {
        if !auto_paste {
            if let Some(system) = &self.system {
                system.clear_previous_foreground_hwnd();
            }
            println!("[paste] 已仅复制到剪贴板并隐藏窗口: #{entry_id}");
            self.hide_window(ctx);
            return;
        }

        let target_hwnd = self
            .system
            .as_ref()
            .and_then(|system| system.take_previous_foreground_hwnd());
        println!("[paste] 已写回剪贴板并隐藏窗口: #{entry_id}");
        // 走统一隐藏流程：提交待删除条目并下发隐藏命令。
        self.hide_window(ctx);

        if !self.auto_hide {
            println!("[paste] --no-auto-hide 已启用，跳过自动粘贴");
            return;
        }
        if let Some(hwnd) = target_hwnd {
            platform::spawn_auto_paste(hwnd);
        } else {
            println!("[paste] 未记录有效的外部前台窗口，跳过自动粘贴");
        }
    }

    /// 派发后台图片回贴任务（不在 UI 线程解码原图或调用剪贴板 API）。
    fn dispatch_image_restore(
        &mut self,
        entry: &HistoryEntrySummary,
        generation: u64,
        auto_paste: bool,
    ) {
        let Some(worker) = self.restore_worker.as_ref() else {
            self.set_notice("数据库尚未打开，无法回贴图片");
            return;
        };
        let Some(path) = entry
            .image_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
        else {
            self.set_notice("读取原图失败：图片路径缺失");
            return;
        };
        worker.submit(RestoreJob {
            generation,
            entry_id: entry.id,
            auto_paste,
            payload: RestorePayload::Image { path },
        });
    }

    /// 派发后台文件回贴任务（路径存在性探测与剪贴板写入均在后台线程完成）。
    fn dispatch_files_restore(
        &mut self,
        entry: &HistoryEntrySummary,
        generation: u64,
        auto_paste: bool,
    ) {
        let Some(worker) = self.restore_worker.as_ref() else {
            self.set_notice("数据库尚未打开，无法回贴文件");
            return;
        };
        worker.submit(RestoreJob {
            generation,
            entry_id: entry.id,
            auto_paste,
            payload: RestorePayload::Files {
                entry_id: entry.id,
                inline_content: None,
            },
        });
    }

    /// 排空后台回贴结果并应用最新代次。
    fn poll_restore(&mut self, ctx: &egui::Context) {
        let mut results = Vec::new();
        if let Some(worker) = self.restore_worker.as_ref() {
            while let Some(result) = worker.try_recv() {
                results.push(result);
            }
        }
        for result in results {
            self.apply_restore_result(ctx, result);
        }
    }

    /// 应用单条异步回贴结果；代次已过期时直接丢弃，不弹提示、不隐藏窗口、不自动粘贴。
    fn apply_restore_result(&mut self, ctx: &egui::Context, result: RestoreResult) -> bool {
        if result.generation != self.current_restore_generation() {
            return false;
        }
        match result.outcome {
            RestoreOutcome::Ok { info_notice } => {
                if let Some(message) = info_notice {
                    self.set_info_notice(message);
                }
                self.finish_clipboard_write(ctx, result.entry_id, result.auto_paste);
            }
            RestoreOutcome::Err(err) => {
                self.set_notice(err);
            }
        }
        true
    }

    fn render_header(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("剪贴板历史")
                    .size(20.0)
                    .strong()
                    .color(palette.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.session.is_some() {
                    let (label, fill, text_color, border) = if self.settings_open {
                        (
                            "返回",
                            palette.accent_fill,
                            palette.on_accent,
                            palette.accent_fill,
                        )
                    } else {
                        ("设置", palette.card, palette.text, palette.border)
                    };
                    let btn = ui
                        .add(
                            egui::Button::new(RichText::new(label).size(11.5).color(text_color))
                                .fill(fill)
                                .stroke(Stroke::new(1.0, border))
                                .corner_radius(8.0)
                                .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .on_hover_text(if self.settings_open {
                            "返回历史列表 (Esc)"
                        } else {
                            "保留策略、存储统计与批量清理"
                        });
                    paint_focus_ring(ui, &btn, 8.0, palette);
                    if btn.clicked() {
                        if self.settings_open {
                            self.close_settings();
                        } else {
                            self.open_settings();
                        }
                    }
                }
                if self.capture_paused {
                    egui::Frame::NONE
                        .fill(palette.warning_bg)
                        .stroke(Stroke::new(1.0, palette.warning_text))
                        .corner_radius(6.0)
                        .inner_margin(Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new("已暂停捕获")
                                    .size(11.0)
                                    .strong()
                                    .color(palette.warning_text),
                            );
                        });
                }
            });
        });
        let (hotkey, registered) = match self.system.as_ref() {
            Some(system) => (system.hotkey_label(), system.hotkey_registered()),
            None => (system::DEFAULT_HOTKEY, false),
        };
        let hotkey_display = system::format_hotkey_display(hotkey);
        let hotkey_text = if registered {
            format!("{hotkey_display} 开关窗口")
        } else {
            format!("{hotkey_display} 注册失败")
        };
        let version = self.updater.current_version();
        let subtitle = format!("v{version} · {hotkey_text}");
        ui.label(RichText::new(subtitle).size(11.0).color(palette.muted));
    }

    fn should_show_hotkey_warning_banner(&self) -> bool {
        if self.settings_open {
            return false;
        }
        match self.system.as_ref() {
            Some(system) => !system.hotkey_registered(),
            None => self.hotkey_error.is_some(),
        }
    }

    fn render_hotkey_warning_banner(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        if !self.should_show_hotkey_warning_banner() {
            return;
        }
        let message = self.hotkey_error.clone().unwrap_or_else(|| {
            let hotkey = self
                .system
                .as_ref()
                .map(|system| system.hotkey_label())
                .unwrap_or(system::DEFAULT_HOTKEY);
            format!(
                "全局快捷键 {} 注册失败，请前往设置修改",
                system::format_hotkey_display(hotkey)
            )
        });
        ui.add_space(8.0);
        if banner(ui, palette, &message, "前往设置") {
            self.open_settings();
        }
    }

    fn render_paused_banner(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        if !self.capture_paused {
            return;
        }
        ui.add_space(8.0);
        if banner(
            ui,
            palette,
            "剪贴板捕获已暂停，当前复制的内容不会被记录",
            "恢复捕获",
        ) {
            self.set_capture_paused(false);
        }
    }

    fn render_update_banner(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        let state = self.updater.state();
        if matches!(state, UpdateState::Idle) {
            return;
        }
        if let UpdateState::Available(info) = &state {
            if self.updater.is_dismissed(&info.version) {
                return;
            }
        }
        let current = self.updater.current_version().to_owned();
        let mut action: Option<UpdateBannerAction> = None;
        ui.add_space(8.0);
        match &state {
            UpdateState::Idle => {}
            UpdateState::Checking => {
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("正在检查更新…")
                                .size(11.0)
                                .color(palette.text),
                        );
                    });
            }
            UpdateState::UpToDate => {
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("当前已是最新版本 v{current}"))
                                    .size(11.0)
                                    .color(palette.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if update_banner_button(ui, palette, "关闭", false).clicked()
                                    {
                                        action = Some(UpdateBannerAction::ResetIdle);
                                    }
                                },
                            );
                        });
                    });
            }
            UpdateState::Available(info) => {
                let can_download = info.download_url.is_some() && info.sha256.is_some();
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("发现新版本 v{}", info.version))
                                    .size(11.0)
                                    .strong()
                                    .color(palette.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if can_download {
                                        if update_banner_button(ui, palette, "下载更新", true)
                                            .clicked()
                                        {
                                            action =
                                                Some(UpdateBannerAction::Download(info.clone()));
                                        }
                                    } else if update_banner_button(ui, palette, "打开发布页", true)
                                        .clicked()
                                    {
                                        action = Some(UpdateBannerAction::OpenReleasePage(
                                            info.html_url.clone(),
                                        ));
                                    }
                                    if update_banner_button(ui, palette, "忽略", false).clicked()
                                    {
                                        action =
                                            Some(UpdateBannerAction::Dismiss(info.version.clone()));
                                    }
                                },
                            );
                        });
                    });
            }
            UpdateState::Downloading {
                info,
                downloaded,
                total,
                speed_bps,
            } => {
                let detail = match total {
                    Some(total) if *total > 0 => format!(
                        "{} / {} · {}",
                        format_bytes(*downloaded),
                        format_bytes(*total),
                        format_speed(*speed_bps)
                    ),
                    _ => format!(
                        "{} · {}",
                        format_bytes(*downloaded),
                        format_speed(*speed_bps)
                    ),
                };
                let fraction = match total {
                    Some(total) if *total > 0 => {
                        (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                    }
                    _ => 0.0,
                };
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("正在下载新版本 v{}", info.version))
                                    .size(11.0)
                                    .color(palette.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(RichText::new(detail).size(10.0).color(palette.muted));
                                },
                            );
                        });
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .desired_width(ui.available_width())
                                .fill(palette.accent_fill)
                                .text(format!("{:.0}%", fraction * 100.0)),
                        );
                    });
            }
            UpdateState::Ready { info, installer } => {
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("新版本 v{} 已就绪", info.version))
                                    .size(11.0)
                                    .strong()
                                    .color(palette.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if update_banner_button(ui, palette, "安装并重启", true)
                                        .clicked()
                                    {
                                        action = Some(UpdateBannerAction::Install {
                                            installer: installer.clone(),
                                            version: info.version.clone(),
                                            expected_sha256: info.sha256.clone(),
                                        });
                                    }
                                    if update_banner_button(ui, palette, "稍后", false).clicked()
                                    {
                                        action = Some(UpdateBannerAction::ResetIdle);
                                    }
                                },
                            );
                        });
                    });
            }
            UpdateState::Failed(message) => {
                egui::Frame::NONE
                    .fill(palette.warning_bg)
                    .stroke(Stroke::new(1.0, palette.warning_text))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(format!("更新失败：{message}"))
                                    .size(11.0)
                                    .color(palette.warning_text),
                            );
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if update_banner_button(ui, palette, "重试", true).clicked()
                                        {
                                            action = Some(UpdateBannerAction::RetryCheck);
                                        }
                                        if update_banner_button(ui, palette, "关闭", false)
                                            .clicked()
                                        {
                                            action = Some(UpdateBannerAction::ResetIdle);
                                        }
                                    },
                                );
                            });
                        });
                    });
            }
        }
        match action {
            Some(UpdateBannerAction::Download(info)) => {
                self.updater.spawn_download(ctx.clone(), info);
            }
            Some(UpdateBannerAction::Dismiss(version)) => self.updater.dismiss(&version),
            Some(UpdateBannerAction::ResetIdle) => self.updater.reset_idle(),
            Some(UpdateBannerAction::RetryCheck) => self.spawn_manual_update_check(ctx),
            Some(UpdateBannerAction::OpenReleasePage(url)) => {
                if let Err(err) = platform::open_url(&url) {
                    self.set_notice(format!("打开发布页失败：{err}"));
                }
            }
            Some(UpdateBannerAction::Install {
                installer,
                version,
                expected_sha256,
            }) => {
                let launch_result = match expected_sha256.as_deref() {
                    Some(expected_sha256) => updater::launch_installer(&installer, expected_sha256),
                    None => Err("更新清单缺少 SHA-256 校验值".to_owned()),
                };
                match launch_result {
                    Ok(()) => {
                        println!(
                            "[update] 已启动更新安装器（新版本 v{version}），准备退出当前进程"
                        );
                        self.updater.reset_idle();
                        if let Some(system) = &self.system {
                            system.request_quit("安装更新");
                        } else {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        ctx.request_repaint();
                    }
                    Err(err) => {
                        eprintln!("[update] 启动更新安装器失败: {err}");
                        self.set_notice(format!("无法安装更新：{err}"));
                    }
                }
            }
            None => {}
        }
    }

    fn render_search(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        let ime_busy = self.ime_composing || self.ime_commit_frame;
        let search_focused = self
            .search_id
            .is_some_and(|id| ctx.memory(|memory| memory.has_focus(id)));
        let mut search_delete_triggered = false;
        let mut search_undo_triggered = false;
        if search_focused && !ime_busy {
            // egui::TextEdit 会抢先消费 Delete / Shift+Delete / Ctrl+Z；
            // 在搜索框聚焦时提前接管列表删除（Shift+Delete 或空查询 Delete）与空查询撤销删除（Ctrl+Z），
            // 同时完整保留 Home/End 给 TextEdit 原生光标移动。
            if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::Delete))
                || (self.query.is_empty()
                    && ctx.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Delete)
                    }))
            {
                search_delete_triggered = true;
            } else if self.pending_delete.is_some()
                && self.query.is_empty()
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Z))
            {
                search_undo_triggered = true;
            }
        }

        let has_query = !self.query.is_empty();
        let mut clear_clicked = false;
        let mut response = None;
        ui.horizontal(|ui| {
            let clear_btn_size = 22.0;
            let clear_reserve = if has_query {
                clear_btn_size + ui.spacing().item_spacing.x
            } else {
                0.0
            };
            // 预留搜索框左右内边距（12 + 8），避免加号按钮被挤出行外。
            let input_width = (ui.available_width() - clear_reserve - 20.0).max(60.0);
            let search_response = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .id_salt("clipboard-search")
                    .hint_text("搜索剪贴板历史（Ctrl+F）")
                    .font(FontId::proportional(14.0))
                    .text_color(palette.text)
                    .desired_width(input_width)
                    .frame(
                        egui::Frame::NONE
                            .fill(palette.field)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(10.0)
                            .inner_margin(Margin {
                                left: 12,
                                right: 8,
                                top: 7,
                                bottom: 7,
                            }),
                    ),
            );
            paint_focus_ring(ui, &search_response, 10.0, palette);
            response = Some(search_response);
            if has_query {
                ui.scope(|ui| {
                    ui.spacing_mut().button_padding = Vec2::ZERO;
                    let clear_btn = ui
                        .add_sized(
                            Vec2::new(clear_btn_size, clear_btn_size),
                            egui::Button::new(RichText::new("×").size(14.0).color(palette.muted))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE)
                                .corner_radius(6.0),
                        )
                        .on_hover_text("清空搜索");
                    paint_focus_ring(ui, &clear_btn, 6.0, palette);
                    if clear_btn.clicked() {
                        clear_clicked = true;
                    }
                });
            }
        });
        let response = response.expect("搜索框应在每帧渲染");
        self.search_id = Some(response.id);
        if clear_clicked {
            self.clear_search();
        } else if response.changed() {
            self.debounce.note_change(&self.query, Instant::now());
            // 输入事件所在帧的 logic 已经跑过，这里主动安排下一次轮询。
            ctx.request_repaint_after(DEFAULT_DEBOUNCE);
        }
        if self.pending_focus && ctx.input(|input| input.focused) {
            response.request_focus();
            self.pending_focus = false;
        }
        if search_delete_triggered {
            if !self.flush_pending_search(ime_busy)
                && !self.search_results_stale()
                && let Some(id) = self.list.selected_id()
            {
                self.handle_row_action(ctx, RowAction::Delete(id));
                self.scroll_to_selected = true;
            }
        } else if search_undo_triggered {
            self.undo_pending_delete();
        }
    }

    fn render_filters(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            for filter in Filter::ALL {
                let selected = self.list.filter == filter;
                let (fill, text_color, border) = if selected {
                    (palette.accent_fill, palette.on_accent, palette.accent_fill)
                } else {
                    (palette.card, palette.muted, palette.border)
                };
                let button =
                    egui::Button::new(RichText::new(filter.label()).size(12.0).color(text_color))
                        .fill(fill)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(13.0)
                        .min_size(Vec2::new(0.0, 26.0));
                let response = ui.add(button);
                paint_focus_ring(ui, &response, 13.0, palette);
                if response.clicked() && self.list.filter != filter {
                    self.list.filter = filter;
                    self.reload_first(false);
                }
            }

            if self.session.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (fill, text_color, border) = if self.clear_confirm_open {
                        (
                            palette.warning_bg,
                            palette.warning_text,
                            palette.danger_text,
                        )
                    } else {
                        (palette.card, palette.danger_text, palette.border)
                    };
                    let clear_btn = ui
                        .add_enabled(
                            !self.clearing_history,
                            egui::Button::new(
                                RichText::new(if self.clearing_history {
                                    "清空中…"
                                } else {
                                    "清空"
                                })
                                .size(12.0)
                                .color(text_color),
                            )
                            .fill(fill)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(13.0)
                            .min_size(Vec2::new(0.0, 26.0)),
                        )
                        .on_hover_text("批量清空历史（可选非收藏、按天数或全部含收藏）");
                    paint_focus_ring(ui, &clear_btn, 13.0, palette);
                    if clear_btn.clicked() {
                        self.clear_confirm_open = !self.clear_confirm_open;
                        self.pending_clear_confirm = false;
                    }
                });
            }
        });
    }

    /// 渲染筛选栏下方的横向可滚动自定义分组栏及内联创建/重命名/删除确认条。
    fn render_group_bar(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let active_group = self
            .list
            .filter
            .group_id()
            .and_then(|gid| self.groups.iter().find(|g| g.id == gid).cloned());

        let mut select_filter: Option<Filter> = None;
        let mut start_create = false;
        let mut start_rename: Option<(i64, String)> = None;
        let mut start_delete: Option<(i64, String)> = None;

        ui.horizontal(|ui| {
            let right_reserve = if active_group.is_some() { 104.0 } else { 32.0 };
            let scroll_width = (ui.available_width() - right_reserve).max(120.0);

            egui::ScrollArea::horizontal()
                .id_salt("group-bar-scroll")
                .max_width(scroll_width)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.groups.is_empty() {
                            ui.label(
                                RichText::new("分组：点 + 或 Ctrl+N 新建")
                                    .size(11.0)
                                    .color(palette.muted),
                            );
                        } else {
                            for group in &self.groups {
                                let selected = self.list.filter == Filter::Group(group.id);
                                let (fill, text_color, border) = if selected {
                                    (palette.accent_fill, palette.on_accent, palette.accent_fill)
                                } else {
                                    (palette.card, palette.muted, palette.border)
                                };
                                let label = truncate_chars(&group.name, 12);
                                let resp = ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(label).size(11.5).color(text_color),
                                        )
                                        .fill(fill)
                                        .stroke(Stroke::new(1.0, border))
                                        .corner_radius(12.0)
                                        .min_size(Vec2::new(0.0, 24.0)),
                                    )
                                    .on_hover_text(format!("{}（右键可重命名或删除）", group.name));
                                paint_focus_ring(ui, &resp, 12.0, palette);
                                if resp.clicked() {
                                    if selected {
                                        select_filter = Some(Filter::All);
                                    } else {
                                        select_filter = Some(Filter::Group(group.id));
                                    }
                                }
                                resp.context_menu(|ui| {
                                    if ui.button("重命名分组").clicked() {
                                        start_rename = Some((group.id, group.name.clone()));
                                        ui.close();
                                    }
                                    if ui
                                        .button(
                                            RichText::new("删除分组").color(palette.danger_text),
                                        )
                                        .clicked()
                                    {
                                        start_delete = Some((group.id, group.name.clone()));
                                        ui.close();
                                    }
                                });
                            }
                        }
                    });
                });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let creating =
                    matches!(self.group_inline_mode, Some(GroupInlineMode::Create { .. }));
                let (plus_fill, plus_text, plus_border) = if creating {
                    (palette.accent_fill, palette.on_accent, palette.accent_fill)
                } else {
                    (palette.card, palette.text, palette.border)
                };
                let plus_resp = ui
                    .add(
                        egui::Button::new(RichText::new("+").size(13.0).strong().color(plus_text))
                            .fill(plus_fill)
                            .stroke(Stroke::new(1.0, plus_border))
                            .corner_radius(12.0)
                            .min_size(Vec2::new(24.0, 24.0)),
                    )
                    .on_hover_text("新建分组 (Ctrl+N)");
                paint_focus_ring(ui, &plus_resp, 12.0, palette);
                if plus_resp.clicked() {
                    start_create = true;
                }

                if let Some(group) = &active_group {
                    let del_resp = ui
                        .add(
                            egui::Button::new(
                                RichText::new("删").size(11.0).color(palette.danger_text),
                            )
                            .fill(palette.card)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(10.0)
                            .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .on_hover_text(format!("删除分组「{}」", group.name));
                    paint_focus_ring(ui, &del_resp, 10.0, palette);
                    if del_resp.clicked() {
                        start_delete = Some((group.id, group.name.clone()));
                    }
                    let ren_resp = ui
                        .add(
                            egui::Button::new(
                                RichText::new("改名").size(11.0).color(palette.muted),
                            )
                            .fill(palette.card)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(10.0)
                            .min_size(Vec2::new(0.0, 24.0)),
                        )
                        .on_hover_text(format!("重命名分组「{}」", group.name));
                    paint_focus_ring(ui, &ren_resp, 10.0, palette);
                    if ren_resp.clicked() {
                        start_rename = Some((group.id, group.name.clone()));
                    }
                }
            });
        });

        if let Some(next_filter) = select_filter {
            if self.list.filter != next_filter {
                self.list.filter = next_filter;
                self.reload_first(false);
            }
        }
        if start_create {
            if matches!(self.group_inline_mode, Some(GroupInlineMode::Create { .. })) {
                self.group_inline_mode = None;
            } else {
                self.open_create_group_inline();
            }
        } else if let Some((id, name)) = start_rename {
            self.open_rename_group_inline(id, name);
        } else if let Some((id, name)) = start_delete {
            self.open_delete_group_confirm(id, name);
        }

        // 内联新建/重命名/删除确认条（留在主弹窗内）。
        enum InlineAction {
            SubmitCreate,
            SubmitRename,
            ConfirmDelete(i64),
            Cancel,
        }
        let mut inline_action = None;

        if let Some(mode) = self.group_inline_mode.as_mut() {
            ui.add_space(6.0);
            match mode {
                GroupInlineMode::Create {
                    name,
                    error,
                    pending_focus,
                } => {
                    egui::Frame::NONE
                        .fill(palette.card)
                        .stroke(Stroke::new(1.0, palette.accent_fill))
                        .corner_radius(8.0)
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let input_width = (ui.available_width() - 104.0).max(120.0);
                                let resp = ui.add(
                                    egui::TextEdit::singleline(name)
                                        .id_salt("group-create-input")
                                        .desired_width(input_width)
                                        .hint_text("输入分组名称…")
                                        .font(FontId::proportional(12.0))
                                        .text_color(palette.text)
                                        .frame(
                                            egui::Frame::NONE
                                                .fill(palette.field)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(6.0)
                                                .inner_margin(Margin::symmetric(6, 4)),
                                        ),
                                );
                                paint_focus_ring(ui, &resp, 6.0, palette);
                                if resp.changed() {
                                    *error = None;
                                }
                                if *pending_focus {
                                    resp.request_focus();
                                    *pending_focus = false;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    inline_action = Some(InlineAction::SubmitCreate);
                                }
                                let create_btn = ui.add_enabled(
                                    !self.group_busy,
                                    egui::Button::new(
                                        RichText::new("创建").size(11.5).color(palette.on_accent),
                                    )
                                    .fill(palette.accent_fill)
                                    .corner_radius(6.0),
                                );
                                paint_focus_ring(ui, &create_btn, 6.0, palette);
                                if create_btn.clicked() {
                                    inline_action = Some(InlineAction::SubmitCreate);
                                }
                                if action_button(ui, "取消", palette, palette.muted).clicked() {
                                    inline_action = Some(InlineAction::Cancel);
                                }
                            });
                            if let Some(err) = error {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(err.as_str())
                                        .size(11.0)
                                        .color(palette.danger_text),
                                );
                            }
                        });
                }
                GroupInlineMode::Rename {
                    name,
                    error,
                    pending_focus,
                    ..
                } => {
                    egui::Frame::NONE
                        .fill(palette.card)
                        .stroke(Stroke::new(1.0, palette.accent_fill))
                        .corner_radius(8.0)
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let input_width = (ui.available_width() - 104.0).max(120.0);
                                let resp = ui.add(
                                    egui::TextEdit::singleline(name)
                                        .id_salt("group-rename-input")
                                        .desired_width(input_width)
                                        .hint_text("输入新的分组名称…")
                                        .font(FontId::proportional(12.0))
                                        .text_color(palette.text)
                                        .frame(
                                            egui::Frame::NONE
                                                .fill(palette.field)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(6.0)
                                                .inner_margin(Margin::symmetric(6, 4)),
                                        ),
                                );
                                paint_focus_ring(ui, &resp, 6.0, palette);
                                if resp.changed() {
                                    *error = None;
                                }
                                if *pending_focus {
                                    resp.request_focus();
                                    *pending_focus = false;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    inline_action = Some(InlineAction::SubmitRename);
                                }
                                let save_btn = ui.add_enabled(
                                    !self.group_busy,
                                    egui::Button::new(
                                        RichText::new("保存").size(11.5).color(palette.on_accent),
                                    )
                                    .fill(palette.accent_fill)
                                    .corner_radius(6.0),
                                );
                                paint_focus_ring(ui, &save_btn, 6.0, palette);
                                if save_btn.clicked() {
                                    inline_action = Some(InlineAction::SubmitRename);
                                }
                                if action_button(ui, "取消", palette, palette.muted).clicked() {
                                    inline_action = Some(InlineAction::Cancel);
                                }
                            });
                            if let Some(err) = error {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(err.as_str())
                                        .size(11.0)
                                        .color(palette.danger_text),
                                );
                            }
                        });
                }
                GroupInlineMode::DeleteConfirm { id, name } => {
                    let group_id = *id;
                    let group_name = name.clone();
                    egui::Frame::NONE
                        .fill(palette.warning_bg)
                        .stroke(Stroke::new(1.0, palette.danger_text))
                        .corner_radius(8.0)
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new(format!(
                                    "删除分组「{group_name}」？组内条目将保留在全部历史中。"
                                ))
                                .size(11.5)
                                .color(palette.warning_text),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let confirm_btn = ui.add_enabled(
                                            !self.group_busy,
                                            egui::Button::new(
                                                RichText::new("确认删除")
                                                    .size(11.5)
                                                    .color(palette.on_danger),
                                            )
                                            .fill(palette.danger_fill)
                                            .corner_radius(6.0),
                                        );
                                        paint_focus_ring(ui, &confirm_btn, 6.0, palette);
                                        if confirm_btn.clicked() {
                                            inline_action =
                                                Some(InlineAction::ConfirmDelete(group_id));
                                        }
                                        if action_button(ui, "取消", palette, palette.muted)
                                            .clicked()
                                        {
                                            inline_action = Some(InlineAction::Cancel);
                                        }
                                    },
                                );
                            });
                        });
                }
            }
        }

        match inline_action {
            Some(InlineAction::SubmitCreate) => self.submit_create_group(),
            Some(InlineAction::SubmitRename) => self.submit_rename_group(),
            Some(InlineAction::ConfirmDelete(id)) => self.submit_delete_group(id),
            Some(InlineAction::Cancel) => self.group_inline_mode = None,
            None => {}
        }
    }

    fn render_clear_confirm(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        if !self.clear_confirm_open {
            return;
        }
        ui.add_space(6.0);
        if let Some(action) = render_tiered_clear_panel(
            ui,
            palette,
            &mut self.clear_tier,
            &mut self.clear_age_days,
            &mut self.clear_confirm_all_armed,
            self.clearing_history,
        ) {
            match action {
                ClearConfirmAction::Confirm => {
                    let mode = self.clear_tier.to_clear_mode(self.clear_age_days);
                    self.request_bulk_clear(mode);
                }
                ClearConfirmAction::Cancel => {
                    self.clear_confirm_open = false;
                    self.pending_clear_confirm = false;
                    self.clear_confirm_all_armed = false;
                    self.clear_tier = ClearTier::NonFavorites;
                }
            }
        }
    }

    /// 内联设置页：实时存储汇总、保留策略配置、分级批量清空与快捷键/启动设置。
    fn render_settings_view(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        self.render_notice(ui, palette);
        ui.add_space(6.0);

        let mut hotkey_action: Option<HotkeyPanelAction> = None;
        let mut privacy_action: Option<PrivacyPanelAction> = None;

        egui::ScrollArea::vertical()
            .id_salt("settings-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 1. 实时存储汇总卡片。
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(10.0)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("存储概览")
                                    .size(13.0)
                                    .strong()
                                    .color(palette.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if action_button(ui, "刷新", palette, palette.muted).clicked()
                                    {
                                        self.request_retention_state();
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        match self.storage_stats {
                            Some(stats) => {
                                let non_fav =
                                    stats.total_entries.saturating_sub(stats.favorite_entries);
                                ui.label(
                                    RichText::new(format!(
                                        "总记录：{} 条（非收藏 {} · 收藏 {}）",
                                        stats.total_entries, non_fav, stats.favorite_entries
                                    ))
                                    .size(12.0)
                                    .color(palette.text),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "图片记录：{} 张 · 图片目录占用：{}",
                                        stats.image_entries,
                                        format_bytes(stats.image_dir_bytes)
                                    ))
                                    .size(12.0)
                                    .color(palette.muted),
                                );
                            }
                            None => {
                                ui.label(
                                    RichText::new("正在统计历史记录与图片占用…")
                                        .size(12.0)
                                        .color(palette.muted),
                                );
                            }
                        }
                    });

                ui.add_space(10.0);

                // 2. 自动保留策略配置卡片。
                let mut save_clicked = false;
                let mut reset_clicked = false;
                let retention_dirty = self.retention_form.is_dirty(self.retention_policy);
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(10.0)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("自动保留策略")
                                    .size(13.0)
                                    .strong()
                                    .color(palette.text),
                            );
                            if retention_dirty {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        egui::Frame::NONE
                                            .fill(palette.warning_bg)
                                            .stroke(Stroke::new(1.0, palette.warning_text))
                                            .corner_radius(6.0)
                                            .inner_margin(Margin::symmetric(6, 1))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new("有未保存修改")
                                                        .size(10.5)
                                                        .color(palette.warning_text),
                                                );
                                            });
                                    },
                                );
                            }
                        });
                        ui.label(
                            RichText::new(
                                "任一数值填 0 表示关闭该项限制；保存后将在后台立即执行一次清理。",
                            )
                            .size(11.0)
                            .color(palette.muted),
                        );
                        ui.add_space(8.0);

                        render_number_field(
                            ui,
                            palette,
                            "最大保留条数",
                            "retention-max-entries",
                            &mut self.retention_form.max_entries,
                            "条（0=不限）",
                        );
                        ui.add_space(6.0);
                        render_number_field(
                            ui,
                            palette,
                            "最大保留天数",
                            "retention-max-age",
                            &mut self.retention_form.max_age_days,
                            "天（0=不限）",
                        );
                        ui.add_space(6.0);
                        render_number_field(
                            ui,
                            palette,
                            "图片存储上限",
                            "retention-max-image-mb",
                            &mut self.retention_form.max_image_storage_mb,
                            "MB（0=不限）",
                        );
                        ui.add_space(8.0);
                        ui.checkbox(
                            &mut self.retention_form.protect_favorites,
                            RichText::new("保护收藏条目（自动清理时不删除收藏）")
                                .size(12.0)
                                .color(palette.text),
                        );

                        if let Some(error) = &self.retention_form.validation_error {
                            ui.add_space(6.0);
                            ui.label(RichText::new(error).size(11.5).color(palette.warning_text));
                        }

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            let save_btn = ui.add_enabled(
                                !self.saving_retention,
                                egui::Button::new(
                                    RichText::new(if self.saving_retention {
                                        "保存并清理中…"
                                    } else {
                                        "保存并立即清理"
                                    })
                                    .size(12.0)
                                    .color(palette.on_accent),
                                )
                                .fill(palette.accent_fill)
                                .corner_radius(8.0)
                                .min_size(Vec2::new(0.0, 28.0)),
                            );
                            paint_focus_ring(ui, &save_btn, 8.0, palette);
                            if save_btn.clicked() {
                                save_clicked = true;
                            }
                            let reset_btn = ui
                                .add_enabled(
                                    !self.saving_retention,
                                    egui::Button::new(
                                        RichText::new("填入默认值").size(12.0).color(palette.text),
                                    )
                                    .fill(palette.field)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(8.0)
                                    .min_size(Vec2::new(0.0, 28.0)),
                                )
                                .on_hover_text("仅填入默认草稿数值，点击「保存并立即清理」后生效");
                            paint_focus_ring(ui, &reset_btn, 8.0, palette);
                            if reset_btn.clicked() {
                                reset_clicked = true;
                            }
                        });
                    });

                if reset_clicked {
                    self.retention_form = RetentionForm::from_policy(RetentionPolicy::default());
                }
                if save_clicked {
                    self.submit_retention_form();
                }

                ui.add_space(10.0);

                // 3. 分级批量清空卡片（默认折叠，点击触发按钮后再展开）。
                egui::Frame::NONE
                    .fill(palette.card)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(10.0)
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if !self.settings_clear_expanded {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("批量清空历史")
                                        .size(13.0)
                                        .strong()
                                        .color(palette.text),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if action_button(
                                            ui,
                                            "批量清空…",
                                            palette,
                                            palette.danger_text,
                                        )
                                        .clicked()
                                        {
                                            self.settings_clear_expanded = true;
                                            self.clear_confirm_all_armed = false;
                                        }
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new("按非收藏、时间范围或全部条目清理历史记录。")
                                    .size(11.0)
                                    .color(palette.muted),
                            );
                        } else if let Some(action) = render_tiered_clear_panel(
                            ui,
                            palette,
                            &mut self.clear_tier,
                            &mut self.clear_age_days,
                            &mut self.clear_confirm_all_armed,
                            self.clearing_history,
                        ) {
                            match action {
                                ClearConfirmAction::Confirm => {
                                    let mode = self.clear_tier.to_clear_mode(self.clear_age_days);
                                    self.request_bulk_clear(mode);
                                }
                                ClearConfirmAction::Cancel => {
                                    self.settings_clear_expanded = false;
                                    self.clear_confirm_all_armed = false;
                                    self.clear_tier = ClearTier::NonFavorites;
                                }
                            }
                        }
                    });

                ui.add_space(10.0);

                // 4. 快捷键与启动卡片。
                hotkey_action = render_hotkey_autostart_card(
                    ui,
                    palette,
                    &HotkeyAutostartViewModel {
                        active_hotkey: system::format_hotkey_display(
                            self.system
                                .as_ref()
                                .map(|system| system.hotkey_label())
                                .unwrap_or(system::DEFAULT_HOTKEY),
                        ),
                        hotkey_registered: self
                            .system
                            .as_ref()
                            .is_some_and(|system| system.hotkey_registered()),
                        env_override: self
                            .system
                            .as_ref()
                            .is_some_and(|system| system.hotkey_env_override()),
                        recording_hotkey: self.recording_hotkey,
                        hotkey_error: self.hotkey_error.as_deref(),
                        hotkey_status: self.hotkey_status.as_deref(),
                        autostart_enabled: self.autostart_state.is_enabled(),
                        autostart_task: self.autostart_state.scheduled_task,
                        autostart_run: self.autostart_state.run_value,
                        autostart_error: self.autostart_error.as_deref(),
                    },
                );
                ui.add_space(10.0);

                // 5. 隐私与排除卡片。
                privacy_action = render_privacy_card(
                    ui,
                    palette,
                    &self.privacy_config,
                    &mut self.privacy_new_pattern,
                    &mut self.privacy_reset_confirm,
                    self.privacy_error.as_deref(),
                );
            });

        match hotkey_action {
            Some(HotkeyPanelAction::StartRecording) => {
                self.recording_hotkey = true;
                self.hotkey_error = None;
                self.hotkey_status = None;
            }
            Some(HotkeyPanelAction::CancelRecording) => self.cancel_hotkey_recording(),
            Some(HotkeyPanelAction::ResetHotkey) => {
                self.apply_hotkey_change(system::DEFAULT_HOTKEY);
            }
            Some(HotkeyPanelAction::ToggleAutostart(enabled)) => {
                self.set_launch_at_startup(enabled);
            }
            None => {}
        }

        match privacy_action {
            Some(PrivacyPanelAction::SetFilter(enabled)) => {
                self.privacy_config.filter_privacy_formats = enabled;
                self.persist_privacy_config();
            }
            Some(PrivacyPanelAction::AddPattern(pattern)) => {
                if self.privacy_config.add_excluded_process(&pattern) {
                    self.privacy_new_pattern.clear();
                    self.persist_privacy_config();
                } else {
                    self.privacy_error = Some("该规则为空或已存在于列表中".to_owned());
                }
            }
            Some(PrivacyPanelAction::RemovePattern(index)) => {
                self.privacy_config.remove_excluded_process(index);
                self.persist_privacy_config();
            }
            Some(PrivacyPanelAction::ResetDefaults) => {
                self.privacy_config.reset_default_excluded_processes();
                self.persist_privacy_config();
            }
            None => {}
        }
    }

    fn render_font_warning(&self, ui: &mut egui::Ui, palette: &Palette) {
        let Some(warning) = &self.font_warning else {
            return;
        };
        ui.add_space(8.0);
        egui::Frame::NONE
            .fill(palette.warning_bg)
            .stroke(Stroke::new(1.0, palette.warning_text))
            .corner_radius(10.0)
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(warning)
                        .size(11.0)
                        .color(palette.warning_text),
                );
            });
    }

    fn render_notice(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let Some((message, action, kind)) = self.notice.as_ref().map(|notice| {
            let text = if notice.action == Some(NoticeAction::UndoDelete) {
                let secs = countdown_secs(Instant::now(), notice.until);
                format!("{}（{secs} 秒后彻底清除）", notice.text)
            } else {
                notice.text.clone()
            };
            (text, notice.action, notice.kind)
        }) else {
            return;
        };
        let (fill, stroke, text_color) = match kind {
            NoticeKind::Info => (palette.card, palette.accent_text, palette.text),
            NoticeKind::Error => (
                palette.warning_bg,
                palette.warning_text,
                palette.warning_text,
            ),
        };

        let mut undo_clicked = false;
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(8.0)
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match action {
                    Some(NoticeAction::UndoDelete) => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&message).size(11.0).color(text_color));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let undo_btn = ui.add(
                                        egui::Button::new(
                                            RichText::new("撤销 (Ctrl+Z)")
                                                .size(11.0)
                                                .color(palette.on_accent),
                                        )
                                        .fill(palette.accent_fill)
                                        .corner_radius(6.0),
                                    );
                                    paint_focus_ring(ui, &undo_btn, 6.0, palette);
                                    if undo_btn.clicked() {
                                        undo_clicked = true;
                                    }
                                },
                            );
                        });
                    }
                    None => {
                        ui.label(RichText::new(&message).size(11.0).color(text_color));
                    }
                }
            });

        if undo_clicked {
            self.undo_pending_delete();
        }
    }

    fn render_body(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        if let Some(error) = self.db_open_error.clone() {
            if error_card(ui, palette, &error, "重试打开数据库") {
                self.try_open_db(ctx);
            }
            return;
        }

        self.render_clear_confirm(ui, palette);
        self.render_notice(ui, palette);

        // 有数据时查询错误以横幅展示；无数据时走下方错误页。
        if !self.list.entries.is_empty() {
            if let Some(error) = self.list.error.clone() {
                ui.add_space(6.0);
                if banner(ui, palette, &format!("查询失败：{error}"), "重试") {
                    self.reload_first(false);
                }
            }
        }

        if self.list.entries.is_empty() {
            if self.list.loading_first {
                placeholder_card(ui, palette, "正在加载剪贴板历史…", None);
            } else if let Some(error) = self.list.error.clone() {
                if error_card(ui, palette, &error, "重试查询") {
                    self.reload_first(false);
                }
            } else {
                let (title, hint) = empty_message(self.list.filter, &self.list.query);
                let action = (!self.list.query.trim().is_empty()).then_some("清空搜索");
                if placeholder_card(ui, palette, &format!("{title}\n{hint}"), action) {
                    self.clear_search();
                }
            }
            return;
        }

        self.render_list(ui, palette, ctx);
    }

    fn render_list(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        let formatter = TimestampFormatter::now();
        let mut actions = Vec::new();
        let mut want_more = false;
        // 本帧指针悬停的可预览卡片（条目 id 与卡片矩形），供悬停预览浮层使用。
        let mut hovered_card: Option<(i64, Rect)> = None;

        let total = self.list.entries.len();
        let selected_index = self.list.selected_index();
        let footer_height = 24.0;
        let available = (ui.available_height() - footer_height).max(120.0);
        let spacing_y = ui.spacing().item_spacing.y;
        self.list_visible_rows = ((available / (ROW_HEIGHT + spacing_y)).floor() as usize).max(1);

        if !ctx.input(|input| input.pointer.primary_down()) {
            self.drag_attempted_origin = None;
        }

        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("history-list")
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource {
                drag: egui::scroll_area::DragScroll::Never,
                ..Default::default()
            })
            .max_height(available);
        if self.scroll_to_top {
            scroll = scroll.vertical_scroll_offset(0.0);
            self.list_scroll_offset = 0.0;
        } else if self.scroll_to_selected {
            if let Some(selected) = selected_index {
                if let Some(target_offset) = scroll_offset_for_row(
                    selected,
                    ROW_HEIGHT,
                    spacing_y,
                    self.list_scroll_offset,
                    available,
                ) {
                    scroll = scroll.vertical_scroll_offset(target_offset);
                    self.list_scroll_offset = target_offset;
                }
            }
        }

        let scroll_output = {
            let entries = &self.list.entries;
            let groups = &self.groups;
            let mut thumbnails = self.thumbnails.as_mut();
            let drag_attempted_origin = &mut self.drag_attempted_origin;
            scroll.show_rows(ui, ROW_HEIGHT, total, |ui, range| {
                let end = range.end;
                for index in range {
                    if let Some(entry) = entries.get(index) {
                        if let Some(rect) = render_row(
                            ui,
                            palette,
                            entry,
                            groups,
                            index,
                            selected_index == Some(index),
                            &formatter,
                            &mut actions,
                            thumbnails.as_deref_mut(),
                            drag_attempted_origin,
                        ) {
                            hovered_card = Some((entry.id, rect));
                        }
                    }
                }
                if end + PREFETCH_ROWS >= total {
                    want_more = true;
                }
            })
        };

        self.list_scroll_offset = scroll_output.state.clamped_offset().y;
        self.scroll_to_top = false;
        self.scroll_to_selected = false;
        if want_more && self.list.has_more {
            self.load_more();
        }
        let mut started_drag = false;
        for action in actions {
            if matches!(action, RowAction::StartDrag(_)) {
                started_drag = true;
            }
            self.handle_row_action(ctx, action);
        }
        let hover_target = if self.editor.is_some()
            || self.drag_active
            || started_drag
            || self.drag_attempted_origin.is_some()
        {
            None
        } else {
            hovered_card
        };
        self.render_hover_preview(ctx, palette, hover_target);
        self.render_footer(ui, palette);
    }

    /// 绘制应用内条目编辑浮层（留在当前弹窗内，避免触发失焦自动隐藏）。
    fn render_editor_overlay(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let action = render_clip_editor_overlay(
            ctx,
            palette,
            editor,
            &self.groups,
            self.thumbnails.as_mut(),
        );
        match action {
            Some(EditorOverlayAction::Save) => self.submit_editor_save(false),
            Some(EditorOverlayAction::SaveAndCopy) => self.submit_editor_save(true),
            Some(EditorOverlayAction::Cancel) => self.request_editor_close(),
            Some(EditorOverlayAction::ConfirmDiscard) => self.editor = None,
            Some(EditorOverlayAction::ContinueEditing) => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.confirm_discard = false;
                }
            }
            None => {}
        }
    }

    /// 绘制卡片的悬停预览浮层（支持图片、解码失败的图片占位错误提示，以及多行/截断文本）。
    ///
    /// 指针在支持预览的卡片上停留超过 `HOVER_DELAY` 后展开：
    /// - 图片卡片：高清预览未就绪时先用列表缩略图占位，后台解码完成后替换为原图缩放图并标注原图尺寸，
    ///   原图缺失或解码失败时展示紧凑错误浮层；
    /// - 文本/文件卡片：展示保留换行与制表符缩进的正文预览及行数/字符数统计。
    ///
    /// 浮层直接画在前景图层上、不注册任何交互，因此不会打断卡片的悬停/点击命中。
    fn render_hover_preview(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        hovered_card: Option<(i64, Rect)>,
    ) {
        let outcome = self
            .hover_preview
            .update(hovered_card.map(|(id, _)| id), Instant::now());
        let id = match outcome {
            HoverOutcome::Show(id) => id,
            HoverOutcome::Hidden { wake_in } => {
                self.text_preview_cache = None;
                if let Some(delay) = wake_in {
                    ctx.request_repaint_after(delay);
                }
                return;
            }
        };
        let Some((_, card_rect)) = hovered_card else {
            self.text_preview_cache = None;
            return;
        };
        let Some(entry_index) = self.list.entries.iter().position(|entry| entry.id == id) else {
            self.text_preview_cache = None;
            return;
        };
        let is_image = self.list.entries[entry_index].data_type == "IMAGE";
        let is_files = self.list.entries[entry_index].data_type == "FILES";

        if !is_image {
            let needs_refresh = self
                .text_preview_cache
                .as_ref()
                .is_none_or(|(cached_id, _)| *cached_id != id);
            if needs_refresh {
                if let Some(session) = self.session.as_ref() {
                    if session.send(DbRequest::FetchHoverContent { id }).is_ok() {
                        self.text_preview_cache = Some((id, HoverTextState::Loading));
                    } else {
                        self.text_preview_cache = Some((id, HoverTextState::Failed));
                    }
                } else {
                    let raw = self.list.entries[entry_index]
                        .preview
                        .as_deref()
                        .unwrap_or("");
                    let formatted = if is_files {
                        format_files_preview(raw, TEXT_PREVIEW_MAX_CHARS, TEXT_PREVIEW_MAX_LINES)
                    } else {
                        format_text_preview(raw, TEXT_PREVIEW_MAX_CHARS, TEXT_PREVIEW_MAX_LINES)
                    };
                    self.text_preview_cache = Some((id, HoverTextState::Ready(formatted)));
                }
            }
            if let Some((_, HoverTextState::Ready(formatted))) = self.text_preview_cache.as_ref() {
                paint_text_hover_preview(ctx, palette, card_rect, formatted);
            }
            return;
        }

        self.text_preview_cache = None;
        let content_path = self.list.entries[entry_index]
            .image_path
            .as_deref()
            .unwrap_or("");
        let thumbnail_path = self.list.entries[entry_index].thumbnail_path.as_deref();
        let preview = match self.preview.as_mut() {
            Some(cache) => cache.get(content_path),
            None => PreviewState::Failed,
        };
        let placeholder = match (thumbnail_path, self.thumbnails.as_mut()) {
            (Some(path), Some(thumbnails)) => match thumbnails.get(path) {
                ThumbnailState::Ready(texture) => Some(texture),
                _ => None,
            },
            _ => None,
        };

        let (texture, caption) = match preview {
            PreviewState::Ready {
                texture,
                original_width,
                original_height,
            } => (
                texture,
                Some(format!("原图 {original_width}×{original_height}")),
            ),
            PreviewState::Loading => match placeholder {
                Some(texture) => (texture, None),
                None => return,
            },
            PreviewState::Failed => {
                paint_failed_image_hover_preview(ctx, palette, card_rect);
                return;
            }
        };
        let resolution = texture.resolution();
        if resolution[0] == 0 || resolution[1] == 0 {
            paint_failed_image_hover_preview(ctx, palette, card_rect);
            return;
        }
        let layout = panel_layout(
            card_rect,
            [resolution[0] as u32, resolution[1] as u32],
            ctx.pixels_per_point(),
            ctx.content_rect(),
            caption.is_some(),
        );

        let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("hover-preview"));
        let painter = ctx.layer_painter(layer);
        painter.rect(
            layout.panel,
            12.0,
            palette.card,
            Stroke::new(1.0, palette.accent_text),
            egui::StrokeKind::Inside,
        );
        painter.image(
            texture.id(),
            layout.image,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if let (Some(caption), Some(caption_pos)) = (caption, layout.caption_pos) {
            painter.text(
                caption_pos,
                Align2::CENTER_CENTER,
                caption,
                FontId::proportional(10.5),
                palette.muted,
            );
        }
    }

    fn render_footer(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.add_space(4.0);
        let count = self.list.entries.len();
        let (text, retry) = footer_status_text(&self.list);
        ui.horizontal(|ui| {
            let status_text = format!("已加载 {count} 条 · {text}");
            if retry {
                let button = ui.add(
                    egui::Button::new(
                        RichText::new(status_text)
                            .size(10.5)
                            .color(palette.danger_text),
                    )
                    .fill(palette.field)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(6.0)
                    .min_size(Vec2::new(0.0, 22.0)),
                );
                paint_focus_ring(ui, &button, 6.0, palette);
                if button.clicked() {
                    self.list.retry_more();
                    self.load_more();
                }
            } else {
                ui.label(RichText::new(status_text).size(10.5).color(palette.muted));
            }
        });
    }
}

impl eframe::App for PyClipApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.configure_window_once(frame);
        let hwnd = window_hwnd(frame);
        if let Some(hwnd) = hwnd {
            if let Some(system) = &self.system {
                system.set_main_hwnd(hwnd);
            }
            self.log_startup(hwnd);
            match platform::ensure_window_flags(hwnd) {
                Ok(true) if self.window_configured && !self.flags_reapplied => {
                    self.flags_reapplied = true;
                    println!(
                        "[window] 检测到 winit 重置样式，已重新应用 WS_EX_TOOLWINDOW 并去掉 WS_CAPTION"
                    );
                }
                Ok(_) => {}
                Err(err) => eprintln!("[window] 校正窗口样式失败: {err}"),
            }
        }
        let shown_this_frame = self.poll_system(ctx);
        let visible = hwnd.is_some_and(platform::is_window_visible);
        if self.was_visible && !visible {
            self.commit_pending_delete(false);
            self.pending_shown_reset = true;
        }
        self.was_visible = visible;

        // 启动补隐藏：eframe 会在首帧渲染后无条件显示窗口，构造参数只能控制
        // 创建时的状态。这里等窗口真正可见后再隐藏一次，保证开机自启只驻留托盘。
        if self.startup_hide_pending {
            if shown_this_frame {
                // 启动瞬间用户已主动唤起窗口，尊重该操作。
                self.startup_hide_pending = false;
            } else if visible {
                self.hide_window(ctx);
                self.startup_hide_pending = false;
                println!("[window] 启动完成，窗口保持隐藏（快捷键或托盘唤起）");
            } else if hwnd.is_some() {
                // eframe 还没执行完首帧显示，保持唤醒等待下一次判定。
                ctx.request_repaint();
            }
        }

        self.follow_focus_and_theme(ctx);
        // 先同步本帧 IME 组合/提交状态，键盘导航与激活推迟到 App::ui 控件渲染之后执行，
        // 避免全局快捷键抢占聚焦按钮的 Enter/Space 或误吞 IME 候选键。
        self.track_ime(ctx);
        self.poll_events(ctx);
        self.poll_restore(ctx);
        self.poll_search(ctx);
        self.expire_notice(ctx);
        if let Some(thumbnails) = &mut self.thumbnails {
            thumbnails.poll(ctx);
        }
        if let Some(preview) = &mut self.preview {
            preview.poll(ctx);
        }

        // 以 Win32 可见状态为准：窗口启动即隐藏，隐藏期间不必重复下发隐藏命令。
        // 注意这里不再要求“曾经聚焦过”：开机自启等场景下窗口可能从未收到焦点事件，
        // 旧实现会因此永远无法通过点击其他位置关闭，必须只看当前是否失焦。
        let focused = ctx.input(|input| input.focused);
        let now = Instant::now();
        if visible
            && self.can_auto_hide()
            && should_auto_hide(
                self.auto_hide,
                focused,
                shown_this_frame,
                self.drag_active,
                now,
                self.suppress_auto_hide_until,
            )
        {
            self.hide_window(ctx);
        } else if visible && !focused {
            // 显式显示后若始终收不到焦点事件（例如系统拒绝前台激活），
            // 事件循环不会再被输入事件唤醒；在抑制期内主动安排一次重绘，
            // 保证抑制到期后仍能执行隐藏判定。
            if let Some(until) = self.suppress_auto_hide_until {
                if now < until {
                    ctx.request_repaint_after(until - now);
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.startup_paint_logged {
            self.startup_paint_logged = true;
            if let Some(ms) = platform::process_age_ms() {
                println!("[startup] 首帧已渲染，进程启动后 {ms} ms");
            }
        }
        let palette = Palette::for_mode(self.theme);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.bg))
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        self.render_header(ui, &palette);
                        self.render_paused_banner(ui, &palette);
                        self.render_hotkey_warning_banner(ui, &palette);
                        self.render_font_warning(ui, &palette);
                        self.render_update_banner(ui, &palette, &ctx);
                        ui.add_space(10.0);
                        if self.settings_open {
                            self.render_settings_view(ui, &palette);
                        } else {
                            self.render_search(ui, &palette, &ctx);
                            ui.add_space(8.0);
                            self.render_filters(ui, &palette);
                            ui.add_space(6.0);
                            self.render_group_bar(ui, &palette);
                            ui.add_space(8.0);
                            self.render_body(ui, &palette, &ctx);
                        }
                    });
            });

        self.render_editor_overlay(&ctx, &palette);
        self.handle_input(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown("窗口关闭");
    }
}

impl Drop for PyClipApp {
    fn drop(&mut self) {
        self.shutdown("Drop 兜底");
    }
}

/// 渲染单行卡片。返回 `Some(rect)` 表示这是一张正被指针悬停且需要悬停预览的卡片
/// （`rect` 为卡片矩形），供上层绘制悬停预览浮层。
#[allow(clippy::too_many_arguments)]
fn render_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    entry: &HistoryEntrySummary,
    groups: &[ClipGroup],
    index: usize,
    selected: bool,
    formatter: &TimestampFormatter,
    actions: &mut Vec<RowAction>,
    thumbnails: Option<&mut ThumbnailCache>,
    drag_attempted_origin: &mut Option<egui::Pos2>,
) -> Option<Rect> {
    let desired = Vec2::new(ui.available_width(), ROW_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click_and_drag());
    if !ui.is_rect_visible(rect) {
        return None;
    }

    let hovered = response.hovered();
    let is_image = entry.data_type == "IMAGE";
    let is_files = entry.data_type == "FILES";
    let files_summary = is_files.then(|| files_row_summary(entry));
    let line_count = if is_image || is_files {
        0
    } else {
        entry.line_count.unwrap_or(0)
    };
    let mut needs_text_preview = false;
    let mut pressed_on_action_button = false;

    let fill = if selected {
        palette.card_selected
    } else {
        palette.card
    };
    ui.painter().rect_filled(rect, 12.0, fill);
    let (stroke_width, border) = if selected {
        (2.0, palette.accent_text)
    } else if hovered {
        (1.0, palette.accent_text)
    } else {
        (1.0, palette.border)
    };
    ui.painter().rect_stroke(
        rect,
        12.0,
        Stroke::new(stroke_width, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let indicator = Rect::from_min_max(
            pos2(rect.left() + 3.0, rect.top() + 10.0),
            pos2(rect.left() + 6.0, rect.bottom() - 10.0),
        );
        ui.painter()
            .rect_filled(indicator, 1.5, palette.accent_text);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            12.0,
            Stroke::new(2.0, palette.focus_ring),
            egui::StrokeKind::Inside,
        );
    }

    let inner = rect.shrink2(Vec2::new(12.0, 8.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("history-row", entry.id))
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_width(inner.width());

    child.horizontal(|ui| {
        if is_image {
            render_thumbnail(ui, palette, entry.thumbnail_path.as_deref(), thumbnails);
            ui.add_space(6.0);
        }

        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if let Some(slot) = slot_badge_label(index) {
                    let (badge_fill, badge_text) = if selected {
                        (palette.accent_fill, palette.on_accent)
                    } else {
                        (palette.badge_bg, palette.badge_text)
                    };
                    egui::Frame::NONE
                        .fill(badge_fill)
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(slot).size(10.0).strong().color(badge_text),
                                )
                                .selectable(false),
                            );
                        });
                }
                // 卡片内的展示文字必须关闭文本选区（selectable(false)）：
                // egui 0.38 默认可选中 Label 会注册 click_and_drag，在命中测试中
                // 盖过整行的点击响应，导致点在文字上时卡片不触发回贴。
                if is_files {
                    egui::Frame::NONE
                        .fill(palette.badge_bg)
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("文件")
                                        .size(10.0)
                                        .strong()
                                        .color(palette.accent_text),
                                )
                                .selectable(false),
                            );
                        });
                    if let Some(summary) = &files_summary {
                        if summary.count > 1 {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{} 项", summary.count))
                                        .size(10.0)
                                        .color(palette.muted),
                                )
                                .selectable(false),
                            );
                        }
                    }
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(type_label(&entry.data_type))
                                .size(10.0)
                                .strong()
                                .color(palette.accent_text),
                        )
                        .selectable(false),
                    );
                    if let Some(rich_badge) = rich_text_badge_label(entry.has_html, entry.has_rtf) {
                        egui::Frame::NONE
                            .fill(palette.badge_bg)
                            .corner_radius(4.0)
                            .inner_margin(Margin::symmetric(5, 1))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(rich_badge)
                                            .size(9.5)
                                            .strong()
                                            .color(palette.accent_text),
                                    )
                                    .selectable(false),
                                );
                            });
                    }
                }
                if line_count > 1 {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{line_count} 行"))
                                .size(10.0)
                                .color(palette.muted),
                        )
                        .selectable(false),
                    );
                }
                if entry.is_favorite {
                    ui.add(
                        egui::Label::new(
                            RichText::new("已收藏").size(10.0).color(palette.favorite),
                        )
                        .selectable(false),
                    );
                }
                let press_origin = ui.ctx().input(|input| input.pointer.press_origin());
                let mut button_hit = false;
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let del = action_button(ui, "删除", palette, palette.danger_text);
                    if press_origin.is_some_and(|pos| del.rect.contains(pos)) {
                        button_hit = true;
                    }
                    if del.clicked() {
                        actions.push(RowAction::Delete(entry.id));
                    }
                    ui.add_space(DELETE_FAVORITE_GAP);
                    let (label, color) = if entry.is_favorite {
                        ("★", palette.favorite)
                    } else {
                        ("☆", palette.muted)
                    };
                    let fav = action_button(ui, label, palette, color).on_hover_text(
                        if entry.is_favorite {
                            "取消收藏"
                        } else {
                            "收藏"
                        },
                    );
                    if press_origin.is_some_and(|pos| fav.rect.contains(pos)) {
                        button_hit = true;
                    }
                    if fav.clicked() {
                        actions.push(RowAction::ToggleFavorite(entry.id));
                    }
                    let edit = action_button(ui, "编辑", palette, palette.muted)
                        .on_hover_text("编辑内容或备注 (F2 / Shift+F2)");
                    if press_origin.is_some_and(|pos| edit.rect.contains(pos)) {
                        button_hit = true;
                    }
                    if edit.clicked() {
                        actions.push(RowAction::Edit(entry.id));
                    }
                    let group_btn_color = if entry.group_id.is_some() {
                        palette.accent_text
                    } else {
                        palette.muted
                    };
                    let group_btn = action_button(ui, "分组", palette, group_btn_color)
                        .on_hover_text("设置所属分组");
                    if press_origin.is_some_and(|pos| group_btn.rect.contains(pos)) {
                        button_hit = true;
                    }
                    egui::Popup::menu(&group_btn)
                        .id(ui.make_persistent_id(("row-group-menu", entry.id)))
                        .show(|ui| {
                            ui.set_min_width(120.0);
                            let none_label = if entry.group_id.is_none() {
                                "✓ 未分组"
                            } else {
                                "未分组"
                            };
                            if ui.button(none_label).clicked() && entry.group_id.is_some() {
                                actions.push(RowAction::SetGroup(entry.id, None));
                                ui.close();
                            }
                            if groups.is_empty() {
                                ui.label(
                                    RichText::new("暂无分组（Ctrl+N 新建）")
                                        .size(11.0)
                                        .color(palette.muted),
                                );
                            } else {
                                ui.separator();
                                for group in groups {
                                    let assigned = entry.group_id == Some(group.id);
                                    let label = if assigned {
                                        format!("✓ {}", group.name)
                                    } else {
                                        group.name.clone()
                                    };
                                    if ui.button(label).clicked() && !assigned {
                                        actions.push(RowAction::SetGroup(entry.id, Some(group.id)));
                                        ui.close();
                                    }
                                }
                            }
                        });
                    if entry.has_rich_text {
                        let plain_btn = action_button(ui, "纯文本", palette, palette.muted)
                            .on_hover_text(
                                "仅复制纯文本 (Ctrl+Alt+C) · Ctrl+Shift+Enter 纯文本粘贴",
                            );
                        if press_origin.is_some_and(|pos| plain_btn.rect.contains(pos)) {
                            button_hit = true;
                        }
                        if plain_btn.clicked() {
                            actions.push(RowAction::CopyPlainText(entry.id));
                        }
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(formatter.format(&entry.timestamp))
                                .size(10.0)
                                .color(palette.muted),
                        )
                        .selectable(false),
                    );
                });
                if button_hit {
                    pressed_on_action_button = true;
                }
            });

            ui.add_space(4.0);
            let inline_preview = preview_text(entry);
            let note_badge = entry
                .note
                .as_deref()
                .map(str::trim)
                .filter(|note| !note.is_empty());
            let group_badge = entry
                .group_id
                .and_then(|gid| groups.iter().find(|group| group.id == gid))
                .map(|group| group.name.as_str());
            if files_summary.is_some()
                && hovered
                && (entry.first_file_path.is_some()
                    || entry.preview.as_deref().is_some_and(|p| !p.is_empty()))
            {
                needs_text_preview = true;
            }
            ui.horizontal(|ui| {
                if let Some(group_name) = group_badge {
                    let badge = egui::Frame::NONE
                        .fill(palette.badge_bg)
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("组 {}", truncate_chars(group_name, 8)))
                                        .size(10.5)
                                        .color(palette.favorite),
                                )
                                .selectable(false),
                            );
                        });
                    badge.response.on_hover_text(format!("分组：{group_name}"));
                }
                if let Some(note) = note_badge {
                    let badge = egui::Frame::NONE
                        .fill(palette.badge_bg)
                        .corner_radius(4.0)
                        .inner_margin(Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("注 {}", truncate_chars(note, 12)))
                                        .size(10.5)
                                        .color(palette.accent_text),
                                )
                                .selectable(false),
                            );
                        });
                    badge.response.on_hover_text(note);
                }
                if let Some(summary) = &files_summary {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&summary.primary_name)
                                .size(13.0)
                                .strong()
                                .color(palette.text),
                        )
                        .truncate()
                        .selectable(false),
                    );
                    if !summary.path_preview.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&summary.path_preview)
                                    .size(11.5)
                                    .color(palette.muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                } else {
                    if hovered && !is_image {
                        let available_width = ui.available_width();
                        let single_line_width = ui
                            .painter()
                            .layout_no_wrap(
                                inline_preview.clone(),
                                FontId::proportional(13.0),
                                palette.text,
                            )
                            .size()
                            .x;
                        needs_text_preview = should_show_text_preview_for_summary(
                            entry.preview.as_deref().unwrap_or(""),
                            entry.line_count,
                            entry.char_count,
                            single_line_width,
                            available_width,
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(inline_preview).size(13.0).color(palette.text),
                        )
                        .truncate()
                        .selectable(false),
                    );
                }
            });
        });
    });

    let mut drag_started = false;
    if response.dragged_by(egui::PointerButton::Primary) && !pressed_on_action_button {
        let (press_origin, current_pos, primary_down) = ui.ctx().input(|input| {
            (
                input.pointer.press_origin(),
                input.pointer.interact_pos(),
                input.pointer.primary_down(),
            )
        });
        if should_start_card_drag(
            press_origin,
            current_pos,
            primary_down,
            CARD_DRAG_THRESHOLD_PX,
        ) && *drag_attempted_origin != press_origin
        {
            *drag_attempted_origin = press_origin;
            actions.push(RowAction::StartDrag(entry.id));
            drag_started = true;
        }
    }

    if response.clicked() && !drag_started {
        actions.push(RowAction::Paste(entry.id));
    }
    if hovered && !response.dragged() && !drag_started {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if is_image || needs_text_preview {
            return Some(rect);
        }
    }
    None
}

/// 绘制 44×44 缩略图；未就绪或失败时显示占位样式。
fn render_thumbnail(
    ui: &mut egui::Ui,
    palette: &Palette,
    path: Option<&str>,
    thumbnails: Option<&mut ThumbnailCache>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(44.0), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    ui.painter().rect_filled(rect, 8.0, palette.field);
    ui.painter().rect_stroke(
        rect,
        8.0,
        Stroke::new(1.0, palette.border),
        egui::StrokeKind::Inside,
    );

    let state = match (path, thumbnails) {
        (Some(path), Some(cache)) => cache.get(path),
        _ => ThumbnailState::Failed,
    };
    match state {
        ThumbnailState::Ready(texture) => {
            let [texture_width, texture_height] = texture.resolution();
            if texture_width == 0 || texture_height == 0 {
                return;
            }
            let scale =
                (rect.width() / texture_width as f32).min(rect.height() / texture_height as f32);
            let draw_size = Vec2::new(texture_width as f32 * scale, texture_height as f32 * scale);
            let draw_rect = Rect::from_center_size(rect.center(), draw_size);
            ui.painter().image(
                texture.id(),
                draw_rect,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        ThumbnailState::Loading => {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "…",
                FontId::proportional(12.0),
                palette.muted,
            );
        }
        ThumbnailState::Failed => {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                "图片",
                FontId::proportional(9.0),
                palette.muted,
            );
        }
    }
}

/// 为获得键盘焦点的控件绘制统一的高对比度焦点环（2.0px 描边）。
fn paint_focus_ring(
    ui: &egui::Ui,
    response: &egui::Response,
    corner_radius: f32,
    palette: &Palette,
) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            corner_radius,
            Stroke::new(2.0, palette.focus_ring),
            egui::StrokeKind::Outside,
        );
    }
}

fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    palette: &Palette,
    color: Color32,
) -> egui::Response {
    let response = ui.add(
        egui::Button::new(RichText::new(label).size(11.0).color(color))
            .fill(palette.field)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(6.0)
            .min_size(Vec2::new(0.0, 20.0)),
    );
    paint_focus_ring(ui, &response, 6.0, palette);
    response
}

/// 截断字符串到最多 `max_chars` 个 Unicode 字符，超出时追加省略号。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// 绘制应用内编辑浮层（支持无头 egui 单测）。
fn render_clip_editor_overlay(
    ctx: &egui::Context,
    palette: &Palette,
    editor: &mut ClipEditorState,
    groups: &[ClipGroup],
    thumbnails: Option<&mut ThumbnailCache>,
) -> Option<EditorOverlayAction> {
    let screen = ctx.content_rect();
    let mut action = None;

    egui::Area::new(egui::Id::unique("clip-editor-backdrop"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(150));
        });

    let panel_width = (screen.width() - 32.0).max(260.0);
    egui::Area::new(egui::Id::unique("clip-editor-dialog"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(palette.card)
                .stroke(Stroke::new(1.0, palette.accent_text))
                .corner_radius(12.0)
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_width(panel_width);
                    let is_text = editor.data_type == "TEXT";
                    let is_image = editor.data_type == "IMAGE";
                    let is_files = editor.data_type == "FILES";
                    let title = if is_text {
                        "编辑剪贴板条目"
                    } else {
                        "编辑条目备注"
                    };
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).size(15.0).strong().color(palette.text));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("Ctrl+S 保存 · Esc 取消")
                                    .size(10.5)
                                    .color(palette.muted),
                            );
                        });
                    });
                    ui.add_space(8.0);

                    if is_text {
                        ui.label(RichText::new("内容").size(11.5).color(palette.muted));
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical()
                            .id_salt("clip-editor-content-scroll")
                            .max_height(260.0)
                            .show(ui, |ui| {
                                let response = ui.add(
                                    egui::TextEdit::multiline(&mut editor.content)
                                        .id_salt("clip-editor-content")
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(8)
                                        .font(FontId::proportional(13.0))
                                        .text_color(palette.text)
                                        .frame(
                                            egui::Frame::NONE
                                                .fill(palette.field)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(8.0)
                                                .inner_margin(Margin::same(8)),
                                        ),
                                );
                                paint_focus_ring(ui, &response, 8.0, palette);
                                if response.changed() {
                                    editor.validation_error = None;
                                    editor.confirm_discard = false;
                                }
                                if editor.pending_focus == Some(EditorFocusTarget::Content) {
                                    response.request_focus();
                                    editor.pending_focus = None;
                                }
                            });
                        ui.add_space(10.0);
                    } else if is_image {
                        egui::Frame::NONE
                            .fill(palette.field)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(8.0)
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    render_thumbnail(
                                        ui,
                                        palette,
                                        editor.thumbnail_path.as_deref(),
                                        thumbnails,
                                    );
                                    ui.add_space(6.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new("图片条目")
                                                .size(12.5)
                                                .strong()
                                                .color(palette.text),
                                        );
                                        ui.label(
                                            RichText::new("只读预览 · 可在下方编辑搜索备注")
                                                .size(11.0)
                                                .color(palette.muted),
                                        );
                                    });
                                });
                            });
                        ui.add_space(10.0);
                    } else if is_files {
                        egui::Frame::NONE
                            .fill(palette.field)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(8.0)
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let (primary, count, parent) = match &editor.files_summary {
                                    Some(summary) => (
                                        summary.primary_name.as_str(),
                                        summary.count,
                                        summary.path_preview.as_str(),
                                    ),
                                    None => ("文件", 1, ""),
                                };
                                ui.horizontal(|ui| {
                                    egui::Frame::NONE
                                        .fill(palette.badge_bg)
                                        .corner_radius(4.0)
                                        .inner_margin(Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("文件")
                                                    .size(10.0)
                                                    .strong()
                                                    .color(palette.accent_text),
                                            );
                                        });
                                    ui.label(
                                        RichText::new(truncate_chars(primary, 36))
                                            .size(12.5)
                                            .strong()
                                            .color(palette.text),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!("共 {count} 个文件"))
                                                    .size(11.0)
                                                    .color(palette.muted),
                                            );
                                        },
                                    );
                                });
                                if !parent.is_empty() {
                                    ui.add_space(2.0);
                                    ui.label(
                                        RichText::new(truncate_chars(parent, 52))
                                            .size(10.5)
                                            .color(palette.muted),
                                    );
                                }
                            });
                        ui.add_space(10.0);
                    }

                    ui.label(
                        RichText::new("备注（可搜索，留空即清除）")
                            .size(11.5)
                            .color(palette.muted),
                    );
                    ui.add_space(4.0);
                    let note_response = ui.add(
                        egui::TextEdit::singleline(&mut editor.note)
                            .id_salt("clip-editor-note")
                            .desired_width(f32::INFINITY)
                            .hint_text("输入搜索备注…")
                            .font(FontId::proportional(13.0))
                            .text_color(palette.text)
                            .frame(
                                egui::Frame::NONE
                                    .fill(palette.field)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(8.0)
                                    .inner_margin(Margin::same(8)),
                            ),
                    );
                    paint_focus_ring(ui, &note_response, 8.0, palette);
                    if note_response.changed() {
                        editor.confirm_discard = false;
                    }
                    if editor.pending_focus == Some(EditorFocusTarget::Note) {
                        note_response.request_focus();
                        editor.pending_focus = None;
                    }

                    ui.add_space(10.0);
                    ui.label(RichText::new("所属分组").size(11.5).color(palette.muted));
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let none_selected = editor.group_id.is_none();
                        let (fill, text_color, border) = if none_selected {
                            (palette.accent_fill, palette.on_accent, palette.accent_fill)
                        } else {
                            (palette.field, palette.muted, palette.border)
                        };
                        let none_resp = ui.add(
                            egui::Button::new(RichText::new("未分组").size(11.5).color(text_color))
                                .fill(fill)
                                .stroke(Stroke::new(1.0, border))
                                .corner_radius(10.0)
                                .min_size(Vec2::new(0.0, 24.0)),
                        );
                        paint_focus_ring(ui, &none_resp, 10.0, palette);
                        if none_resp.clicked() && editor.group_id.is_some() {
                            editor.group_id = None;
                            editor.confirm_discard = false;
                        }
                        for group in groups {
                            let selected = editor.group_id == Some(group.id);
                            let (fill, text_color, border) = if selected {
                                (palette.accent_fill, palette.on_accent, palette.accent_fill)
                            } else {
                                (palette.field, palette.muted, palette.border)
                            };
                            let group_resp = ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(truncate_chars(&group.name, 14))
                                            .size(11.5)
                                            .color(text_color),
                                    )
                                    .fill(fill)
                                    .stroke(Stroke::new(1.0, border))
                                    .corner_radius(10.0)
                                    .min_size(Vec2::new(0.0, 24.0)),
                                )
                                .on_hover_text(&group.name);
                            paint_focus_ring(ui, &group_resp, 10.0, palette);
                            if group_resp.clicked() && !selected {
                                editor.group_id = Some(group.id);
                                editor.confirm_discard = false;
                            }
                        }
                    });

                    if let Some(error) = &editor.validation_error {
                        ui.add_space(8.0);
                        egui::Frame::NONE
                            .fill(palette.warning_bg)
                            .stroke(Stroke::new(1.0, palette.warning_text))
                            .corner_radius(8.0)
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(error).size(11.5).color(palette.warning_text),
                                );
                            });
                    }

                    if editor.confirm_discard {
                        ui.add_space(8.0);
                        egui::Frame::NONE
                            .fill(palette.warning_bg)
                            .stroke(Stroke::new(1.0, palette.warning_text))
                            .corner_radius(8.0)
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new("有未保存的修改，确定放弃并关闭吗？")
                                        .size(11.5)
                                        .color(palette.warning_text),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let discard_btn = ui.add(
                                                egui::Button::new(
                                                    RichText::new("放弃修改")
                                                        .size(11.5)
                                                        .color(palette.on_danger),
                                                )
                                                .fill(palette.danger_fill)
                                                .corner_radius(6.0)
                                                .min_size(Vec2::new(0.0, 24.0)),
                                            );
                                            paint_focus_ring(ui, &discard_btn, 6.0, palette);
                                            if discard_btn.clicked() {
                                                action = Some(EditorOverlayAction::ConfirmDiscard);
                                            }
                                            let continue_btn = ui.add(
                                                egui::Button::new(
                                                    RichText::new("继续编辑")
                                                        .size(11.5)
                                                        .color(palette.text),
                                                )
                                                .fill(palette.card)
                                                .stroke(Stroke::new(1.0, palette.border))
                                                .corner_radius(6.0)
                                                .min_size(Vec2::new(0.0, 24.0)),
                                            );
                                            paint_focus_ring(ui, &continue_btn, 6.0, palette);
                                            if continue_btn.clicked() {
                                                action = Some(EditorOverlayAction::ContinueEditing);
                                            }
                                        },
                                    );
                                });
                            });
                    }

                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let save_btn = ui.add_enabled(
                                !editor.saving,
                                egui::Button::new(
                                    RichText::new(if editor.saving {
                                        "保存中…"
                                    } else {
                                        "保存 (Ctrl+S)"
                                    })
                                    .size(11.5)
                                    .color(palette.on_accent),
                                )
                                .fill(palette.accent_fill)
                                .corner_radius(6.0)
                                .min_size(Vec2::new(0.0, 26.0)),
                            );
                            paint_focus_ring(ui, &save_btn, 6.0, palette);
                            if save_btn.clicked() {
                                action = Some(EditorOverlayAction::Save);
                            }
                            let save_copy_btn = ui.add_enabled(
                                !editor.saving,
                                egui::Button::new(
                                    RichText::new("保存并复制 (Ctrl+Enter)")
                                        .size(11.5)
                                        .color(palette.text),
                                )
                                .fill(palette.field)
                                .stroke(Stroke::new(1.0, palette.accent_text))
                                .corner_radius(6.0)
                                .min_size(Vec2::new(0.0, 26.0)),
                            );
                            paint_focus_ring(ui, &save_copy_btn, 6.0, palette);
                            if save_copy_btn.clicked() {
                                action = Some(EditorOverlayAction::SaveAndCopy);
                            }
                            let cancel_btn = ui.add_enabled(
                                !editor.saving,
                                egui::Button::new(
                                    RichText::new("取消 (Esc)").size(11.5).color(palette.muted),
                                )
                                .fill(palette.field)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(6.0)
                                .min_size(Vec2::new(0.0, 26.0)),
                            );
                            paint_focus_ring(ui, &cancel_btn, 6.0, palette);
                            if cancel_btn.clicked() {
                                action = Some(EditorOverlayAction::Cancel);
                            }
                        });
                    });
                });
        });

    action
}

fn type_label(data_type: &str) -> &str {
    match data_type {
        "TEXT" => "文本",
        "IMAGE" => "图片",
        "FILES" => "文件",
        other => other,
    }
}

/// 富文本条目在卡片顶部显示的紧凑格式徽标：`HTML` 优先于 `RTF`。
fn rich_text_badge_label(has_html: bool, has_rtf: bool) -> Option<&'static str> {
    if has_html {
        Some("HTML")
    } else if has_rtf {
        Some("RTF")
    } else {
        None
    }
}

/// 在前景图层绘制文本悬停预览浮层（不捕获指针事件），返回绘制后的面板矩形。
fn paint_text_hover_preview(
    ctx: &egui::Context,
    palette: &Palette,
    card_rect: Rect,
    content: &TextPreviewContent,
) -> Rect {
    let screen = ctx.content_rect();
    let max_content_width = text_panel_max_content_width(screen);
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("hover-preview"));
    let painter = ctx.layer_painter(layer);
    let body_galley = painter.layout(
        content.body.clone(),
        FontId::proportional(12.5),
        palette.text,
        max_content_width,
    );
    let caption = content.caption();
    let caption_galley = painter.layout_no_wrap(caption, FontId::proportional(10.5), palette.muted);
    let desired_content = Vec2::new(
        body_galley.size().x.max(caption_galley.size().x),
        body_galley.size().y,
    );
    let layout = text_panel_layout(card_rect, desired_content, screen, true);

    painter.rect(
        layout.panel,
        12.0,
        palette.card,
        Stroke::new(1.0, palette.accent_text),
        egui::StrokeKind::Inside,
    );
    painter
        .with_clip_rect(layout.content)
        .galley(layout.content.min, body_galley, palette.text);
    if let Some(caption_pos) = layout.caption_pos {
        let caption_min = pos2(
            caption_pos.x - caption_galley.size().x / 2.0,
            caption_pos.y - caption_galley.size().y / 2.0,
        );
        painter.galley(caption_min, caption_galley, palette.muted);
    }
    layout.panel
}

/// 在前景图层绘制图片预览加载失败的紧凑错误浮层（不捕获指针事件），返回绘制后的面板矩形。
fn paint_failed_image_hover_preview(
    ctx: &egui::Context,
    palette: &Palette,
    card_rect: Rect,
) -> Rect {
    let screen = ctx.content_rect();
    let max_content_width = text_panel_max_content_width(screen);
    let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("hover-preview"));
    let painter = ctx.layer_painter(layer);
    let title_galley = painter.layout(
        "无法加载图片预览".to_owned(),
        FontId::proportional(12.5),
        palette.warning_text,
        max_content_width,
    );
    let detail_galley = painter.layout(
        "原图文件缺失或已损坏".to_owned(),
        FontId::proportional(11.0),
        palette.warning_text,
        max_content_width,
    );
    let gap = 4.0;
    let desired_content = Vec2::new(
        title_galley.size().x.max(detail_galley.size().x),
        title_galley.size().y + gap + detail_galley.size().y,
    );
    let layout = text_panel_layout(card_rect, desired_content, screen, false);

    painter.rect(
        layout.panel,
        12.0,
        palette.warning_bg,
        Stroke::new(1.0, palette.warning_text),
        egui::StrokeKind::Inside,
    );
    let clipped = painter.with_clip_rect(layout.content);
    let title_height = title_galley.size().y;
    clipped.galley(layout.content.min, title_galley, palette.warning_text);
    clipped.galley(
        pos2(
            layout.content.min.x,
            layout.content.min.y + title_height + gap,
        ),
        detail_galley,
        palette.warning_text,
    );
    layout.panel
}

/// `FILES` 卡片的行内展示摘要：主文件名、总项数与截断路径预览。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FilesRowSummary {
    primary_name: String,
    count: usize,
    path_preview: String,
}

fn files_row_summary(entry: &HistoryEntrySummary) -> FilesRowSummary {
    let Some(first) = entry
        .first_file_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        let fallback = entry.preview.as_deref().unwrap_or("文件").to_owned();
        return FilesRowSummary {
            primary_name: fallback,
            count: entry.line_count.unwrap_or(0),
            path_preview: String::new(),
        };
    };
    let primary_name = file_display_name(first).to_owned();
    let path_preview = first
        .rfind(['\\', '/'])
        .filter(|&idx| idx > 0)
        .map(|idx| {
            let parent = &first[..idx];
            if parent.len() == 2 && parent.as_bytes()[1] == b':' {
                format!("{parent}\\")
            } else {
                parent.to_owned()
            }
        })
        .unwrap_or_default();
    FilesRowSummary {
        primary_name,
        count: entry.line_count.unwrap_or(1).max(1),
        path_preview,
    }
}

/// 行内预览：单行显示，换行/制表符折叠为空格，最多 240 个字符。
fn preview_text(entry: &HistoryEntrySummary) -> String {
    if entry.data_type == "IMAGE" {
        return "图片 · 点击贴回原图".to_owned();
    }
    let raw = entry.preview.as_deref().unwrap_or("");

    let mut text = String::with_capacity(raw.len().min(1024));
    text.extend(raw.chars().take(240).map(|ch| {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            ' '
        } else {
            ch
        }
    }));
    text
}

fn empty_message(filter: Filter, query: &str) -> (&'static str, &'static str) {
    if !query.trim().is_empty() {
        return ("没有匹配的记录", "换个关键词试试，或清空搜索查看全部历史。");
    }
    match filter {
        Filter::All => ("暂无剪贴板记录", "复制任意文本后，这里会自动出现记录。"),
        Filter::Text => ("暂无文本记录", "复制的文本会显示在这里。"),
        Filter::Image => ("暂无图片记录", "复制图片后，这里会自动出现缩略图。"),
        Filter::Files => (
            "暂无文件记录",
            "在资源管理器中复制文件或文件夹后，这里会自动出现记录。",
        ),
        Filter::Favorites => ("暂无收藏", "点击条目上的星标即可收藏。"),
        Filter::Group(_) => (
            "该分组暂无记录",
            "在条目上点击「分组」或按 F2 将剪贴板内容归入此分组。",
        ),
    }
}

fn placeholder_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    message: &str,
    action: Option<&str>,
) -> bool {
    let mut clicked = false;
    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(12.0)
        .inner_margin(Margin::same(20))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                for (index, line) in message.lines().enumerate() {
                    let rich = if index == 0 {
                        RichText::new(line).size(14.0).color(palette.text)
                    } else {
                        RichText::new(line).size(11.0).color(palette.muted)
                    };
                    ui.label(rich);
                }
                if let Some(action_label) = action {
                    ui.add_space(10.0);
                    let action_btn = ui.add(
                        egui::Button::new(
                            RichText::new(action_label)
                                .size(12.0)
                                .color(palette.on_accent),
                        )
                        .fill(palette.accent_fill)
                        .corner_radius(8.0)
                        .min_size(Vec2::new(0.0, 28.0)),
                    );
                    paint_focus_ring(ui, &action_btn, 8.0, palette);
                    if action_btn.clicked() {
                        clicked = true;
                    }
                }
            });
        });
    clicked
}

fn error_card(ui: &mut egui::Ui, palette: &Palette, message: &str, action: &str) -> bool {
    let mut clicked = false;
    egui::Frame::NONE
        .fill(palette.warning_bg)
        .stroke(Stroke::new(1.0, palette.warning_text))
        .corner_radius(12.0)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(message)
                        .size(12.0)
                        .color(palette.warning_text),
                );
                ui.add_space(8.0);
                let retry_btn = ui.add(
                    egui::Button::new(RichText::new(action).size(12.0).color(palette.on_accent))
                        .fill(palette.accent_fill)
                        .corner_radius(8.0),
                );
                paint_focus_ring(ui, &retry_btn, 8.0, palette);
                if retry_btn.clicked() {
                    clicked = true;
                }
            });
        });
    clicked
}

/// 测试专用包装：以默认档位调用分级清空面板，便于无头 egui 单测分档交互。
#[cfg(test)]
fn render_clear_confirm_bar(
    ui: &mut egui::Ui,
    palette: &Palette,
    clearing: bool,
) -> Option<ClearConfirmAction> {
    let mut tier = ClearTier::NonFavorites;
    let mut age_days = 30;
    let mut confirm_all_armed = false;
    render_tiered_clear_panel(
        ui,
        palette,
        &mut tier,
        &mut age_days,
        &mut confirm_all_armed,
        clearing,
    )
}

/// 分级批量清空内联面板：支持按非收藏、按天数、全部（含收藏）三档并明确提示收藏去向。
fn render_tiered_clear_panel(
    ui: &mut egui::Ui,
    palette: &Palette,
    tier: &mut ClearTier,
    age_days: &mut i64,
    confirm_all_armed: &mut bool,
    clearing: bool,
) -> Option<ClearConfirmAction> {
    let mut action = None;
    let is_danger_all = *tier == ClearTier::AllIncludingFavorites;
    if !is_danger_all {
        *confirm_all_armed = false;
    }
    let stroke_color = if is_danger_all {
        palette.danger_text
    } else {
        palette.border
    };
    egui::Frame::NONE
        .fill(palette.warning_bg)
        .stroke(Stroke::new(1.0, stroke_color))
        .corner_radius(10.0)
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("批量清空历史")
                        .size(12.5)
                        .strong()
                        .color(palette.warning_text),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for candidate in ClearTier::ALL {
                        let selected = *tier == candidate;
                        let (fill, text_color, border) = if selected {
                            if candidate == ClearTier::AllIncludingFavorites {
                                (palette.danger_fill, palette.on_danger, palette.danger_fill)
                            } else {
                                (palette.accent_fill, palette.on_accent, palette.accent_fill)
                            }
                        } else {
                            (palette.card, palette.text, palette.border)
                        };
                        let btn = egui::Button::new(
                            RichText::new(candidate.label())
                                .size(11.0)
                                .color(text_color),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(10.0)
                        .min_size(Vec2::new(0.0, 22.0));
                        let response = ui.add_enabled(!clearing, btn);
                        paint_focus_ring(ui, &response, 10.0, palette);
                        if response.clicked() && *tier != candidate {
                            *tier = candidate;
                            *confirm_all_armed = false;
                        }
                    }
                });

                if *tier == ClearTier::OlderThanDays {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("清理范围：")
                                .size(11.0)
                                .color(palette.warning_text),
                        );
                        for preset in CLEAR_AGE_PRESETS {
                            let selected = *age_days == preset;
                            let (fill, text_color, border) = if selected {
                                (palette.accent_fill, palette.on_accent, palette.accent_fill)
                            } else {
                                (palette.card, palette.muted, palette.border)
                            };
                            let btn = egui::Button::new(
                                RichText::new(format!("{preset} 天前"))
                                    .size(10.5)
                                    .color(text_color),
                            )
                            .fill(fill)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(8.0)
                            .min_size(Vec2::new(0.0, 20.0));
                            let response = ui.add_enabled(!clearing, btn);
                            paint_focus_ring(ui, &response, 8.0, palette);
                            if response.clicked() {
                                *age_days = preset;
                            }
                        }
                    });
                }

                ui.add_space(6.0);
                ui.label(
                    RichText::new(tier.confirm_message(*age_days))
                        .size(11.5)
                        .color(palette.warning_text),
                );
                if *tier == ClearTier::AllIncludingFavorites && *confirm_all_armed {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("请再次确认：此操作将永久删除全部记录（含收藏），无法撤销！")
                            .size(11.5)
                            .strong()
                            .color(palette.danger_text),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let confirm_label =
                            if *tier == ClearTier::AllIncludingFavorites && *confirm_all_armed {
                                "再次确认：永久清空全部"
                            } else {
                                tier.confirm_button_label()
                            };
                        let confirm_btn = ui.add_enabled(
                            !clearing,
                            egui::Button::new(
                                RichText::new(confirm_label)
                                    .size(11.5)
                                    .color(palette.on_danger),
                            )
                            .fill(palette.danger_fill)
                            .corner_radius(6.0)
                            .min_size(Vec2::new(0.0, 24.0)),
                        );
                        paint_focus_ring(ui, &confirm_btn, 6.0, palette);
                        if confirm_btn.clicked() {
                            if *tier == ClearTier::AllIncludingFavorites && !*confirm_all_armed {
                                *confirm_all_armed = true;
                            } else {
                                *confirm_all_armed = false;
                                action = Some(ClearConfirmAction::Confirm);
                            }
                        }
                        let cancel_btn = ui.add(
                            egui::Button::new(RichText::new("取消").size(11.5).color(palette.text))
                                .fill(palette.card)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(6.0)
                                .min_size(Vec2::new(0.0, 24.0)),
                        );
                        paint_focus_ring(ui, &cancel_btn, 6.0, palette);
                        if cancel_btn.clicked() {
                            *confirm_all_armed = false;
                            action = Some(ClearConfirmAction::Cancel);
                        }
                    });
                });
            });
        });
    action
}

/// 设置页「隐私与排除」分区的交互动作（绘制阶段只记录，绘制结束后统一处理）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum PrivacyPanelAction {
    SetFilter(bool),
    AddPattern(String),
    RemovePattern(usize),
    ResetDefaults,
}

/// 渲染设置页的「隐私与排除」卡片：隐私格式过滤开关与按应用排除列表。
fn render_privacy_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    config: &PrivacyConfig,
    new_pattern: &mut String,
    confirm_reset: &mut bool,
    error: Option<&str>,
) -> Option<PrivacyPanelAction> {
    let mut action = None;

    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(10.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("隐私与排除")
                    .size(13.0)
                    .strong()
                    .color(palette.text),
            );
            ui.add_space(6.0);

            let mut filter_enabled = config.filter_privacy_formats;
            if ui
                .checkbox(
                    &mut filter_enabled,
                    RichText::new("忽略带 Windows 隐私标记的内容（密码管理器推荐开启）")
                        .size(12.0)
                        .color(palette.text),
                )
                .changed()
            {
                *confirm_reset = false;
                action = Some(PrivacyPanelAction::SetFilter(filter_enabled));
            }
            ui.label(
                RichText::new(
                    "密码管理器或 Windows 标记为私密、敏感的剪贴板内容将被自动跳过，不会记录到历史中。",
                )
                .size(10.5)
                .color(palette.muted),
            );

            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "来源进程识别为尽力而为：以管理员身份运行的程序可能无法识别（此时内容会被记录）。",
                )
                .size(10.5)
                .color(palette.warning_text),
            );

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("排除的应用（{}）", config.excluded_processes.len()))
                        .size(12.0)
                        .strong()
                        .color(palette.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !*confirm_reset
                        && action_button(ui, "恢复默认", palette, palette.muted).clicked()
                    {
                        *confirm_reset = true;
                    }
                });
            });
            if *confirm_reset {
                ui.add_space(6.0);
                egui::Frame::NONE
                    .fill(palette.warning_bg)
                    .stroke(Stroke::new(1.0, palette.warning_text))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("将用默认列表替换当前所有自定义排除规则，确定继续吗？")
                                .size(11.0)
                                .color(palette.warning_text),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let confirm_reset_btn = ui.add(
                                        egui::Button::new(
                                            RichText::new("确认恢复默认")
                                                .size(11.0)
                                                .color(palette.on_danger),
                                        )
                                        .fill(palette.danger_fill)
                                        .corner_radius(6.0)
                                        .min_size(Vec2::new(0.0, 22.0)),
                                    );
                                    paint_focus_ring(ui, &confirm_reset_btn, 6.0, palette);
                                    if confirm_reset_btn.clicked() {
                                        *confirm_reset = false;
                                        action = Some(PrivacyPanelAction::ResetDefaults);
                                    }
                                    let cancel_reset_btn = ui.add(
                                        egui::Button::new(
                                            RichText::new("取消")
                                                .size(11.0)
                                                .color(palette.text),
                                        )
                                        .fill(palette.card)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .corner_radius(6.0)
                                        .min_size(Vec2::new(0.0, 22.0)),
                                    );
                                    paint_focus_ring(ui, &cancel_reset_btn, 6.0, palette);
                                    if cancel_reset_btn.clicked() {
                                        *confirm_reset = false;
                                    }
                                },
                            );
                        });
                    });
            }
            ui.label(
                RichText::new("支持大小写不敏感的可执行文件名与 * 通配符，例如 keepass.exe、vault*。")
                    .size(10.5)
                    .color(palette.muted),
            );

            ui.add_space(6.0);
            egui::Frame::NONE
                .fill(palette.field)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(8.0)
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if config.excluded_processes.is_empty() {
                        ui.label(
                            RichText::new("（空：不排除任何应用）")
                                .size(11.0)
                                .color(palette.muted),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("privacy_excluded_processes")
                        .max_height(120.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (index, pattern) in config.excluded_processes.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(pattern).size(11.5).color(palette.text),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if action_button(ui, "删除", palette, palette.muted)
                                                .clicked()
                                            {
                                                *confirm_reset = false;
                                                action = Some(PrivacyPanelAction::RemovePattern(
                                                    index,
                                                ));
                                            }
                                        },
                                    );
                                });
                            }
                        });
                });

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(new_pattern)
                        .hint_text("例如 onepassword.exe 或 vault*")
                        .desired_width((ui.available_width() - 64.0).max(80.0)),
                );
                paint_focus_ring(ui, &response, 4.0, palette);
                let submitted = response.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if action_button(ui, "添加", palette, palette.accent_text).clicked() || submitted {
                    let pattern = new_pattern.trim().to_owned();
                    if !pattern.is_empty() {
                        *confirm_reset = false;
                        action = Some(PrivacyPanelAction::AddPattern(pattern));
                    }
                }
            });

            if let Some(err) = error {
                ui.add_space(8.0);
                egui::Frame::NONE
                    .fill(palette.warning_bg)
                    .stroke(Stroke::new(1.0, palette.warning_text))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(err).size(11.0).color(palette.warning_text));
                    });
            }

            ui.add_space(6.0);
            ui.label(
                RichText::new("「暂停捕获」仅在本次运行期间生效，可通过系统托盘菜单中的「暂停捕获」切换，不会写入配置。")
                    .size(10.5)
                    .color(palette.muted),
            );
        });

    action
}

/// 设置页「快捷键与启动」分区的交互动作（绘制阶段只记录，绘制结束后统一处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyPanelAction {
    StartRecording,
    CancelRecording,
    ResetHotkey,
    ToggleAutostart(bool),
}

/// 快捷键录制器在一帧内捕获到的按键结果。
#[derive(Debug, Clone, PartialEq, Eq)]
enum HotkeyCapture {
    /// 按下纯 Esc 取消录制（不隐藏主窗口）。
    Cancelled,
    /// 捕获到合法的修饰键 + 主键组合。
    Captured(String),
    /// 捕获到非法组合（例如缺少修饰键或不支持的键位）。
    Invalid(String),
}

/// 「快捷键与启动」分区渲染所需的只读状态快照。
struct HotkeyAutostartViewModel<'a> {
    active_hotkey: String,
    hotkey_registered: bool,
    env_override: bool,
    recording_hotkey: bool,
    hotkey_error: Option<&'a str>,
    hotkey_status: Option<&'a str>,
    autostart_enabled: bool,
    autostart_task: bool,
    autostart_run: bool,
    autostart_error: Option<&'a str>,
}

/// 渲染设置页的「快捷键与启动」卡片（全局快捷键录制 + 开机自启开关）。
fn render_hotkey_autostart_card(
    ui: &mut egui::Ui,
    palette: &Palette,
    model: &HotkeyAutostartViewModel<'_>,
) -> Option<HotkeyPanelAction> {
    let mut action = None;

    // 卡片 1：全局唤起快捷键。
    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(
            1.0,
            if model.recording_hotkey {
                palette.accent_text
            } else {
                palette.border
            },
        ))
        .corner_radius(10.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("全局唤起快捷键")
                        .size(13.0)
                        .strong()
                        .color(palette.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (status_text, status_color) = if model.hotkey_registered {
                        ("已生效", palette.accent_text)
                    } else {
                        ("注册失败", palette.warning_text)
                    };
                    ui.label(RichText::new(status_text).size(11.0).color(status_color));
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new("点击下方按钮后按下新的「修饰键 + 主键」组合（如 Ctrl+Shift+V），修改后立即生效。")
                    .size(11.0)
                    .color(palette.muted),
            );

            if model.env_override {
                ui.add_space(6.0);
                egui::Frame::NONE
                    .fill(palette.field)
                    .stroke(Stroke::new(1.0, palette.accent_text))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!(
                                "当前会话的快捷键已被启动参数临时覆盖为 {}；在此保存的新快捷键将在取消临时覆盖后生效。",
                                model.active_hotkey
                            ))
                            .size(11.0)
                            .color(palette.text),
                        );
                    });
            }

            ui.add_space(8.0);
            let (box_text, box_fill, box_border) = if model.recording_hotkey {
                (
                    "请按下新的组合键…（按 Esc 取消）".to_owned(),
                    palette.card_selected,
                    palette.accent_text,
                )
            } else {
                (
                    model.active_hotkey.clone(),
                    palette.field,
                    palette.border,
                )
            };
            let record_box = ui.add_sized(
                Vec2::new(ui.available_width(), 32.0),
                egui::Button::new(RichText::new(box_text).size(13.0).strong().color(palette.text))
                    .fill(box_fill)
                    .stroke(Stroke::new(
                        if model.recording_hotkey { 1.5 } else { 1.0 },
                        box_border,
                    ))
                    .corner_radius(8.0),
            );
            paint_focus_ring(ui, &record_box, 8.0, palette);
            if record_box.clicked() {
                action = Some(if model.recording_hotkey {
                    HotkeyPanelAction::CancelRecording
                } else {
                    HotkeyPanelAction::StartRecording
                });
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if model.recording_hotkey {
                    if action_button(ui, "取消录制", palette, palette.muted).clicked() {
                        action = Some(HotkeyPanelAction::CancelRecording);
                    }
                } else if action_button(ui, "录制快捷键", palette, palette.accent_text).clicked() {
                    action = Some(HotkeyPanelAction::StartRecording);
                }
                if action_button(ui, "恢复默认 (Ctrl+Alt+V)", palette, palette.muted).clicked() {
                    action = Some(HotkeyPanelAction::ResetHotkey);
                }
            });

            if let Some(err) = model.hotkey_error {
                ui.add_space(8.0);
                egui::Frame::NONE
                    .fill(palette.warning_bg)
                    .stroke(Stroke::new(1.0, palette.warning_text))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(err).size(11.0).color(palette.warning_text));
                    });
            } else if let Some(status) = model.hotkey_status {
                ui.add_space(8.0);
                ui.label(RichText::new(status).size(11.0).color(palette.accent_text));
            }
        });

    ui.add_space(10.0);

    // 卡片 2：开机自启（计划任务 / 用户注册表双机制）。
    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(10.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("开机自启")
                    .size(13.0)
                    .strong()
                    .color(palette.text),
            );
            ui.add_space(6.0);
            let mut enabled = model.autostart_enabled;
            if ui
                .checkbox(
                    &mut enabled,
                    RichText::new("登录 Windows 时自动启动（静默驻留托盘）")
                        .size(12.0)
                        .color(palette.text),
                )
                .changed()
            {
                action = Some(HotkeyPanelAction::ToggleAutostart(enabled));
            }
            ui.add_space(4.0);
            let mechanism = match (model.autostart_task, model.autostart_run) {
                (true, true) => "已开启（系统登录项与当前用户启动项均已启用）",
                (true, false) => "已开启（由安装程序配置）",
                (false, true) => "已开启（仅对当前用户生效）",
                (false, false) => "未启用",
            };
            ui.label(
                RichText::new(format!(
                    "当前状态：{mechanism}。开启后仅对当前用户生效，无需管理员权限；关闭后会一并停用所有自动启动项。"
                ))
                .size(10.5)
                .color(palette.muted),
            );
            if let Some(err) = model.autostart_error {
                ui.add_space(8.0);
                egui::Frame::NONE
                    .fill(palette.warning_bg)
                    .stroke(Stroke::new(1.0, palette.warning_text))
                    .corner_radius(6.0)
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!("开机自启同步失败：{err}"))
                                .size(11.0)
                                .color(palette.warning_text),
                        );
                    });
            }
        });

    action
}

/// 在快捷键录制模式下检查当前帧按键，返回取消、合法组合或校验错误。
fn capture_recorded_hotkey(ctx: &egui::Context) -> Option<HotkeyCapture> {
    ctx.input(|input| {
        for event in &input.events {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = event
            {
                let has_modifier =
                    modifiers.ctrl || modifiers.alt || modifiers.shift || modifiers.mac_cmd;
                if *key == egui::Key::Escape && !has_modifier {
                    return Some(HotkeyCapture::Cancelled);
                }
                return Some(match format_recorded_hotkey(*modifiers, *key) {
                    Ok(spec) => HotkeyCapture::Captured(spec),
                    Err(err) => HotkeyCapture::Invalid(err),
                });
            }
        }
        None
    })
}

/// 将 `egui` 修饰键与主键格式化为 `global-hotkey` 规范字符串并校验。
fn format_recorded_hotkey(modifiers: egui::Modifiers, key: egui::Key) -> Result<String, String> {
    let mut parts: Vec<&'static str> = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if modifiers.mac_cmd {
        parts.push("Super");
    }
    if parts.is_empty() {
        return Err("请至少按下一个修饰键（Ctrl / Alt / Shift）加主键".to_owned());
    }
    let key_token = egui_key_to_hotkey_token(key)
        .ok_or_else(|| format!("暂不支持将该按键作为全局快捷键：{key:?}"))?;
    parts.push(key_token);
    let spec = parts.join("+");
    system::validate_user_hotkey(&spec)?;
    Ok(spec)
}

/// 把 egui 按键映射为 `global-hotkey` 可解析的键名。
fn egui_key_to_hotkey_token(key: egui::Key) -> Option<&'static str> {
    Some(match key {
        egui::Key::A => "A",
        egui::Key::B => "B",
        egui::Key::C => "C",
        egui::Key::D => "D",
        egui::Key::E => "E",
        egui::Key::F => "F",
        egui::Key::G => "G",
        egui::Key::H => "H",
        egui::Key::I => "I",
        egui::Key::J => "J",
        egui::Key::K => "K",
        egui::Key::L => "L",
        egui::Key::M => "M",
        egui::Key::N => "N",
        egui::Key::O => "O",
        egui::Key::P => "P",
        egui::Key::Q => "Q",
        egui::Key::R => "R",
        egui::Key::S => "S",
        egui::Key::T => "T",
        egui::Key::U => "U",
        egui::Key::V => "V",
        egui::Key::W => "W",
        egui::Key::X => "X",
        egui::Key::Y => "Y",
        egui::Key::Z => "Z",
        egui::Key::Num0 => "0",
        egui::Key::Num1 => "1",
        egui::Key::Num2 => "2",
        egui::Key::Num3 => "3",
        egui::Key::Num4 => "4",
        egui::Key::Num5 => "5",
        egui::Key::Num6 => "6",
        egui::Key::Num7 => "7",
        egui::Key::Num8 => "8",
        egui::Key::Num9 => "9",
        egui::Key::F1 => "F1",
        egui::Key::F2 => "F2",
        egui::Key::F3 => "F3",
        egui::Key::F4 => "F4",
        egui::Key::F5 => "F5",
        egui::Key::F6 => "F6",
        egui::Key::F7 => "F7",
        egui::Key::F8 => "F8",
        egui::Key::F9 => "F9",
        egui::Key::F10 => "F10",
        egui::Key::F11 => "F11",
        egui::Key::F12 => "F12",
        egui::Key::F13 => "F13",
        egui::Key::F14 => "F14",
        egui::Key::F15 => "F15",
        egui::Key::F16 => "F16",
        egui::Key::F17 => "F17",
        egui::Key::F18 => "F18",
        egui::Key::F19 => "F19",
        egui::Key::F20 => "F20",
        egui::Key::F21 => "F21",
        egui::Key::F22 => "F22",
        egui::Key::F23 => "F23",
        egui::Key::F24 => "F24",
        egui::Key::Space => "Space",
        egui::Key::Tab => "Tab",
        egui::Key::Enter => "Enter",
        egui::Key::Backspace => "Backspace",
        egui::Key::Insert => "Insert",
        egui::Key::Delete => "Delete",
        egui::Key::Home => "Home",
        egui::Key::End => "End",
        egui::Key::PageUp => "PageUp",
        egui::Key::PageDown => "PageDown",
        egui::Key::ArrowUp => "Up",
        egui::Key::ArrowDown => "Down",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowRight => "Right",
        egui::Key::Minus => "Minus",
        egui::Key::Equals => "Equal",
        egui::Key::OpenBracket => "BracketLeft",
        egui::Key::CloseBracket => "BracketRight",
        egui::Key::Backslash => "Backslash",
        egui::Key::Semicolon => "Semicolon",
        egui::Key::Quote => "Quote",
        egui::Key::Comma => "Comma",
        egui::Key::Period => "Period",
        egui::Key::Slash => "Slash",
        egui::Key::Backtick => "Backquote",
        _ => return None,
    })
}

fn update_banner_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    primary: bool,
) -> egui::Response {
    let (fill, text_color, border) = if primary {
        (palette.accent_fill, palette.on_accent, palette.accent_fill)
    } else {
        (palette.card, palette.text, palette.border)
    };
    let response = ui.add(
        egui::Button::new(RichText::new(label).size(11.0).color(text_color))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(6.0),
    );
    paint_focus_ring(ui, &response, 6.0, palette);
    response
}

/// 渲染设置页中的单行数字输入项。
fn render_number_field(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    id_salt: &str,
    value: &mut String,
    unit: &str,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.0).color(palette.text));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(unit).size(11.0).color(palette.muted));
            let response = ui.add(
                egui::TextEdit::singleline(value)
                    .id_salt(id_salt)
                    .desired_width(84.0)
                    .font(FontId::proportional(12.5))
                    .text_color(palette.text)
                    .frame(
                        egui::Frame::NONE
                            .fill(palette.field)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(6.0)
                            .inner_margin(Margin::symmetric(8, 4)),
                    ),
            );
            paint_focus_ring(ui, &response, 6.0, palette);
        });
    });
}

/// 将字节数格式化为人类可读的存储大小文本。
fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        "0 KB/s".to_owned()
    } else {
        format!("{}/s", format_bytes(bytes_per_sec))
    }
}

fn banner(ui: &mut egui::Ui, palette: &Palette, message: &str, action: &str) -> bool {
    let mut clicked = false;
    egui::Frame::NONE
        .fill(palette.warning_bg)
        .stroke(Stroke::new(1.0, palette.warning_text))
        .corner_radius(8.0)
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(message)
                        .size(11.0)
                        .color(palette.warning_text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let action_btn = ui.add(
                        egui::Button::new(
                            RichText::new(action).size(11.0).color(palette.on_accent),
                        )
                        .fill(palette.accent_fill)
                        .corner_radius(6.0),
                    );
                    paint_focus_ring(ui, &action_btn, 6.0, palette);
                    if action_btn.clicked() {
                        clicked = true;
                    }
                });
            });
        });
    clicked
}

/// 前 10 条可见卡片的快捷槽位数字（`1`..`9` 对应第 1..9 条，`0` 对应第 10 条）。
fn slot_badge_label(index: usize) -> Option<&'static str> {
    match index {
        0 => Some("1"),
        1 => Some("2"),
        2 => Some("3"),
        3 => Some("4"),
        4 => Some("5"),
        5 => Some("6"),
        6 => Some("7"),
        7 => Some("8"),
        8 => Some("9"),
        9 => Some("0"),
        _ => None,
    }
}

/// 计算让目标行滚入可视区域所需的垂直偏移；已在可视区域内时返回 `None`。
fn scroll_offset_for_row(
    row_index: usize,
    row_height: f32,
    spacing_y: f32,
    current_offset: f32,
    viewport_height: f32,
) -> Option<f32> {
    let stride = row_height + spacing_y;
    let row_top = row_index as f32 * stride;
    let row_bottom = row_top + row_height;
    if row_top < current_offset {
        Some(row_top.max(0.0))
    } else if row_bottom > current_offset + viewport_height {
        Some((row_bottom - viewport_height).max(0.0))
    } else {
        None
    }
}

/// 解析并消费列表键盘导航/激活/删除/收藏/快捷槽位按键；IME 组合或提交帧直接放行。
fn consume_list_keyboard_action(
    ctx: &egui::Context,
    ime_busy: bool,
    page_step: usize,
    search_focused: bool,
    non_search_focused: bool,
    query_empty: bool,
) -> Option<KeyboardAction> {
    if ime_busy {
        return None;
    }

    let allow_enter = !non_search_focused;
    let allow_bare_delete = !non_search_focused && query_empty;
    let allow_home_end = !search_focused;

    const SLOT_KEYS: [(egui::Key, usize); 10] = [
        (egui::Key::Num1, 0),
        (egui::Key::Num2, 1),
        (egui::Key::Num3, 2),
        (egui::Key::Num4, 3),
        (egui::Key::Num5, 4),
        (egui::Key::Num6, 5),
        (egui::Key::Num7, 6),
        (egui::Key::Num8, 7),
        (egui::Key::Num9, 8),
        (egui::Key::Num0, 9),
    ];

    ctx.input_mut(|input| {
        for (key, slot) in SLOT_KEYS {
            if input.consume_key(egui::Modifiers::COMMAND, key) {
                return Some(KeyboardAction::PasteSlot(slot));
            }
        }
        if input.consume_key(egui::Modifiers::COMMAND, egui::Key::D) {
            return Some(KeyboardAction::ToggleFavorite);
        }
        if input.consume_key(egui::Modifiers::SHIFT, egui::Key::F2) {
            return Some(KeyboardAction::EditSelectedNote);
        }
        if input.consume_key(egui::Modifiers::NONE, egui::Key::F2) {
            return Some(KeyboardAction::EditSelected);
        }
        if allow_enter
            && input.consume_key(
                egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                egui::Key::Enter,
            )
        {
            return Some(KeyboardAction::PasteSelectedPlainText);
        }
        if input.consume_key(
            egui::Modifiers::COMMAND.plus(egui::Modifiers::ALT),
            egui::Key::C,
        ) {
            return Some(KeyboardAction::CopySelectedPlainTextOnly);
        }
        if allow_enter && input.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter) {
            return Some(KeyboardAction::CopySelectedOnly);
        }
        if allow_enter && input.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
            return Some(KeyboardAction::PasteSelected);
        }
        if input.consume_key(egui::Modifiers::SHIFT, egui::Key::Delete) {
            return Some(KeyboardAction::DeleteSelected);
        }
        if allow_bare_delete && input.consume_key(egui::Modifiers::NONE, egui::Key::Delete) {
            return Some(KeyboardAction::DeleteSelected);
        }
        if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
            return Some(KeyboardAction::MoveSelection(1));
        }
        if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
            return Some(KeyboardAction::MoveSelection(-1));
        }
        let step = page_step.max(1) as isize;
        if input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
            return Some(KeyboardAction::MoveSelection(step));
        }
        if input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
            return Some(KeyboardAction::MoveSelection(-step));
        }
        if allow_home_end && input.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
            return Some(KeyboardAction::SelectFirst);
        }
        if allow_home_end && input.consume_key(egui::Modifiers::NONE, egui::Key::End) {
            return Some(KeyboardAction::SelectLast);
        }
        None
    })
}

/// 计算列表底栏状态文案及是否允许点击重试。
///
/// 列表已有可见条目且正在刷新第一页（搜索防抖/切换筛选/清空搜索）时，
/// 展示轻量的刷新提示，避免整页闪白到加载卡片。
fn footer_status_text(list: &ListState) -> (&'static str, bool) {
    if list.loading_first && !list.entries.is_empty() {
        ("正在更新列表…", false)
    } else if list.loading_more {
        ("正在加载更多…", false)
    } else if list.more_error.is_some() {
        ("加载更多失败，点击重试", true)
    } else if list.has_more {
        ("滚动加载更多", false)
    } else {
        ("已加载全部", false)
    }
}

fn escape_hides_window(auto_hide: bool, escape_pressed: bool) -> bool {
    auto_hide && escape_pressed
}

/// 判断当前是否允许用全局 `Ctrl+Z` 撤销删除：
/// 必须存在待删除项、不在 IME 组合/提交中，且没有其他控件占用键盘输入
/// （若仅默认聚焦的搜索框占用输入且搜索词为空，则仍允许撤销删除）。
fn should_undo_delete(
    has_pending: bool,
    wants_keyboard_input: bool,
    search_focused: bool,
    query_empty: bool,
    ime_busy: bool,
) -> bool {
    has_pending && !ime_busy && (!wants_keyboard_input || (search_focused && query_empty))
}

/// 距离撤销窗口结束的剩余秒数（向上取整，最小为 1）。
fn countdown_secs(now: Instant, until: Instant) -> u64 {
    let remaining = until.saturating_duration_since(now);
    let secs = remaining.as_secs();
    if remaining.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs.max(1)
    }
}

/// 计算倒计时下一次应唤醒重绘的等待时长：对齐到下一个整秒边界以平滑更新显示，
/// 并在到期瞬间及时触发提交。
fn next_countdown_repaint(remaining: Duration) -> Duration {
    let subsec = remaining.subsec_nanos();
    if subsec > 0 {
        Duration::from_nanos(subsec as u64)
    } else {
        Duration::from_secs(1).min(remaining)
    }
}

/// 判断当前帧是否应因失焦自动隐藏窗口（调用方只在窗口确实可见时调用）。
///
/// 规则：
/// - `--no-auto-hide` 永不自动隐藏；
/// - 窗口已聚焦时不隐藏；
/// - 本帧刚执行了程序化显示时，焦点状态尚是旧值，必须排除；
/// - 原生 OLE 拖拽进行中时不隐藏（由 `DRAGDROP_S_DROP` 单独决定是否隐藏）；
/// - 程序化显示后的抑制期内同样不隐藏，等待 winit 的 Focus 生效。
///
/// 是否“曾经聚焦过”不参与判定：窗口可能因系统拒绝前台激活而从未收到焦点，
/// 此时点击其他位置仍必须能关闭面板。
fn should_auto_hide(
    auto_hide: bool,
    focused: bool,
    shown_this_frame: bool,
    drag_active: bool,
    now: Instant,
    suppress_until: Option<Instant>,
) -> bool {
    if !auto_hide || focused || shown_this_frame || drag_active {
        return false;
    }
    !matches!(suppress_until, Some(until) if now < until)
}

#[cfg(windows)]
fn window_hwnd(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = frame.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn window_hwnd(_frame: &eframe::Frame) -> Option<isize> {
    None
}

#[cfg(test)]
mod tests {
    use super::{
        ClearConfirmAction, Filter, KeyboardAction, Margin, Palette, ROW_HEIGHT, Rect, RowAction,
        ThemeMode, Vec2, consume_list_keyboard_action, escape_hides_window, footer_status_text,
        paint_failed_image_hover_preview, paint_text_hover_preview, pos2, render_clear_confirm_bar,
        render_row, scroll_offset_for_row, should_auto_hide, slot_badge_label,
    };
    use crate::format::TimestampFormatter;
    use crate::preview::{
        SCREEN_MARGIN, TEXT_PREVIEW_MAX_CHARS, TEXT_PREVIEW_MAX_LINES, format_text_preview,
    };
    use eframe::egui::Pos2;
    use pyclip_core::HistoryEntrySummary;
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    /// 用无头 egui 在卡片上模拟一次真实左键点击（移动 → 按下 → 抬起）。
    ///
    /// `point` 接收卡片矩形并返回点击位置；返回卡片矩形与本次点击触发的行内操作。
    fn click_row(
        entry: &HistoryEntrySummary,
        point: impl Fn(Rect) -> Pos2,
    ) -> (Rect, Vec<RowAction>) {
        let (rect, actions, _) = click_row_detailed(entry, &[], point);
        (rect, actions)
    }

    fn click_row_detailed(
        entry: &HistoryEntrySummary,
        groups: &[pyclip_core::ClipGroup],
        point: impl Fn(Rect) -> Pos2,
    ) -> (Rect, Vec<RowAction>, bool) {
        let palette = Palette::for_mode(ThemeMode::Dark);
        let formatter = TimestampFormatter::now();
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
            style.spacing.button_padding = Vec2::new(10.0, 4.0);
        });
        let actions = RefCell::new(Vec::new());
        let row_rect = RefCell::new(Rect::NOTHING);

        let render = |raw: egui::RawInput| {
            actions.borrow_mut().clear();
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(palette.bg))
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                let before = ui.cursor().min;
                                let width = ui.available_width();
                                let mut drag_origin = None;
                                let _ = render_row(
                                    ui,
                                    &palette,
                                    entry,
                                    groups,
                                    0,
                                    false,
                                    &formatter,
                                    &mut actions.borrow_mut(),
                                    None,
                                    &mut drag_origin,
                                );
                                let mut rect = row_rect.borrow_mut();
                                if *rect == Rect::NOTHING {
                                    *rect =
                                        Rect::from_min_size(before, Vec2::new(width, ROW_HEIGHT));
                                }
                            });
                    });
            });
            output.drop_without_applying_deltas();
        };

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        render(input(vec![]));
        render(input(vec![]));
        let rect = *row_rect.borrow();
        let pos = point(rect);
        render(input(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]));
        render(input(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]));
        let triggered = actions.borrow().clone();
        let popup_open = egui::Popup::is_any_open(&ctx);
        (rect, triggered, popup_open)
    }

    /// 用无头 egui 把指针移到卡片上的指定位置，返回 `render_row` 报告的
    /// 悬停图片卡片矩形（仅悬停的图片卡片会返回 `Some`）。
    fn hover_row(entry: &HistoryEntrySummary, point: impl Fn(Rect) -> Pos2) -> Option<Rect> {
        let palette = Palette::for_mode(ThemeMode::Dark);
        let formatter = TimestampFormatter::now();
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
            style.spacing.button_padding = Vec2::new(10.0, 4.0);
        });
        let actions = RefCell::new(Vec::new());
        let row_rect = RefCell::new(Rect::NOTHING);
        let hovered = RefCell::new(None);

        let render = |raw: egui::RawInput| {
            actions.borrow_mut().clear();
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(palette.bg))
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                let before = ui.cursor().min;
                                let width = ui.available_width();
                                let mut drag_origin = None;
                                let result = render_row(
                                    ui,
                                    &palette,
                                    entry,
                                    &[],
                                    0,
                                    false,
                                    &formatter,
                                    &mut actions.borrow_mut(),
                                    None,
                                    &mut drag_origin,
                                );
                                *hovered.borrow_mut() = result;
                                let mut rect = row_rect.borrow_mut();
                                if *rect == Rect::NOTHING {
                                    *rect =
                                        Rect::from_min_size(before, Vec2::new(width, ROW_HEIGHT));
                                }
                            });
                    });
            });
            output.drop_without_applying_deltas();
        };

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        render(input(vec![]));
        render(input(vec![]));
        let rect = *row_rect.borrow();
        let pos = point(rect);
        render(input(vec![egui::Event::PointerMoved(pos)]));
        *hovered.borrow()
    }

    /// 长 ASCII 文本：不依赖系统中文字体，截断后的预览 Label 也铺满整行宽度。
    fn long_text_entry(id: i64) -> HistoryEntrySummary {
        let text = "The quick brown fox jumps over the lazy dog. ".repeat(6);
        let char_count = text.chars().count();
        HistoryEntrySummary {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "TEXT".to_owned(),
            preview: Some(text),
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

    fn short_text_entry(id: i64) -> HistoryEntrySummary {
        let text = "hello world".to_owned();
        let char_count = text.chars().count();
        HistoryEntrySummary {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "TEXT".to_owned(),
            preview: Some(text),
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

    fn multiline_text_entry(id: i64) -> HistoryEntrySummary {
        let text = "line 1\n\tindented line 2\nline 3";
        HistoryEntrySummary {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "TEXT".to_owned(),
            preview: Some("line 1 indented line 2 line 3".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(3),
            char_count: Some(text.chars().count()),
            image_path: None,
            first_file_path: None,
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        }
    }

    fn image_entry(id: i64) -> HistoryEntrySummary {
        HistoryEntrySummary {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "IMAGE".to_owned(),
            preview: Some("[Image]".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: None,
            char_count: None,
            image_path: Some("C:/images/img_1.png".to_owned()),
            first_file_path: None,
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        }
    }

    #[test]
    fn clicking_card_padding_pastes() {
        let entry = long_text_entry(1);
        let (_, actions) = click_row(&entry, |r| pos2(r.left() + 4.0, r.center().y));
        assert_eq!(actions, vec![RowAction::Paste(1)]);
    }

    #[test]
    fn clicking_text_labels_still_pastes() {
        // 回归：egui 默认可选中 Label 会注册 click_and_drag 盖过整行响应，
        // 修复前点在类型标签与预览文字上都不会触发回贴。
        let entry = long_text_entry(2);

        // 顶部类型标签 "TEXT" 所在位置
        let (_, actions) = click_row(&entry, |r| pos2(r.left() + 20.0, r.top() + 16.0));
        assert_eq!(actions, vec![RowAction::Paste(2)], "点类型标签应触发回贴");

        // 沿卡片中线纵向扫过（含顶部行与预览文字行），每一处都应触发回贴
        let mut offset = 2.0;
        while offset < ROW_HEIGHT - 2.0 {
            let (_, actions) = click_row(&entry, move |r| pos2(r.center().x, r.top() + offset));
            assert_eq!(
                actions,
                vec![RowAction::Paste(2)],
                "点击卡片中线 top+{offset} 未触发回贴"
            );
            offset += 2.0;
        }
    }

    #[test]
    fn clicking_image_card_thumbnail_and_text_pastes() {
        let entry = image_entry(7);
        // 缩略图
        let (_, actions) = click_row(&entry, |r| {
            pos2(r.left() + 12.0 + 22.0, r.top() + 8.0 + 22.0)
        });
        assert_eq!(actions, vec![RowAction::Paste(7)]);

        // 缩略图右侧：类型标签 "IMAGE" 与预览文字“图片 · 点击贴回原图”所在的竖线
        let mut offset = 2.0;
        while offset < ROW_HEIGHT - 2.0 {
            let (_, actions) = click_row(&entry, move |r| pos2(r.left() + 90.0, r.top() + offset));
            assert_eq!(
                actions,
                vec![RowAction::Paste(7)],
                "点击图片卡片文字区 top+{offset} 未触发回贴"
            );
            offset += 2.0;
        }
    }

    #[test]
    fn hovering_cards_reports_rect_for_images_and_truncated_or_multiline_text() {
        // 悬停在图片卡片上：返回卡片矩形（供悬停放大预览定位）。
        let image = image_entry(11);
        let card = hover_row(&image, |r| r.center()).expect("悬停图片卡片应返回卡片矩形");
        assert!((card.height() - ROW_HEIGHT).abs() < 0.01);
        assert!(card.width() > 300.0);

        // 悬停在超长截断文本卡片上：返回卡片矩形以展开文本预览。
        let long_text = long_text_entry(12);
        let text_card =
            hover_row(&long_text, |r| r.center()).expect("悬停被截断的长文本卡片应返回卡片矩形");
        assert!((text_card.height() - ROW_HEIGHT).abs() < 0.01);

        // 悬停在多行文本卡片上：返回卡片矩形以展开多行文本预览。
        let multiline = multiline_text_entry(13);
        assert!(
            hover_row(&multiline, |r| r.center()).is_some(),
            "悬停多行文本卡片应返回卡片矩形"
        );

        // 悬停在多路径文件卡片上：同样返回卡片矩形。
        let files = HistoryEntrySummary {
            id: 15,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "FILES".to_owned(),
            preview: Some("C:/a.txt C:/b.txt".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(2),
            char_count: Some(17),
            image_path: None,
            first_file_path: Some("C:/a.txt".to_owned()),
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        };
        assert!(
            hover_row(&files, |r| r.center()).is_some(),
            "悬停多行文件卡片应返回卡片矩形"
        );

        // 悬停在可完整显示的短单行文本卡片上：不触发冗余浮层。
        let short = short_text_entry(14);
        assert!(
            hover_row(&short, |r| r.center()).is_none(),
            "短单行完整显示的文本卡片不应触发悬停浮层"
        );

        // 指针在卡片外：不触发。
        assert!(hover_row(&image, |r| pos2(r.left() - 30.0, r.center().y)).is_none());
    }

    #[test]
    fn clicking_multiline_card_with_badge_and_open_overlay_still_pastes() {
        let entry = multiline_text_entry(21);
        let palette = Palette::for_mode(ThemeMode::Dark);
        let formatter = TimestampFormatter::now();
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
            style.spacing.button_padding = Vec2::new(10.0, 4.0);
        });
        let actions = RefCell::new(Vec::new());
        let row_rect = RefCell::new(Rect::NOTHING);
        let overlay_rect = RefCell::new(Rect::NOTHING);
        let formatted = format_text_preview(
            entry.preview.as_deref().unwrap_or(""),
            TEXT_PREVIEW_MAX_CHARS,
            TEXT_PREVIEW_MAX_LINES,
        );

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let render = |events: Vec<egui::Event>, show_overlay: bool| {
            actions.borrow_mut().clear();
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(palette.bg))
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                let before = ui.cursor().min;
                                let width = ui.available_width();
                                let mut drag_origin = None;
                                let hovered = render_row(
                                    ui,
                                    &palette,
                                    &entry,
                                    &[],
                                    0,
                                    false,
                                    &formatter,
                                    &mut actions.borrow_mut(),
                                    None,
                                    &mut drag_origin,
                                );
                                let mut rect = row_rect.borrow_mut();
                                if *rect == Rect::NOTHING {
                                    *rect =
                                        Rect::from_min_size(before, Vec2::new(width, ROW_HEIGHT));
                                }
                                if show_overlay {
                                    if let Some(card_rect) = hovered {
                                        *overlay_rect.borrow_mut() = paint_text_hover_preview(
                                            ui.ctx(),
                                            &palette,
                                            card_rect,
                                            &formatted,
                                        );
                                    }
                                }
                            });
                    });
            });
            output.drop_without_applying_deltas();
        };

        render(vec![], false);
        render(vec![], false);
        let rect = *row_rect.borrow();
        // 点击卡片（含浮层已打开时的前景绘制），应仍正常触发回贴。
        let click_pos = rect.center();
        render(
            vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            true,
        );
        render(
            vec![egui::Event::PointerButton {
                pos: click_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            true,
        );
        assert_eq!(*actions.borrow(), vec![RowAction::Paste(21)]);
        let panel = *overlay_rect.borrow();
        assert!(panel.width() > 0.0 && panel.height() > 0.0);
        assert!(panel.left() >= SCREEN_MARGIN);
        assert!(panel.right() <= screen.right() - SCREEN_MARGIN + 0.01);
        assert!(panel.top() >= SCREEN_MARGIN);
        assert!(panel.bottom() <= screen.bottom() - SCREEN_MARGIN + 0.01);
    }

    #[test]
    fn failed_image_hover_overlay_stays_within_viewport_bounds() {
        let palette = Palette::for_mode(ThemeMode::Dark);
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let card = Rect::from_min_size(Pos2::new(16.0, 710.0), Vec2::new(388.0, ROW_HEIGHT));
        let panel_rect = RefCell::new(Rect::NOTHING);

        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            *panel_rect.borrow_mut() = paint_failed_image_hover_preview(ui.ctx(), &palette, card);
        });
        output.drop_without_applying_deltas();

        let panel = *panel_rect.borrow();
        assert!(panel.width() >= 180.0 - 0.01);
        assert!(panel.height() > 20.0);
        assert!(panel.left() >= SCREEN_MARGIN);
        assert!(panel.right() <= screen.right() - SCREEN_MARGIN + 0.01);
        assert!(panel.top() >= SCREEN_MARGIN);
        assert!(panel.bottom() <= card.top());
    }

    #[test]
    fn every_card_point_pastes_or_triggers_only_its_button() {
        let entry = long_text_entry(3);
        let cols = 16;
        let rows = 10;
        let mut paste = 0;
        let mut favorite = 0;
        let mut edit = 0;
        let mut group_menu = 0;
        let mut delete = 0;
        for row in 0..rows {
            for col in 0..cols {
                let (_, actions, popup_open) = click_row_detailed(&entry, &[], move |r| {
                    let x = r.left() + (col as f32 + 0.5) * r.width() / cols as f32;
                    let y = r.top() + (row as f32 + 0.5) * r.height() / rows as f32;
                    pos2(x, y)
                });
                match actions.as_slice() {
                    [RowAction::Paste(id)] => {
                        assert_eq!(*id, 3);
                        paste += 1;
                    }
                    [RowAction::ToggleFavorite(id)] => {
                        assert_eq!(*id, 3);
                        favorite += 1;
                    }
                    [RowAction::Edit(id)] => {
                        assert_eq!(*id, 3);
                        edit += 1;
                    }
                    [RowAction::Delete(id)] => {
                        assert_eq!(*id, 3);
                        delete += 1;
                    }
                    [] if popup_open => {
                        group_menu += 1;
                    }
                    other => panic!(
                        "卡片 ({col}, {row}) 点击结果异常（应为回贴或按钮自身操作，且不叠加回贴）: {other:?}"
                    ),
                }
            }
        }
        assert!(
            paste > cols * rows / 2,
            "绝大多数卡片区域应触发回贴，实际 {paste}/{}",
            cols * rows
        );
        assert!(
            favorite > 0 && edit > 0 && group_menu > 0 && delete > 0,
            "网格扫描应覆盖收藏/编辑/分组/删除按钮：favorite={favorite}, edit={edit}, group_menu={group_menu}, delete={delete}"
        );
    }

    #[test]
    fn escape_hides_only_in_auto_hide_mode() {
        assert!(escape_hides_window(true, true));
        assert!(!escape_hides_window(false, true));
        assert!(!escape_hides_window(true, false));
    }

    #[test]
    fn stays_visible_after_programmatic_show() {
        let now = Instant::now();
        let suppress_until = now + Duration::from_millis(300);

        // 显示命令与本帧同帧下发：焦点仍是隐藏时的旧值 false，也不能隐藏。
        assert!(!should_auto_hide(
            true,
            false,
            true,
            false,
            now,
            Some(suppress_until)
        ));
        // 抑制期内焦点尚未稳定：保持可见。
        assert!(!should_auto_hide(
            true,
            false,
            false,
            false,
            now + Duration::from_millis(150),
            Some(suppress_until)
        ));
        // 焦点最终生效后自然不隐藏。
        assert!(!should_auto_hide(
            true,
            true,
            false,
            false,
            now + Duration::from_millis(400),
            Some(suppress_until)
        ));
    }

    #[test]
    fn hides_after_real_focus_loss() {
        let now = Instant::now();
        // 抑制期已过，用户点击了其他应用：真实失焦仍然隐藏。
        assert!(should_auto_hide(
            true,
            false,
            false,
            false,
            now + Duration::from_millis(400),
            Some(now + Duration::from_millis(300))
        ));
        // 没有任何抑制期时，失焦立即隐藏。
        assert!(should_auto_hide(true, false, false, false, now, None));
    }

    #[test]
    fn hides_even_if_window_never_received_focus() {
        // 回归：开机自启等场景下窗口可能从未收到焦点事件（例如系统拒绝前台激活），
        // 旧实现要求“曾经聚焦过”才允许自动隐藏，导致点击其他位置无法关闭面板。
        let now = Instant::now();
        assert!(should_auto_hide(true, false, false, false, now, None));
    }

    #[test]
    fn never_auto_hides_without_auto_hide() {
        let now = Instant::now();
        assert!(!should_auto_hide(false, false, false, false, now, None));
        assert!(!should_auto_hide(
            false,
            false,
            false,
            false,
            now + Duration::from_secs(10),
            Some(now)
        ));
    }

    #[test]
    fn should_auto_hide_suppresses_during_drag_and_resumes_after() {
        let now = Instant::now();
        // OLE 拖拽进行中：即使窗口失焦也不自动隐藏。
        assert!(!should_auto_hide(true, false, false, true, now, None));
        // 拖拽结束（含取消/Esc/错误复位）后：恢复正常失焦隐藏判定。
        assert!(should_auto_hide(true, false, false, false, now, None));
    }

    #[test]
    fn inline_clear_confirm_bar_supports_confirm_and_cancel() {
        let click_bar = |point: &dyn Fn(Rect) -> Pos2| -> Option<ClearConfirmAction> {
            let palette = Palette::for_mode(ThemeMode::Dark);
            let ctx = egui::Context::default();
            let bar_rect = RefCell::new(Rect::NOTHING);
            let action = RefCell::new(None);

            let render = |raw: egui::RawInput| {
                *action.borrow_mut() = None;
                let output = ctx.run_ui(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let before = ui.cursor().min;
                        let width = ui.available_width();
                        let res = render_clear_confirm_bar(ui, &palette, false);
                        let after_y = ui.cursor().min.y;
                        *action.borrow_mut() = res;
                        let mut rect = bar_rect.borrow_mut();
                        if *rect == Rect::NOTHING {
                            *rect = Rect::from_min_max(before, pos2(before.x + width, after_y));
                        }
                    });
                });
                output.drop_without_applying_deltas();
            };

            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
            let input = |events: Vec<egui::Event>| egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            render(input(vec![]));
            render(input(vec![]));
            let rect = *bar_rect.borrow();
            let pos = point(rect);
            render(input(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]));
            render(input(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]));
            *action.borrow()
        };

        let mut confirm_hits = 0usize;
        let mut cancel_hits = 0usize;
        for row in 0..8 {
            for col in 0..16 {
                let outcome = click_bar(&move |r| {
                    let x = r.left() + (col as f32 + 0.5) * r.width() / 16.0;
                    let y = r.top() + (row as f32 + 0.5) * r.height() / 8.0;
                    pos2(x, y)
                });
                match outcome {
                    Some(ClearConfirmAction::Confirm) => confirm_hits += 1,
                    Some(ClearConfirmAction::Cancel) => cancel_hits += 1,
                    None => {}
                }
            }
        }
        assert!(confirm_hits > 0, "内联确认条应可点击“确认清空”按钮");
        assert!(cancel_hits > 0, "内联确认条应可点击“取消”按钮");
    }

    fn test_app(session: Option<super::DbSession>) -> super::PyClipApp {
        super::PyClipApp {
            db_path: None,
            session,
            thumbnails: None,
            preview: None,
            hover_preview: super::HoverState::default(),
            text_preview_cache: None,
            restore_worker: None,
            restore_generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            db_open_error: None,
            list: super::ListState::new(),
            groups: Vec::new(),
            group_inline_mode: None,
            group_busy: false,
            query: String::new(),
            debounce: super::QueryDebounce::new(super::DEFAULT_DEBOUNCE),
            ime_composing: false,
            ime_commit_frame: false,
            auto_hide: true,
            theme: ThemeMode::Dark,
            font_warning: None,
            pending_focus: false,
            was_focused: false,
            was_visible: true,
            pending_shown_reset: false,
            ever_focused: true,
            suppress_auto_hide_until: None,
            drag_active: false,
            drag_attempted_origin: None,
            startup_hide_pending: false,
            window_configured: true,
            flags_reapplied: false,
            scroll_to_top: false,
            scroll_to_selected: false,
            list_scroll_offset: 0.0,
            list_visible_rows: 8,
            search_id: None,
            notice: None,
            clear_confirm_open: false,
            pending_clear_confirm: false,
            clear_tier: super::ClearTier::NonFavorites,
            clear_age_days: 30,
            clear_confirm_all_armed: false,
            clearing_history: false,
            editor: None,
            settings_open: false,
            pending_settings_open: false,
            settings_clear_expanded: false,
            saving_retention: false,
            retention_policy: pyclip_core::RetentionPolicy::default(),
            retention_form: super::RetentionForm::from_policy(
                pyclip_core::RetentionPolicy::default(),
            ),
            storage_stats: None,
            recording_hotkey: false,
            hotkey_error: None,
            hotkey_status: None,
            autostart_state: crate::system::AutostartState::default(),
            autostart_error: None,
            privacy_config: pyclip_core::PrivacyConfig::default(),
            privacy_error: None,
            privacy_new_pattern: String::new(),
            privacy_reset_confirm: false,
            pending_delete: None,
            system: None,
            updater: crate::updater::Updater::in_memory(),
            capture_paused: false,
            shutdown_done: false,
            startup_frame_logged: true,
            startup_paint_logged: true,
            startup_visible_logged: true,
            dispatched_row_actions: Vec::new(),
        }
    }

    fn seed_temp_db() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        i64,
        i64,
        String,
        String,
    ) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let db_path = dir.path().join("clipboard.db");
        let db = pyclip_core::Db::open(&db_path).expect("打开测试数据库失败");
        let images = pyclip_core::ImageStore::from_db_path(&db_path);

        let text_id = db
            .add_entry(
                "TEXT",
                "keep me safe",
                "h-text-1",
                Some("keep me safe"),
                None,
            )
            .expect("写入文本记录失败");
        db.toggle_favorite(text_id).expect("收藏文本记录失败");

        let rgba = vec![200u8; 4 * 4 * 4];
        let image =
            pyclip_core::image::process_image(&db, &images, 4, 4, &rgba).expect("写入图片记录失败");
        let thumb = image.thumbnail_path.expect("图片应生成缩略图");
        (dir, db_path, text_id, image.id, image.content, thumb)
    }

    fn load_all_from_db(
        db_path: &std::path::Path,
        allowed_ids: &[i64],
    ) -> Vec<HistoryEntrySummary> {
        let db = pyclip_core::Db::open(db_path).expect("重新打开测试数据库失败");
        let mut entries = db
            .get_history_summaries(pyclip_core::HistoryFilter::All, None, 50, 0)
            .expect("读取历史失败");
        // 监听线程启动瞬间可能已把真实系统剪贴板写入临时库，只保留种子记录保证测试确定。
        entries.retain(|entry| allowed_ids.contains(&entry.id));
        entries
    }

    #[test]
    fn pending_delete_can_be_undone_and_preserves_db_and_image_files() {
        let (_dir, db_path, text_id, image_id, img_path, thumb_path) = seed_temp_db();
        let ctx = egui::Context::default();
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        // 测试直接注入列表数据，停掉监听线程避免真实系统剪贴板被异步写入临时库导致偶发失败。
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
        let original_ids: Vec<i64> = app.list.entries.iter().map(|e| e.id).collect();
        let image_pos = app
            .list
            .entries
            .iter()
            .position(|e| e.id == image_id)
            .expect("列表应包含图片项");

        let now = Instant::now();
        app.schedule_delete_at(&ctx, image_id, now);

        // 卡片立即隐藏，但数据库行和磁盘图片/缩略图文件均未被删除。
        assert!(app.list.entries.iter().all(|e| e.id != image_id));
        assert!(app.pending_delete.is_some());
        assert_eq!(
            app.notice.as_ref().and_then(|n| n.action),
            Some(super::NoticeAction::UndoDelete)
        );
        assert!(
            std::path::Path::new(&img_path).exists(),
            "撤销窗口内原图不应被删除"
        );
        assert!(
            std::path::Path::new(&thumb_path).exists(),
            "撤销窗口内缩略图不应被删除"
        );
        assert!(
            pyclip_core::Db::open(&db_path)
                .unwrap()
                .get_by_id(image_id)
                .unwrap()
                .is_some(),
            "撤销窗口内数据库行不应被删除"
        );

        // 撤销后恢复到原索引，且超过 5 秒后也不会再触发删除。
        app.undo_pending_delete();
        assert!(app.pending_delete.is_none());
        assert!(app.notice.is_none());
        assert_eq!(
            app.list.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            original_ids
        );
        assert_eq!(
            app.list.entries[image_pos].image_path.as_deref(),
            Some(img_path.as_str())
        );
        assert_eq!(
            app.list.entries[image_pos].thumbnail_path.as_deref(),
            Some(thumb_path.as_str())
        );

        app.expire_notice_at(
            &ctx,
            now + super::UNDO_DELETE_WINDOW + Duration::from_secs(1),
        );
        app.shutdown("测试结束");

        let db = pyclip_core::Db::open(&db_path).unwrap();
        assert!(db.get_by_id(image_id).unwrap().is_some());
        assert!(db.get_by_id(text_id).unwrap().is_some());
        assert!(std::path::Path::new(&img_path).exists());
        assert!(std::path::Path::new(&thumb_path).exists());
    }

    #[test]
    fn pending_delete_commits_after_five_seconds_and_removes_db_and_files() {
        let (_dir, db_path, text_id, image_id, img_path, thumb_path) = seed_temp_db();
        let ctx = egui::Context::default();
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        // 测试直接注入列表数据，停掉监听线程避免真实系统剪贴板被异步写入临时库导致偶发失败。
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);

        let now = Instant::now();
        app.schedule_delete_at(&ctx, image_id, now);

        // 4 秒时仍未到期，不提交删除。
        app.expire_notice_at(&ctx, now + Duration::from_secs(4));
        assert!(app.pending_delete.is_some());
        assert!(std::path::Path::new(&img_path).exists());
        assert!(std::path::Path::new(&thumb_path).exists());

        // 5 秒到期后提交 DbRequest::Delete。
        app.expire_notice_at(&ctx, now + super::UNDO_DELETE_WINDOW);
        assert!(app.pending_delete.is_none());
        assert!(app.notice.is_none());

        // 关闭会话等待查询线程处理完队列并落盘。
        app.shutdown("测试结束");

        let db = pyclip_core::Db::open(&db_path).unwrap();
        assert!(
            db.get_by_id(image_id).unwrap().is_none(),
            "到期后数据库行应被删除"
        );
        assert!(
            !std::path::Path::new(&img_path).exists(),
            "到期后原图应被删除"
        );
        assert!(
            !std::path::Path::new(&thumb_path).exists(),
            "到期后缩略图应被删除"
        );
    }

    #[test]
    fn deleting_second_item_flushes_first_pending_delete() {
        let (_dir, db_path, text_id, image_id, img_path, thumb_path) = seed_temp_db();
        let ctx = egui::Context::default();
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        // 测试直接注入列表数据，停掉监听线程避免真实系统剪贴板被异步写入临时库导致偶发失败。
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);

        let now = Instant::now();
        app.schedule_delete_at(&ctx, image_id, now);
        assert_eq!(
            app.pending_delete.as_ref().map(|p| p.entry.id),
            Some(image_id)
        );

        // 删除第二条时，第一条待删除项立即提交，待删除状态切换为第二条。
        app.schedule_delete_at(&ctx, text_id, now + Duration::from_secs(1));
        assert_eq!(
            app.pending_delete.as_ref().map(|p| p.entry.id),
            Some(text_id)
        );

        // 撤销第二条后，第二条恢复且保留收藏状态，第一条已被提交删除。
        app.undo_pending_delete();
        assert_eq!(app.list.entries.len(), 1);
        assert_eq!(app.list.entries[0].id, text_id);
        assert!(app.list.entries[0].is_favorite);

        app.shutdown("测试结束");

        let db = pyclip_core::Db::open(&db_path).unwrap();
        assert!(
            db.get_by_id(image_id).unwrap().is_none(),
            "第一条应已提交删除"
        );
        assert!(!std::path::Path::new(&img_path).exists());
        assert!(!std::path::Path::new(&thumb_path).exists());
        let restored = db.get_by_id(text_id).unwrap().expect("第二条已撤销应保留");
        assert!(restored.is_favorite);
    }

    #[test]
    fn hide_window_reload_and_shutdown_flush_pending_delete() {
        // 1) 隐藏窗口立即提交
        {
            let (_dir, db_path, text_id, image_id, _, _) = seed_temp_db();
            let ctx = egui::Context::default();
            let mut session = super::DbSession::open(&db_path, &ctx).unwrap();
            session.stop_monitor();
            let mut app = test_app(Some(session));
            app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
            app.schedule_delete_at(&ctx, text_id, Instant::now());
            app.hide_window(&ctx);
            assert!(app.pending_delete.is_none());
            app.shutdown("hide test");
            assert!(
                pyclip_core::Db::open(&db_path)
                    .unwrap()
                    .get_by_id(text_id)
                    .unwrap()
                    .is_none()
            );
        }

        // 2) 重新加载/切换筛选立即提交
        {
            let (_dir, db_path, text_id, image_id, _, _) = seed_temp_db();
            let ctx = egui::Context::default();
            let mut session = super::DbSession::open(&db_path, &ctx).unwrap();
            session.stop_monitor();
            let mut app = test_app(Some(session));
            app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
            app.schedule_delete_at(&ctx, text_id, Instant::now());
            app.reload_first(true);
            assert!(app.pending_delete.is_none());
            app.shutdown("reload test");
            assert!(
                pyclip_core::Db::open(&db_path)
                    .unwrap()
                    .get_by_id(text_id)
                    .unwrap()
                    .is_none()
            );
        }

        // 3) 退出清理立即提交并在关闭线程前完成删库与删文件
        {
            let (_dir, db_path, text_id, image_id, img_path, thumb_path) = seed_temp_db();
            let ctx = egui::Context::default();
            let mut session = super::DbSession::open(&db_path, &ctx).unwrap();
            session.stop_monitor();
            let mut app = test_app(Some(session));
            app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
            app.schedule_delete_at(&ctx, image_id, Instant::now());
            app.shutdown("quit test");
            assert!(app.pending_delete.is_none());
            assert!(
                pyclip_core::Db::open(&db_path)
                    .unwrap()
                    .get_by_id(image_id)
                    .unwrap()
                    .is_none()
            );
            assert!(!std::path::Path::new(&img_path).exists());
            assert!(!std::path::Path::new(&thumb_path).exists());
        }
    }

    #[test]
    fn background_pages_filter_out_pending_delete_id_while_preserving_has_more() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        let (generation, _, _) = app.list.begin_first();
        app.list.entries = vec![long_text_entry(1), long_text_entry(2), long_text_entry(3)];
        app.schedule_delete_at(&ctx, 2, Instant::now());

        // 满页 50 条的 FirstPage 包含待删除项 id=2：应过滤掉 id=2，但 has_more 仍为 true。
        let full_page: Vec<HistoryEntrySummary> =
            (1..=crate::list::PAGE_SIZE).map(long_text_entry).collect();
        app.handle_event(
            &ctx,
            super::AppEvent::FirstPage {
                generation,
                result: Ok(full_page),
            },
        );
        assert!(app.list.has_more, "过滤待删除项不应破坏满页 has_more 判断");
        assert!(app.list.entries.iter().all(|e| e.id != 2));

        // 后续 MorePage 即使包含 id=2 也应被过滤。
        app.handle_event(
            &ctx,
            super::AppEvent::MorePage {
                generation,
                offset: 50,
                result: Ok(vec![long_text_entry(2), long_text_entry(100)]),
            },
        );
        assert!(app.list.entries.iter().all(|e| e.id != 2));
        assert!(app.list.entries.iter().any(|e| e.id == 100));
    }

    #[test]
    fn ctrl_z_undoes_pending_delete_when_search_is_empty_or_unfocused() {
        // 无控件占用输入时允许撤销。
        assert!(super::should_undo_delete(true, false, false, false, false));
        assert!(!super::should_undo_delete(false, false, false, true, false));
        // 搜索框聚焦且查询为空时允许撤销。
        assert!(super::should_undo_delete(true, true, true, true, false));
        // 搜索框聚焦且查询非空时放行给文本框撤销。
        assert!(!super::should_undo_delete(true, true, true, false, false));
        // 其他控件占用输入时不允许撤销。
        assert!(!super::should_undo_delete(true, true, false, true, false));
        // IME 组合/提交期间不允许撤销。
        assert!(!super::should_undo_delete(true, false, false, true, true));
        assert!(!super::should_undo_delete(true, true, true, true, true));

        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut app = test_app(None);
        app.list.entries = vec![long_text_entry(1), long_text_entry(2)];
        app.list.select_index(0);
        app.schedule_delete_at(&ctx, 1, Instant::now());
        app.query = "abc".to_owned();
        app.pending_focus = true;

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let run_frame = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                let ui_ctx = ui.ctx().clone();
                app.handle_input(&ui_ctx);
                egui::CentralPanel::default().show(ui, |ui| {
                    app.render_search(ui, &palette, &ui_ctx);
                });
            });
            output.drop_without_applying_deltas();
        };

        // 首帧让搜索框获得焦点。
        run_frame(&mut app, vec![]);
        assert!(ctx.egui_wants_keyboard_input(), "搜索框应已获得焦点");

        let ctrl_z = vec![egui::Event::Key {
            key: egui::Key::Z,
            physical_key: Some(egui::Key::Z),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }];

        // 搜索框聚焦且有非空文本时按 Ctrl+Z，不应拦截撤销删除。
        run_frame(&mut app, ctrl_z.clone());
        assert!(
            app.pending_delete.is_some(),
            "搜索框非空编辑时 Ctrl+Z 不应撤销删除"
        );

        // 搜索框聚焦但查询为空时按 Ctrl+Z，应撤销删除、恢复条目并重新选中与滚动。
        app.query.clear();
        app.scroll_to_selected = false;
        run_frame(&mut app, ctrl_z.clone());
        assert!(
            app.pending_delete.is_none(),
            "搜索框为空且默认聚焦时 Ctrl+Z 应撤销删除"
        );
        assert_eq!(app.list.entries.len(), 2);
        assert_eq!(app.list.entries[0].id, 1);
        assert_eq!(app.list.selected_index(), Some(0));
        assert!(app.scroll_to_selected, "撤销删除后应滚动到恢复的选中行");

        // 搜索框有非空文本但点击搜索框外失焦后，按 Ctrl+Z 仍应撤销删除。
        app.query = "abc".to_owned();
        app.list.select_index(1);
        app.schedule_delete_at(&ctx, 2, Instant::now());
        assert_eq!(
            app.list.selected_index(),
            Some(0),
            "删除末行后选中应收敛到前一行"
        );
        run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(pos2(200.0, 400.0)),
                egui::Event::PointerButton {
                    pos: pos2(200.0, 400.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run_frame(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: pos2(200.0, 400.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!ctx.egui_wants_keyboard_input(), "点击空白处后搜索框应失焦");

        app.scroll_to_selected = false;
        run_frame(&mut app, ctrl_z);
        assert!(app.pending_delete.is_none(), "非编辑态 Ctrl+Z 应撤销删除");
        assert_eq!(app.list.entries.len(), 2);
        assert_eq!(app.list.selected_index(), Some(1));
        assert_eq!(app.list.selected_id(), Some(2));
        assert!(app.scroll_to_selected);
    }

    #[test]
    fn undo_banner_button_click_restores_entry() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut app = test_app(None);
        app.list.entries = vec![long_text_entry(10), long_text_entry(20)];
        app.schedule_delete_at(&ctx, 10, Instant::now());

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let banner_rect = RefCell::new(Rect::NOTHING);

        let mut render = |events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            let top = ui.cursor().min;
                            let width = ui.available_width();
                            app.render_notice(ui, &palette);
                            let bottom = ui.cursor().min.y;
                            if *banner_rect.borrow() == Rect::NOTHING && bottom > top.y {
                                *banner_rect.borrow_mut() =
                                    Rect::from_min_max(top, pos2(top.x + width, bottom));
                            }
                        });
                });
            });
            output.drop_without_applying_deltas();
        };

        render(vec![]);
        render(vec![]);
        let rect = *banner_rect.borrow();
        assert!(rect.height() > 16.0, "撤销横幅应渲染出非空高度");

        // 点击右侧“撤销 (Ctrl+Z)”按钮区域。
        let undo_pos = pos2(rect.right() - 28.0, rect.center().y + 3.0);
        render(vec![
            egui::Event::PointerMoved(undo_pos),
            egui::Event::PointerButton {
                pos: undo_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        render(vec![egui::Event::PointerButton {
            pos: undo_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);

        assert!(app.pending_delete.is_none(), "点击撤销按钮应取消待删除");
        assert!(app.notice.is_none(), "点击撤销按钮应隐藏横幅");
        assert_eq!(
            app.list.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![10, 20]
        );
    }

    #[test]
    fn countdown_helpers_compute_seconds_and_repaint_boundaries() {
        let base = Instant::now();
        let until = base + Duration::from_secs(5);
        assert_eq!(super::countdown_secs(base, until), 5);
        assert_eq!(
            super::countdown_secs(base + Duration::from_millis(200), until),
            5
        );
        assert_eq!(
            super::countdown_secs(base + Duration::from_secs(1), until),
            4
        );
        assert_eq!(
            super::countdown_secs(base + Duration::from_millis(4500), until),
            1
        );
        assert_eq!(super::countdown_secs(until, until), 1);

        assert_eq!(
            super::next_countdown_repaint(Duration::from_secs(5)),
            Duration::from_secs(1)
        );
        assert_eq!(
            super::next_countdown_repaint(Duration::from_millis(4800)),
            Duration::from_millis(800)
        );
        assert_eq!(
            super::next_countdown_repaint(Duration::from_millis(300)),
            Duration::from_millis(300)
        );
    }

    #[test]
    fn delete_and_favorite_buttons_have_explicit_horizontal_gap() {
        let entry = long_text_entry(42);
        // 沿顶部按钮中心横线以 1px 步长扫描，确认删除与收藏按钮之间存在明显安全间距。
        let mut fav_max_x: Option<f32> = None;
        let mut del_min_x: Option<f32> = None;
        let (rect, _) = click_row(&entry, |r| r.center());
        let y = rect.top() + 18.0;
        let mut x = rect.left() + 100.0;
        while x < rect.right() {
            let (_, actions) = click_row(&entry, move |_| pos2(x, y));
            match actions.as_slice() {
                [RowAction::ToggleFavorite(_)] => {
                    fav_max_x = Some(fav_max_x.map_or(x, |cur| cur.max(x)));
                }
                [RowAction::Delete(_)] => {
                    del_min_x = Some(del_min_x.map_or(x, |cur| cur.min(x)));
                }
                _ => {}
            }
            x += 1.0;
        }
        let fav_right = fav_max_x.expect("应扫描到收藏按钮");
        let del_left = del_min_x.expect("应扫描到删除按钮");
        let gap = del_left - fav_right;
        assert!(
            gap >= super::DELETE_FAVORITE_GAP + 4.0,
            "收藏与删除按钮间距过小: gap={gap}px"
        );
    }
    #[test]
    fn slot_badge_maps_first_ten_rows_to_1_through_0() {
        let labels: Vec<Option<&str>> = (0..12).map(slot_badge_label).collect();
        assert_eq!(
            labels,
            vec![
                Some("1"),
                Some("2"),
                Some("3"),
                Some("4"),
                Some("5"),
                Some("6"),
                Some("7"),
                Some("8"),
                Some("9"),
                Some("0"),
                None,
                None,
            ]
        );
    }

    #[test]
    fn scroll_offset_keeps_selected_row_in_viewport() {
        let row_h = 68.0;
        let spacing = 8.0;
        let viewport = 300.0;

        // 第 0 行在偏移 0 时已可见。
        assert_eq!(
            scroll_offset_for_row(0, row_h, spacing, 0.0, viewport),
            None
        );
        // 第 5 行超出底部（top=380, bottom=448 > 300），应滚到 148。
        assert_eq!(
            scroll_offset_for_row(5, row_h, spacing, 0.0, viewport),
            Some(148.0)
        );
        // 第 1 行在当前偏移 200 之上（top=76 < 200），应滚回 76。
        assert_eq!(
            scroll_offset_for_row(1, row_h, spacing, 200.0, viewport),
            Some(76.0)
        );
    }

    fn run_key_frame(
        key: egui::Key,
        modifiers: egui::Modifiers,
        ime_busy: bool,
        page_step: usize,
        search_focused: bool,
        query_empty: bool,
    ) -> (Option<KeyboardAction>, bool) {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let mut action = None;
        let mut key_still_present = false;
        let output = ctx.run_ui(raw, |ui| {
            action = consume_list_keyboard_action(
                ui.ctx(),
                ime_busy,
                page_step,
                search_focused,
                false,
                query_empty,
            );
            key_still_present = ui.ctx().input(|input| input.key_pressed(key));
        });
        output.drop_without_applying_deltas();
        (action, key_still_present)
    }

    #[test]
    fn keyboard_shortcuts_dispatch_navigation_paste_copy_delete_and_slots() {
        assert_eq!(
            run_key_frame(
                egui::Key::ArrowDown,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::MoveSelection(1))
        );
        assert_eq!(
            run_key_frame(
                egui::Key::ArrowUp,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::MoveSelection(-1))
        );
        assert_eq!(
            run_key_frame(
                egui::Key::PageDown,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::MoveSelection(6))
        );
        assert_eq!(
            run_key_frame(
                egui::Key::PageUp,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::MoveSelection(-6))
        );
        assert_eq!(
            run_key_frame(
                egui::Key::Home,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::SelectFirst)
        );
        assert_eq!(
            run_key_frame(
                egui::Key::End,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::SelectLast)
        );
        assert_eq!(
            run_key_frame(
                egui::Key::Enter,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::PasteSelected)
        );
        assert_eq!(
            run_key_frame(
                egui::Key::Enter,
                egui::Modifiers::SHIFT,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::CopySelectedOnly)
        );
        assert_eq!(
            run_key_frame(
                egui::Key::Delete,
                egui::Modifiers::SHIFT,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::DeleteSelected)
        );
        // 搜索框聚焦时，Shift+Delete 仍允许直接删除选中条目。
        let (action, still_present) = run_key_frame(
            egui::Key::Delete,
            egui::Modifiers::SHIFT,
            false,
            6,
            true,
            false,
        );
        assert_eq!(action, Some(KeyboardAction::DeleteSelected));
        assert!(!still_present, "Shift+Delete 应由列表消费以删除选中条目");
        // Ctrl+D 触发收藏切换。
        assert_eq!(
            run_key_frame(
                egui::Key::D,
                egui::Modifiers::COMMAND,
                false,
                6,
                true,
                false
            )
            .0,
            Some(KeyboardAction::ToggleFavorite)
        );
        // 搜索框非空时，单独 Delete 留给搜索框编辑。
        assert_eq!(
            run_key_frame(
                egui::Key::Delete,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            None
        );
        // 搜索框为空且未聚焦时，单独 Delete 删除选中行。
        assert_eq!(
            run_key_frame(
                egui::Key::Delete,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                true
            )
            .0,
            Some(KeyboardAction::DeleteSelected)
        );
        // Ctrl+1..0 映射到槽位 0..9。
        assert_eq!(
            run_key_frame(
                egui::Key::Num1,
                egui::Modifiers::COMMAND,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::PasteSlot(0))
        );
        assert_eq!(
            run_key_frame(
                egui::Key::Num0,
                egui::Modifiers::COMMAND,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::PasteSlot(9))
        );
    }

    #[test]
    fn ime_composition_passes_arrow_and_enter_keys_through() {
        let (action, still_present) = run_key_frame(
            egui::Key::Enter,
            egui::Modifiers::NONE,
            true,
            6,
            false,
            true,
        );
        assert_eq!(action, None);
        assert!(still_present, "IME 组合/提交期间 Enter 必须透传给输入法");

        let (action, still_present) = run_key_frame(
            egui::Key::ArrowDown,
            egui::Modifiers::NONE,
            true,
            6,
            false,
            true,
        );
        assert_eq!(action, None);
        assert!(still_present, "IME 组合/提交期间方向键必须透传给输入法");
    }

    #[test]
    fn home_and_end_pass_through_when_search_focused_with_text() {
        // 搜索框聚焦（无论空或非空）：Home / End 不应被列表导航吞掉，应留给 TextEdit 原生移动光标。
        for query_empty in [false, true] {
            for key in [egui::Key::Home, egui::Key::End] {
                let (action, still_present) =
                    run_key_frame(key, egui::Modifiers::NONE, false, 6, true, query_empty);
                assert_eq!(action, None);
                assert!(
                    still_present,
                    "搜索框聚焦时（query_empty={query_empty}）{key:?} 必须透传给 TextEdit"
                );
            }
        }

        // 搜索框未聚焦：Home / End 跳转到列表首尾。
        assert_eq!(
            run_key_frame(
                egui::Key::Home,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::SelectFirst)
        );
        assert_eq!(
            run_key_frame(
                egui::Key::End,
                egui::Modifiers::NONE,
                false,
                6,
                false,
                false
            )
            .0,
            Some(KeyboardAction::SelectLast)
        );
    }

    #[test]
    fn f2_and_shift_f2_trigger_edit_and_edit_note() {
        assert_eq!(
            run_key_frame(egui::Key::F2, egui::Modifiers::NONE, false, 6, true, false).0,
            Some(KeyboardAction::EditSelected)
        );
        assert_eq!(
            run_key_frame(egui::Key::F2, egui::Modifiers::SHIFT, false, 6, true, false).0,
            Some(KeyboardAction::EditSelectedNote)
        );
    }

    #[test]
    fn handle_input_flushes_pending_search_on_enter_and_blocks_stale_paste() {
        let ctx = egui::Context::default();
        let run_key = |app: &mut super::PyClipApp, key: egui::Key, modifiers: egui::Modifiers| {
            let raw = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                app.handle_input(ui.ctx());
            });
            output.drop_without_applying_deltas();
        };

        // 场景 1：防抖未到期时按 Enter，立即冲刷搜索词并触发 reload_first(true)，不得粘贴旧条目。
        let mut app = test_app(None);
        app.list.entries = vec![image_entry(1), image_entry(2)];
        app.list.select_index(0);
        let gen_before = app.list.generation;
        app.query = "needle".to_owned();
        app.debounce.note_change(&app.query, Instant::now());

        run_key(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
        assert!(!app.debounce.has_pending(), "Enter 应立即冲刷防抖");
        assert_eq!(app.list.query, "needle", "Enter 应提交当前搜索词");
        assert!(
            app.list.generation > gen_before,
            "Enter 应触发 reload_first"
        );
        assert!(
            app.list.entries.is_empty(),
            "reload_first(true) 应清空旧列表"
        );
        assert!(
            app.dispatched_row_actions.is_empty(),
            "防抖待触发时按 Enter 不得派发粘贴操作"
        );

        // 场景 2：防抖未到期时按 Shift+Enter，同样冲刷搜索词而不复制旧条目。
        let mut app = test_app(None);
        app.list.entries = vec![image_entry(1), image_entry(2)];
        app.list.select_index(0);
        let gen_before = app.list.generation;
        app.query = "shift".to_owned();
        app.debounce.note_change(&app.query, Instant::now());

        run_key(&mut app, egui::Key::Enter, egui::Modifiers::SHIFT);
        assert!(!app.debounce.has_pending());
        assert_eq!(app.list.query, "shift");
        assert!(app.list.generation > gen_before);
        assert!(app.dispatched_row_actions.is_empty());

        // 场景 3：防抖待触发时按 Ctrl+1，与 Enter 一致先冲刷搜索词并重查，不得粘贴旧槽位。
        let mut app = test_app(None);
        app.list.entries = vec![image_entry(10), image_entry(20)];
        app.list.select_index(0);
        let gen_before = app.list.generation;
        app.query = "pending".to_owned();
        app.debounce.note_change(&app.query, Instant::now());
        run_key(&mut app, egui::Key::Num1, egui::Modifiers::COMMAND);
        assert!(!app.debounce.has_pending(), "Ctrl+1 应立即冲刷防抖");
        assert_eq!(app.list.query, "pending", "Ctrl+1 应提交当前搜索词");
        assert!(
            app.list.generation > gen_before,
            "Ctrl+1 应触发 reload_first"
        );
        assert!(
            app.list.entries.is_empty(),
            "reload_first(true) 应清空旧列表"
        );
        assert!(
            app.dispatched_row_actions.is_empty(),
            "防抖待触发时 Ctrl+1 不得粘贴旧条目"
        );

        // 场景 4：list.loading_first 为 true 时，Enter / Shift+Enter / Ctrl+1 均被拦截，不派发粘贴。
        let mut app = test_app(None);
        app.list.entries = vec![image_entry(10), image_entry(20)];
        app.list.select_index(0);
        app.query = "loaded".to_owned();
        app.list.query = "loaded".to_owned();
        app.list.loading_first = true;
        let gen_before = app.list.generation;

        run_key(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
        run_key(&mut app, egui::Key::Enter, egui::Modifiers::SHIFT);
        run_key(&mut app, egui::Key::Num2, egui::Modifiers::COMMAND);
        assert_eq!(
            app.list.generation, gen_before,
            "首屏加载中按 Enter 不应重复触发 reload_first"
        );
        assert!(
            app.dispatched_row_actions.is_empty(),
            "首屏加载中不得派发任何粘贴操作"
        );

        // 场景 5：加载完成且 query == list.query 后，Enter / Shift+Enter / Ctrl+2 正常派发对应动作。
        app.list.loading_first = false;
        run_key(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
        run_key(&mut app, egui::Key::Enter, egui::Modifiers::SHIFT);
        run_key(&mut app, egui::Key::Num2, egui::Modifiers::COMMAND);
        assert_eq!(
            app.dispatched_row_actions,
            vec![
                RowAction::PasteAuto(10),
                RowAction::Paste(10),
                RowAction::PasteAuto(20),
            ]
        );

        // 场景 6：首屏加载中按 Delete 不得删除尚未刷新完成的旧行；加载完成后恢复。
        let mut app = test_app(None);
        app.list.entries = vec![image_entry(10), image_entry(20)];
        app.list.select_index(0);
        app.list.loading_first = true;

        run_key(&mut app, egui::Key::Delete, egui::Modifiers::NONE);
        assert!(
            app.dispatched_row_actions.is_empty(),
            "首屏加载中不得删除旧行"
        );

        app.list.loading_first = false;
        run_key(&mut app, egui::Key::Delete, egui::Modifiers::NONE);
        assert_eq!(app.dispatched_row_actions, vec![RowAction::Delete(10)]);
    }

    #[test]
    fn clear_search_resets_query_debounce_focus_and_keeps_rows_during_reload() {
        let (_dir, db_path, text_id, image_id, _, _) = seed_temp_db();
        let ctx = egui::Context::default();
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
        app.list.filter = crate::list::Filter::Text;
        app.query = "hello".to_owned();
        app.list.query = "hello".to_owned();
        app.debounce.note_change("hello", Instant::now());
        let gen_before = app.list.generation;

        app.clear_search();

        assert!(app.query.is_empty());
        assert!(app.list.query.is_empty());
        assert!(!app.debounce.has_pending());
        assert!(app.pending_focus);
        assert_eq!(app.list.filter, crate::list::Filter::Text);
        assert_eq!(app.list.generation, gen_before + 1);
        assert!(app.list.loading_first);
        assert_eq!(app.list.entries.len(), 2);

        app.shutdown("clear_search test");
    }

    #[test]
    fn search_bar_inline_clear_button_resets_query_and_keeps_focus() {
        let (_dir, db_path, text_id, image_id, _, _) = seed_temp_db();
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);
        app.query = "hello".to_owned();
        app.list.query = "hello".to_owned();
        app.debounce.note_change("hello", Instant::now());

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let bar_rect = RefCell::new(Rect::NOTHING);

        let render = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                let ui_ctx = ui.ctx().clone();
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            let top = ui.cursor().min;
                            let width = ui.available_width();
                            app.render_search(ui, &palette, &ui_ctx);
                            let bottom = ui.cursor().min.y;
                            if *bar_rect.borrow() == Rect::NOTHING && bottom > top.y {
                                *bar_rect.borrow_mut() =
                                    Rect::from_min_max(top, pos2(top.x + width, bottom));
                            }
                        });
                });
            });
            output.drop_without_applying_deltas();
        };

        render(&mut app, vec![]);
        render(&mut app, vec![]);
        let rect = *bar_rect.borrow();
        let clear_pos = pos2(rect.right() - 18.0, rect.center().y);
        let gen_before = app.list.generation;

        render(
            &mut app,
            vec![
                egui::Event::PointerMoved(clear_pos),
                egui::Event::PointerButton {
                    pos: clear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        render(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: clear_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        assert!(app.query.is_empty(), "点击搜索栏内联清空按钮应清空输入框");
        assert!(app.list.query.is_empty(), "应同步清空生效搜索词");
        assert!(!app.debounce.has_pending(), "应取消待触发防抖");
        assert_eq!(app.list.generation, gen_before + 1, "应立即触发重新加载");
        assert!(app.list.loading_first);
        assert_eq!(app.list.entries.len(), 2, "重新加载期间应保留已有可见行");
        let search_id = app.search_id.expect("应记录搜索框 Id");
        assert!(
            ctx.memory(|m| m.has_focus(search_id)),
            "点击内联清空按钮后应保持搜索框聚焦"
        );

        app.shutdown("inline search clear test");
    }

    #[test]
    fn empty_search_card_clear_button_resets_query_and_reloads() {
        let (_dir, db_path, _, _, _, _) = seed_temp_db();
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.query = "no-such-item".to_owned();
        app.list.query = "no-such-item".to_owned();
        app.list.entries.clear();
        app.debounce.note_change("no-such-item", Instant::now());

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let card_rect = RefCell::new(Rect::NOTHING);

        let render = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                let ui_ctx = ui.ctx().clone();
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            let top = ui.cursor().min;
                            let width = ui.available_width();
                            app.render_body(ui, &palette, &ui_ctx);
                            let bottom = ui.cursor().min.y;
                            if *card_rect.borrow() == Rect::NOTHING && bottom > top.y {
                                *card_rect.borrow_mut() =
                                    Rect::from_min_max(top, pos2(top.x + width, bottom));
                            }
                        });
                });
            });
            output.drop_without_applying_deltas();
        };

        render(&mut app, vec![]);
        render(&mut app, vec![]);
        let rect = *card_rect.borrow();
        let button_pos = pos2(rect.center().x, rect.bottom() - 30.0);
        let gen_before = app.list.generation;

        render(
            &mut app,
            vec![
                egui::Event::PointerMoved(button_pos),
                egui::Event::PointerButton {
                    pos: button_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        render(
            &mut app,
            vec![egui::Event::PointerButton {
                pos: button_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        assert!(app.query.is_empty(), "点击空搜索卡片按钮应清空输入框");
        assert!(app.list.query.is_empty(), "点击空搜索卡片按钮应清空搜索词");
        assert!(!app.debounce.has_pending());
        assert!(app.pending_focus);
        assert_eq!(app.list.generation, gen_before + 1);
        assert!(app.list.loading_first);

        app.shutdown("empty search card clear test");
    }

    #[test]
    fn debounced_search_and_filter_switch_keep_rows_visible_with_footer_status() {
        let (_dir, db_path, text_id, image_id, _, _) = seed_temp_db();
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut session = super::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        app.list.entries = load_all_from_db(&db_path, &[text_id, image_id]);

        // 1) 防抖触发搜索：保留已有行并进入 loading_first，底栏显示“正在更新列表…”。
        let past = Instant::now() - super::DEFAULT_DEBOUNCE - Duration::from_millis(50);
        app.debounce.note_change("keep", past);
        app.poll_search(&ctx);
        assert_eq!(app.list.query, "keep");
        assert!(app.list.loading_first);
        assert_eq!(
            app.list.entries.len(),
            2,
            "防抖搜索期间不应清空已展示的历史行"
        );
        assert_eq!(footer_status_text(&app.list), ("正在更新列表…", false));

        // 收到 FirstPage 后底栏恢复正常状态。
        let generation = app.list.generation;
        app.handle_event(
            &ctx,
            super::AppEvent::FirstPage {
                generation,
                result: Ok(vec![long_text_entry(1)]),
            },
        );
        assert!(!app.list.loading_first);
        assert_eq!(footer_status_text(&app.list), ("已加载全部", false));

        // 2) 切换筛选标签：同样保留已有行并进入 loading_first。
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let filter_rect = RefCell::new(Rect::NOTHING);
        let render_filters = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin::same(16))
                        .show(ui, |ui| {
                            let top = ui.cursor().min;
                            let width = ui.available_width();
                            app.render_filters(ui, &palette);
                            let bottom = ui.cursor().min.y;
                            if *filter_rect.borrow() == Rect::NOTHING && bottom > top.y {
                                *filter_rect.borrow_mut() =
                                    Rect::from_min_max(top, pos2(top.x + width, bottom));
                            }
                        });
                });
            });
            output.drop_without_applying_deltas();
        };

        render_filters(&mut app, vec![]);
        render_filters(&mut app, vec![]);
        let rect = *filter_rect.borrow();
        // 沿筛选条横向点击第二个标签（文本）。
        let mut switched = false;
        let mut x = rect.left() + 50.0;
        while x < rect.left() + 140.0 {
            let pos = pos2(x, rect.center().y);
            render_filters(
                &mut app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            render_filters(
                &mut app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            if app.list.filter != crate::list::Filter::All {
                switched = true;
                break;
            }
            x += 8.0;
        }
        assert!(switched, "应成功点击切换到其他筛选标签");
        assert!(app.list.loading_first);
        assert_eq!(
            app.list.entries.len(),
            1,
            "切换筛选标签期间应保留已有可见行"
        );
        assert_eq!(footer_status_text(&app.list), ("正在更新列表…", false));

        app.shutdown("stable reload test");
    }

    #[test]
    fn editor_escape_closes_overlay_and_suppresses_list_shortcuts() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        app.list.entries = vec![short_text_entry(1), short_text_entry(2)];
        app.list.select_index(0);

        // 打开编辑器后，方向键与删除等列表快捷键必须被屏蔽。
        app.open_editor(1, super::EditorFocusTarget::Content);
        assert!(app.editor.is_some());

        let send_key = |app: &mut super::PyClipApp, key: egui::Key, modifiers: egui::Modifiers| {
            let raw = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |_ui| {
                app.handle_input(&ctx);
            });
            output.drop_without_applying_deltas();
        };

        send_key(&mut app, egui::Key::ArrowDown, egui::Modifiers::NONE);
        assert_eq!(
            app.list.selected_index(),
            Some(0),
            "编辑期间方向键不应移动列表选中"
        );
        send_key(&mut app, egui::Key::Delete, egui::Modifiers::NONE);
        assert!(app.pending_delete.is_none(), "编辑期间 Delete 不应触发删除");

        // IME 组合态或提交帧按 Esc 不应关闭编辑浮层，交由输入法取消候选。
        app.ime_composing = true;
        send_key(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
        assert!(app.editor.is_some(), "IME 组合态按 Esc 不应关闭编辑浮层");

        app.ime_composing = false;
        app.ime_commit_frame = true;
        send_key(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
        assert!(app.editor.is_some(), "IME 提交帧按 Esc 不应关闭编辑浮层");

        // 退出 IME 组合态后，按 Esc 只关闭编辑浮层，不隐藏主窗口。
        app.ime_commit_frame = false;
        send_key(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
        assert!(app.editor.is_none(), "按 Esc 应关闭编辑浮层");
    }

    #[test]
    fn editor_validation_rejects_empty_text_and_allows_clearing_note() {
        let (dir, db_path, text_id, _, _, _) = seed_temp_db();
        let _keep_dir = dir;
        {
            let db = pyclip_core::Db::open(&db_path).unwrap();
            db.update_entry(text_id, None, Some("existing note"))
                .unwrap();
        }
        let ctx = egui::Context::default();
        let mut session = crate::session::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        let seeded = pyclip_core::Db::open(&db_path)
            .unwrap()
            .get_entry_summary_by_id(text_id)
            .unwrap()
            .unwrap();
        assert_eq!(seeded.note.as_deref(), Some("existing note"));
        app.list.entries = vec![seeded];

        // 1. 空白文本保存必须被内联校验拒绝。
        app.open_editor(text_id, super::EditorFocusTarget::Content);
        app.editor.as_mut().unwrap().content = "   \n  ".to_owned();
        app.submit_editor_save(false);
        let editor = app.editor.as_ref().unwrap();
        assert!(!editor.saving);
        assert!(
            editor.validation_error.is_some(),
            "空白文本保存必须显示内联校验错误"
        );

        // 2. 恢复有效文本并将备注置为空白时允许保存并清空备注。
        {
            let editor = app.editor.as_mut().unwrap();
            editor.content = "kept text content".to_owned();
            editor.note = "   ".to_owned();
        }
        app.submit_editor_save(false);
        assert!(
            app.editor
                .as_ref()
                .is_some_and(|e| e.saving && e.validation_error.is_none()),
            "清空备注应通过校验并进入保存状态"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && app.editor.is_some() {
            app.poll_events(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.editor.is_none(), "清空备注保存完成后编辑浮层应关闭");
        assert_eq!(
            app.list.entries[0].preview.as_deref(),
            Some("kept text content")
        );
        assert!(
            app.list.entries[0].note.is_none(),
            "列表条目备注应被清空为 None"
        );
        let persisted = pyclip_core::Db::open(&db_path)
            .unwrap()
            .get_by_id(text_id)
            .unwrap()
            .unwrap();
        assert!(persisted.note.is_none(), "数据库中的备注应被清空为 NULL");
        app.shutdown("测试结束");
    }

    #[test]
    fn format_bytes_formats_human_readable_units() {
        assert_eq!(super::format_bytes(0), "0 B");
        assert_eq!(super::format_bytes(512), "512 B");
        assert_eq!(super::format_bytes(1536), "1.5 KB");
        assert_eq!(super::format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(super::format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn retention_form_validation_rejects_invalid_and_accepts_zero() {
        let mut form = super::RetentionForm::from_policy(pyclip_core::RetentionPolicy::default());
        assert_eq!(
            form.validate().unwrap(),
            pyclip_core::RetentionPolicy::default()
        );

        form.max_entries = "0".to_owned();
        form.max_age_days = "14".to_owned();
        form.max_image_storage_mb = "128".to_owned();
        form.protect_favorites = false;
        assert_eq!(
            form.validate().unwrap(),
            pyclip_core::RetentionPolicy {
                max_entries: 0,
                max_age_days: 14,
                max_image_storage_mb: 128,
                protect_favorites: false,
            }
        );

        form.max_entries = "-1".to_owned();
        assert!(form.validate().is_err());
        form.max_entries = "abc".to_owned();
        assert!(form.validate().is_err());
    }

    #[test]
    fn clear_tier_maps_to_expected_clear_mode_and_messages() {
        assert_eq!(
            super::ClearTier::NonFavorites.to_clear_mode(30),
            pyclip_core::ClearMode::NonFavorites
        );
        assert_eq!(
            super::ClearTier::OlderThanDays.to_clear_mode(14),
            pyclip_core::ClearMode::OlderThanDays {
                days: 14,
                protect_favorites: true,
            }
        );
        assert_eq!(
            super::ClearTier::AllIncludingFavorites.to_clear_mode(14),
            pyclip_core::ClearMode::AllIncludingFavorites
        );
        assert!(
            super::ClearTier::NonFavorites
                .confirm_message(30)
                .contains("保留")
        );
        assert!(
            super::ClearTier::OlderThanDays
                .confirm_message(14)
                .contains("14 天")
        );
        assert!(
            super::ClearTier::AllIncludingFavorites
                .confirm_message(14)
                .contains("包括收藏")
        );
    }

    #[test]
    fn editor_ctrl_s_persists_to_db_and_invalidates_caches() {
        let (dir, db_path, text_id, img_id, _, _) = seed_temp_db();
        let _keep_dir = dir;
        let ctx = egui::Context::default();
        let mut session = crate::session::DbSession::open(&db_path, &ctx).expect("打开会话失败");
        session.stop_monitor();
        let mut app = test_app(Some(session));
        let initial_text = pyclip_core::Db::open(&db_path)
            .unwrap()
            .get_entry_summary_by_id(text_id)
            .unwrap()
            .unwrap();
        let initial_img = pyclip_core::Db::open(&db_path)
            .unwrap()
            .get_entry_summary_by_id(img_id)
            .unwrap()
            .unwrap();
        app.list.entries = vec![initial_text, initial_img];
        app.list.select_index(0);

        // 预热 text_preview_cache。
        app.text_preview_cache = Some((
            text_id,
            super::HoverTextState::Ready(format_text_preview(
                "old",
                TEXT_PREVIEW_MAX_CHARS,
                TEXT_PREVIEW_MAX_LINES,
            )),
        ));

        // 打开编辑器修改为多行文本并附带备注，然后按 Ctrl+S 保存。
        app.open_editor(text_id, super::EditorFocusTarget::Content);
        {
            let editor = app.editor.as_mut().unwrap();
            editor.content = "line one\nline two\nline three".to_owned();
            editor.note = "deploy template".to_owned();
        }
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |_ui| {
            app.handle_input(&ctx);
        });
        output.drop_without_applying_deltas();
        assert!(app.editor.as_ref().is_some_and(|e| e.saving));

        // 等待后台线程完成保存并排空事件。
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && app.editor.is_some() {
            app.poll_events(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.editor.is_none(), "保存完成后编辑浮层应关闭");
        assert_eq!(app.list.entries[0].line_count, Some(3));
        assert_eq!(
            app.list.entries[0].char_count,
            Some("line one\nline two\nline three".chars().count())
        );
        assert_eq!(app.list.entries[0].note.as_deref(), Some("deploy template"));
        assert!(
            app.text_preview_cache.is_none(),
            "就地更新后必须使 text_preview_cache 失效"
        );

        // 验证 Shift+F2 打开图片条目时默认聚焦备注输入框。
        app.open_editor(img_id, super::EditorFocusTarget::Content);
        assert_eq!(
            app.editor.as_ref().and_then(|e| e.pending_focus),
            Some(super::EditorFocusTarget::Note),
            "图片条目应聚焦备注输入框"
        );
        app.editor = None;

        // 验证数据库持久化与搜索。
        let db = pyclip_core::Db::open(&db_path).unwrap();
        let found = db
            .get_history(
                pyclip_core::HistoryFilter::All,
                Some("deploy template"),
                10,
                0,
            )
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, text_id);
        app.shutdown("测试结束");
    }

    #[test]
    fn card_with_note_keeps_fixed_row_height_and_pastes_on_click() {
        let mut entry = short_text_entry(42);
        entry.note = Some("release checklist memo".to_owned());
        let (rect, actions) = click_row(&entry, |r| r.center());
        assert!((rect.height() - ROW_HEIGHT).abs() < 0.01);
        assert_eq!(actions, vec![RowAction::Paste(42)]);
    }

    #[test]
    fn files_row_summary_extracts_primary_name_count_and_parent_path() {
        let single = HistoryEntrySummary {
            id: 1,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            data_type: "FILES".to_owned(),
            preview: Some("report.pdf".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(1),
            char_count: Some(30),
            image_path: None,
            first_file_path: Some(r"C:\Users\Alice\Docs\report.pdf".to_owned()),
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        };
        let summary = super::files_row_summary(&single);
        assert_eq!(summary.primary_name, "report.pdf");
        assert_eq!(summary.count, 1);
        assert_eq!(summary.path_preview, r"C:\Users\Alice\Docs");

        let multi = HistoryEntrySummary {
            id: 2,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            data_type: "FILES".to_owned(),
            preview: Some("report.pdf 等 2 项".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(2),
            char_count: Some(26),
            image_path: None,
            first_file_path: Some(r"C:\report.pdf".to_owned()),
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        };
        let summary = super::files_row_summary(&multi);
        assert_eq!(summary.primary_name, "report.pdf");
        assert_eq!(summary.count, 2);
        assert_eq!(summary.path_preview, r"C:\");

        let (title, _) = super::empty_message(crate::list::Filter::Files, "");
        assert_eq!(title, "暂无文件记录");
    }

    #[test]
    fn settings_view_escape_closes_settings_without_hiding_window() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        app.open_settings();
        assert!(app.settings_open);

        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            app.handle_input(ui.ctx());
        });
        output.drop_without_applying_deltas();
        assert!(!app.settings_open, "按 Esc 应先关闭内联设置页");
    }

    #[test]
    fn hotkey_recorder_captures_modifier_combos_and_cancels_on_bare_escape() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0));
        let run_capture =
            |key: egui::Key, modifiers: egui::Modifiers| -> Option<super::HotkeyCapture> {
                let ctx = egui::Context::default();
                let mut result = None;
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                };
                let output = ctx.run_ui(raw, |ui| {
                    result = super::capture_recorded_hotkey(ui.ctx());
                });
                output.drop_without_applying_deltas();
                result
            };

        assert_eq!(
            run_capture(
                egui::Key::V,
                egui::Modifiers {
                    ctrl: true,
                    alt: true,
                    ..egui::Modifiers::NONE
                }
            ),
            Some(super::HotkeyCapture::Captured("Ctrl+Alt+V".to_owned()))
        );
        assert_eq!(
            run_capture(
                egui::Key::Space,
                egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..egui::Modifiers::NONE
                }
            ),
            Some(super::HotkeyCapture::Captured(
                "Ctrl+Shift+Space".to_owned()
            ))
        );
        assert_eq!(
            run_capture(egui::Key::Escape, egui::Modifiers::NONE),
            Some(super::HotkeyCapture::Cancelled)
        );
        assert!(matches!(
            run_capture(egui::Key::V, egui::Modifiers::NONE),
            Some(super::HotkeyCapture::Invalid(_))
        ));
    }

    #[test]
    fn recording_hotkey_cancels_without_closing_settings_or_hiding_window() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0));
        let mut app = test_app(None);
        app.open_settings();
        app.recording_hotkey = true;
        app.pending_focus = false;

        // 录制期间按 Esc 只取消录制，不关闭设置页，也不隐藏窗口。
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            app.handle_input(ui.ctx());
        });
        let hide_issued = output.viewport_output.values().any(|vp| {
            vp.commands
                .iter()
                .any(|cmd| matches!(cmd, egui::ViewportCommand::Visible(false)))
        });
        output.drop_without_applying_deltas();

        assert!(!app.recording_hotkey, "按 Esc 应取消录制");
        assert!(app.settings_open, "取消录制不应关闭设置页");
        assert!(!hide_issued, "取消录制不应隐藏主窗口");
    }

    #[test]
    fn format_recorded_hotkey_rejects_bare_keys() {
        assert_eq!(
            super::format_recorded_hotkey(
                egui::Modifiers {
                    ctrl: true,
                    ..egui::Modifiers::NONE
                },
                egui::Key::F8
            ),
            Ok("Ctrl+F8".to_owned())
        );
        assert!(super::format_recorded_hotkey(egui::Modifiers::NONE, egui::Key::F8).is_err());
    }

    #[test]
    fn hotkey_autostart_card_renders_within_popup_width() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let model = super::HotkeyAutostartViewModel {
            active_hotkey: "Ctrl+Shift+V".to_owned(),
            hotkey_registered: true,
            env_override: true,
            recording_hotkey: false,
            hotkey_error: None,
            hotkey_status: Some("快捷键已更新"),
            autostart_enabled: true,
            autostart_task: true,
            autostart_run: false,
            autostart_error: None,
        };
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            ui.set_width(388.0);
            let action = super::render_hotkey_autostart_card(ui, &palette, &model);
            assert!(action.is_none());
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn privacy_card_renders_defaults_and_reports_no_action() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let config = pyclip_core::PrivacyConfig::default();
        let mut new_pattern = String::new();
        let mut confirm_reset = false;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            ui.set_width(388.0);
            let action = super::render_privacy_card(
                ui,
                &palette,
                &config,
                &mut new_pattern,
                &mut confirm_reset,
                None,
            );
            assert!(action.is_none());
        });
        output.drop_without_applying_deltas();
        assert!(!confirm_reset);
    }

    #[test]
    fn privacy_config_edits_apply_to_memory_and_validate_patterns() {
        let mut app = test_app(None);
        // 无会话时保存会失败，但内存中的配置仍应先变更并给出内联错误。
        app.privacy_config.add_excluded_process("vault*");
        assert!(app.privacy_config.is_process_excluded("Vault.exe"));
        assert!(!app.privacy_config.add_excluded_process("VAULT*"));
        assert!(!app.privacy_config.add_excluded_process("  "));

        app.privacy_config.remove_excluded_process(0);
        app.privacy_config.reset_default_excluded_processes();
        assert!(
            app.privacy_config.is_process_excluded("1password.exe"),
            "恢复默认应包含常见密码管理器"
        );

        app.persist_privacy_config();
        assert!(
            app.privacy_error
                .as_deref()
                .is_some_and(|err| err.contains("数据库尚未打开")),
            "无会话时必须给出明确保存失败提示: {:?}",
            app.privacy_error
        );
    }

    #[test]
    fn apply_restore_result_ignores_stale_generation_and_applies_current() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        let gen1 = app.bump_restore_generation();
        let gen2 = app.bump_restore_generation();

        // 过期代次的结果必须被静默丢弃：不设置错误/提示、不隐藏窗口。
        let applied = app.apply_restore_result(
            &ctx,
            super::RestoreResult {
                generation: gen1,
                entry_id: 10,
                auto_paste: true,
                outcome: super::RestoreOutcome::Err("不应显示".to_owned()),
            },
        );
        assert!(!applied);
        assert!(app.notice.is_none());

        // 匹配当前代次的结果应被应用：部分跳过提示应写入 notice，并调用 hide_window 递增代次。
        let applied = app.apply_restore_result(
            &ctx,
            super::RestoreResult {
                generation: gen2,
                entry_id: 11,
                auto_paste: false,
                outcome: super::RestoreOutcome::Ok {
                    info_notice: Some("已复制 1 项，跳过 1 个不存在的路径".to_owned()),
                },
            },
        );
        assert!(applied);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("跳过 1 个")),
            "部分跳过提示应展示"
        );
        assert!(
            app.current_restore_generation() > gen2,
            "finish_clipboard_write -> hide_window 应递增代次作废旧任务"
        );
    }

    #[test]
    fn hover_content_loaded_event_populates_ready_preview_and_ignores_stale_id() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        app.list.entries = vec![multiline_text_entry(42)];
        app.text_preview_cache = Some((42, super::HoverTextState::Loading));

        // 不匹配 id 的响应应被忽略，不覆盖当前 Loading 状态。
        app.handle_event(
            &ctx,
            super::AppEvent::HoverContentLoaded {
                id: 99,
                result: Ok(Some("stale".to_owned())),
            },
        );
        assert!(matches!(
            app.text_preview_cache,
            Some((42, super::HoverTextState::Loading))
        ));

        // 匹配 id 的响应应转换为 Ready 并保留完整多行正文。
        app.handle_event(
            &ctx,
            super::AppEvent::HoverContentLoaded {
                id: 42,
                result: Ok(Some("line 1\n\tindented line 2\nline 3".to_owned())),
            },
        );
        match &app.text_preview_cache {
            Some((42, super::HoverTextState::Ready(content))) => {
                assert_eq!(content.total_lines, 3);
                assert!(content.body.contains("indented line 2"));
            }
            _ => panic!("期望 HoverTextState::Ready"),
        }
    }

    #[test]
    fn focus_round_trip_while_visible_preserves_editor_and_settings_drafts() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        app.list.entries = vec![short_text_entry(1)];
        app.was_focused = true;
        app.ever_focused = true;
        app.pending_shown_reset = false;

        // 1. 编辑浮层打开时失焦再聚焦（窗口未隐藏），不得触发 on_window_shown 清空草稿。
        app.open_editor(1, super::EditorFocusTarget::Content);
        {
            let editor = app.editor.as_mut().unwrap();
            editor.content = "unsaved edited text".to_owned();
            editor.note = "draft note".to_owned();
        }
        assert!(!app.can_auto_hide(), "编辑浮层打开时不允许失焦自动隐藏");

        let blur = egui::RawInput {
            focused: false,
            ..Default::default()
        };
        let out = ctx.run_ui(blur, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();
        assert!(!app.was_focused);
        assert!(app.editor.is_some());

        let refocus = egui::RawInput {
            focused: true,
            ..Default::default()
        };
        let out = ctx.run_ui(refocus, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();
        let editor = app.editor.as_ref().expect("失焦再聚焦不应关闭编辑浮层");
        assert_eq!(editor.content, "unsaved edited text");
        assert_eq!(editor.note, "draft note");

        // 2. 设置页打开时失焦再聚焦（窗口未隐藏），不得自动隐藏或清空未保存草稿。
        app.editor = None;
        app.open_settings();
        app.retention_form.max_entries = "777".to_owned();
        app.privacy_new_pattern = "keepassxc.exe".to_owned();
        assert!(!app.can_auto_hide(), "设置页打开时不允许失焦自动隐藏");

        let blur = egui::RawInput {
            focused: false,
            ..Default::default()
        };
        let out = ctx.run_ui(blur, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();

        let refocus = egui::RawInput {
            focused: true,
            ..Default::default()
        };
        let out = ctx.run_ui(refocus, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();
        assert!(app.settings_open, "失焦再聚焦不应关闭设置页");
        assert_eq!(app.retention_form.max_entries, "777");
        assert_eq!(app.privacy_new_pattern, "keepassxc.exe");

        // 3. 真正隐藏后重新显示（主列表），应正常重置搜索词与筛选器。
        app.close_settings();
        assert!(app.can_auto_hide(), "回到主列表后应恢复允许失焦自动隐藏");
        app.query = "stale query".to_owned();
        app.list.filter = crate::list::Filter::Favorites;
        app.hide_window(&ctx);
        assert!(app.pending_shown_reset);

        let blur = egui::RawInput {
            focused: false,
            ..Default::default()
        };
        let out = ctx.run_ui(blur, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();

        let show_focus = egui::RawInput {
            focused: true,
            ..Default::default()
        };
        let out = ctx.run_ui(show_focus, |ui| app.follow_focus_and_theme(ui.ctx()));
        out.drop_without_applying_deltas();
        assert!(!app.pending_shown_reset);
        assert!(app.query.is_empty(), "隐藏后重新显示应清空搜索框");
        assert_eq!(
            app.list.filter,
            crate::list::Filter::All,
            "隐藏后重新显示应重置筛选器"
        );
    }

    #[test]
    fn dirty_editor_requires_discard_confirmation_on_escape_while_clean_closes_immediately() {
        let ctx = egui::Context::default();
        let mut app = test_app(None);
        app.list.entries = vec![short_text_entry(1)];

        // 未修改时按 Esc 立即关闭。
        app.open_editor(1, super::EditorFocusTarget::Content);
        assert!(!app.editor.as_ref().unwrap().is_dirty());
        let esc_raw = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let out = ctx.run_ui(esc_raw(), |ui| app.handle_input(ui.ctx()));
        out.drop_without_applying_deltas();
        assert!(app.editor.is_none(), "未修改的编辑器按 Esc 应直接关闭");

        // 修改正文后按 Esc 应展示内联放弃确认而非直接关闭。
        app.open_editor(1, super::EditorFocusTarget::Content);
        app.editor.as_mut().unwrap().content = "modified content".to_owned();
        assert!(app.editor.as_ref().unwrap().is_dirty());
        let out = ctx.run_ui(esc_raw(), |ui| app.handle_input(ui.ctx()));
        out.drop_without_applying_deltas();
        let editor = app.editor.as_ref().expect("脏编辑器按 Esc 不应立即关闭");
        assert!(editor.confirm_discard, "脏编辑器按 Esc 应进入放弃确认状态");

        // 渲染编辑浮层时可看到确认条（无 panic）。
        let palette = Palette::for_mode(ThemeMode::Dark);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            app.render_editor_overlay(ui.ctx(), &palette);
        });
        out.drop_without_applying_deltas();
        assert!(app.editor.is_some());
    }

    #[test]
    fn non_text_editor_populates_image_and_files_preview_headers() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut app = test_app(None);
        let image_entry = HistoryEntrySummary {
            id: 10,
            timestamp: "2026-12-07 10:00:00".to_owned(),
            data_type: "IMAGE".to_owned(),
            preview: None,
            thumbnail_path: Some("thumb_10.png".to_owned()),
            is_favorite: false,
            group_id: None,
            note: Some("diagram".to_owned()),
            line_count: None,
            char_count: None,
            image_path: Some("img_10.png".to_owned()),
            first_file_path: None,
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        };
        let files_entry = HistoryEntrySummary {
            id: 11,
            timestamp: "2026-12-07 10:01:00".to_owned(),
            data_type: "FILES".to_owned(),
            preview: Some("report.pdf 等 3 项".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
            group_id: None,
            note: None,
            line_count: Some(3),
            char_count: Some(40),
            image_path: None,
            first_file_path: Some(r"C:\Users\Alice\Docs\report.pdf".to_owned()),
            has_rich_text: false,
            has_html: false,
            has_rtf: false,
        };
        app.list.entries = vec![image_entry, files_entry];

        // IMAGE 条目应携带缩略图路径并可无头渲染。
        app.open_editor(10, super::EditorFocusTarget::Content);
        {
            let editor = app.editor.as_ref().unwrap();
            assert_eq!(editor.thumbnail_path.as_deref(), Some("thumb_10.png"));
            assert!(editor.files_summary.is_none());
        }
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            app.render_editor_overlay(ui.ctx(), &palette);
        });
        out.drop_without_applying_deltas();

        // FILES 条目应提取主文件名与文件数量并可无头渲染。
        app.open_editor(11, super::EditorFocusTarget::Content);
        {
            let editor = app.editor.as_ref().unwrap();
            let summary = editor.files_summary.as_ref().expect("FILES 应有摘要");
            assert_eq!(summary.primary_name, "report.pdf");
            assert_eq!(summary.count, 3);
        }
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(420.0, 800.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(raw, |ui| {
            app.render_editor_overlay(ui.ctx(), &palette);
        });
        out.drop_without_applying_deltas();
    }

    #[test]
    fn bulk_clear_all_including_favorites_requires_two_step_confirmation() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 320.0));
        let mut age_days = 30;

        // 扫描确认按钮区域：第一次点击只进入 armed 状态，不应立即返回 Confirm。
        let mut first_click_armed = false;
        'outer: for row in 0..20 {
            for col in 0..20 {
                let pos = pos2(
                    screen.left() + (col as f32 + 0.5) * screen.width() / 20.0,
                    screen.top() + (row as f32 + 0.5) * screen.height() / 20.0,
                );
                let mut tier = super::ClearTier::AllIncludingFavorites;
                let mut armed = false;
                let mut action = None;
                for pressed in [true, false] {
                    let raw = egui::RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    };
                    let out = ctx.run_ui(raw, |ui| {
                        ui.set_width(388.0);
                        action = super::render_tiered_clear_panel(
                            ui,
                            &palette,
                            &mut tier,
                            &mut age_days,
                            &mut armed,
                            false,
                        );
                    });
                    out.drop_without_applying_deltas();
                }
                assert_ne!(
                    action,
                    Some(super::ClearConfirmAction::Confirm),
                    "全部（含收藏）首次点击不应直接确认清空"
                );
                if armed {
                    first_click_armed = true;
                    break 'outer;
                }
            }
        }
        assert!(
            first_click_armed,
            "全部（含收藏）首次点击确认按钮应进入二次确认状态"
        );

        // 在 armed 状态下再次点击确认按钮应返回 Confirm 并重置 armed。
        let mut second_click_confirmed = false;
        'outer2: for row in 0..24 {
            for col in 0..20 {
                let pos = pos2(
                    screen.left() + (col as f32 + 0.5) * screen.width() / 20.0,
                    screen.top() + (row as f32 + 0.5) * screen.height() / 24.0,
                );
                let mut local_tier = super::ClearTier::AllIncludingFavorites;
                let mut local_armed = true;
                let mut action = None;
                for pressed in [true, false] {
                    let raw = egui::RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    };
                    let out = ctx.run_ui(raw, |ui| {
                        ui.set_width(388.0);
                        action = super::render_tiered_clear_panel(
                            ui,
                            &palette,
                            &mut local_tier,
                            &mut age_days,
                            &mut local_armed,
                            false,
                        );
                    });
                    out.drop_without_applying_deltas();
                }
                if action == Some(super::ClearConfirmAction::Confirm) {
                    assert!(!local_armed, "确认执行后应重置二次确认标记");
                    second_click_confirmed = true;
                    break 'outer2;
                }
            }
        }
        assert!(
            second_click_confirmed,
            "二次确认状态下再次点击应触发 Confirm"
        );
    }

    #[test]
    fn settings_bulk_clear_starts_collapsed_and_retention_form_tracks_dirty_state() {
        let mut app = test_app(None);
        app.open_settings();
        assert!(
            !app.settings_clear_expanded,
            "打开设置页时批量清空卡片应默认折叠"
        );
        assert!(
            !app.retention_form.is_dirty(app.retention_policy),
            "初始保留策略表单不应标记为有未保存修改"
        );

        app.retention_form.max_entries = "123".to_owned();
        assert!(
            app.retention_form.is_dirty(app.retention_policy),
            "修改表单后应标记为有未保存修改"
        );

        app.settings_clear_expanded = true;
        app.clear_confirm_all_armed = true;
        app.privacy_reset_confirm = true;
        app.close_settings();
        assert!(!app.settings_clear_expanded);
        assert!(!app.clear_confirm_all_armed);
        assert!(!app.privacy_reset_confirm);
    }

    #[test]
    fn privacy_reset_defaults_requires_inline_two_step_confirmation() {
        let ctx = egui::Context::default();
        let palette = Palette::for_mode(ThemeMode::Dark);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 520.0));
        let config = pyclip_core::PrivacyConfig::default();
        let mut new_pattern = String::new();

        // 首次点击「恢复默认」只展开二次确认，不直接触发 ResetDefaults。
        let mut armed = false;
        'outer: for row in 0..24 {
            for col in 0..16 {
                let pos = pos2(
                    screen.left() + (col as f32 + 0.5) * screen.width() / 16.0,
                    screen.top() + (row as f32 + 0.5) * screen.height() / 24.0,
                );
                let mut confirm_reset = false;
                let mut action = None;
                for pressed in [true, false] {
                    let raw = egui::RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    };
                    let out = ctx.run_ui(raw, |ui| {
                        ui.set_width(388.0);
                        action = super::render_privacy_card(
                            ui,
                            &palette,
                            &config,
                            &mut new_pattern,
                            &mut confirm_reset,
                            None,
                        );
                    });
                    out.drop_without_applying_deltas();
                }
                assert_ne!(
                    action,
                    Some(super::PrivacyPanelAction::ResetDefaults),
                    "首次点击恢复默认不应立即重置排除列表"
                );
                if confirm_reset {
                    armed = true;
                    break 'outer;
                }
            }
        }
        assert!(armed, "首次点击恢复默认应进入内联二次确认状态");

        // 二次确认态下点击「确认恢复默认」才触发 ResetDefaults。
        let mut confirmed = false;
        'outer2: for row in 0..24 {
            for col in 0..16 {
                let pos = pos2(
                    screen.left() + (col as f32 + 0.5) * screen.width() / 16.0,
                    screen.top() + (row as f32 + 0.5) * screen.height() / 24.0,
                );
                let mut confirm_reset = true;
                let mut action = None;
                for pressed in [true, false] {
                    let raw = egui::RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    };
                    let out = ctx.run_ui(raw, |ui| {
                        ui.set_width(388.0);
                        action = super::render_privacy_card(
                            ui,
                            &palette,
                            &config,
                            &mut new_pattern,
                            &mut confirm_reset,
                            None,
                        );
                    });
                    out.drop_without_applying_deltas();
                }
                if action == Some(super::PrivacyPanelAction::ResetDefaults) {
                    assert!(!confirm_reset, "确认后应关闭二次确认条");
                    confirmed = true;
                    break 'outer2;
                }
            }
        }
        assert!(confirmed, "二次确认态点击确认按钮应发出 ResetDefaults");
    }

    #[test]
    fn persistent_hotkey_error_survives_close_settings_and_shows_main_banner() {
        let mut app = test_app(None);
        app.hotkey_error = Some("快捷键 Ctrl+Alt+V 注册失败（可能已被其他程序占用）".to_owned());
        assert!(
            app.should_show_hotkey_warning_banner(),
            "主窗口在快捷键未注册时应展示警告横幅"
        );

        app.open_settings();
        assert!(
            !app.should_show_hotkey_warning_banner(),
            "设置页内无需重复展示主窗口快捷键横幅"
        );

        app.close_settings();
        assert!(
            app.hotkey_error.is_some(),
            "快捷键仍未注册时关闭设置页不应清空 hotkey_error"
        );
        assert!(
            app.should_show_hotkey_warning_banner(),
            "关闭设置页后主窗口横幅应继续可见"
        );
    }

    #[test]
    fn type_label_maps_known_types_to_chinese_and_preserves_unknown() {
        assert_eq!(super::type_label("TEXT"), "文本");
        assert_eq!(super::type_label("IMAGE"), "图片");
        assert_eq!(super::type_label("FILES"), "文件");
        assert_eq!(super::type_label("CUSTOM"), "CUSTOM");
    }

    #[test]
    fn rich_text_badge_label_prefers_html_then_rtf() {
        assert_eq!(super::rich_text_badge_label(false, false), None);
        assert_eq!(super::rich_text_badge_label(true, false), Some("HTML"));
        assert_eq!(super::rich_text_badge_label(true, true), Some("HTML"));
        assert_eq!(super::rich_text_badge_label(false, true), Some("RTF"));
    }

    #[test]
    fn plain_text_shortcuts_dispatch_correctly() {
        let ctrl_shift = egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT);
        let ctrl_alt = egui::Modifiers::COMMAND.plus(egui::Modifiers::ALT);

        assert_eq!(
            run_key_frame(egui::Key::Enter, ctrl_shift, false, 6, false, false).0,
            Some(KeyboardAction::PasteSelectedPlainText),
            "Ctrl+Shift+Enter 应映射为纯文本自动粘贴"
        );
        assert_eq!(
            run_key_frame(egui::Key::C, ctrl_alt, false, 6, false, false).0,
            Some(KeyboardAction::CopySelectedPlainTextOnly),
            "Ctrl+Alt+C 应映射为纯文本仅复制"
        );
        // IME 组合期间不截获。
        assert_eq!(
            run_key_frame(egui::Key::Enter, ctrl_shift, true, 6, false, false).0,
            None
        );
        assert_eq!(
            run_key_frame(egui::Key::C, ctrl_alt, true, 6, false, false).0,
            None
        );

        let mut app = test_app(None);
        let mut rich = short_text_entry(33);
        rich.has_rich_text = true;
        rich.has_html = true;
        app.list.entries = vec![rich];
        app.list.select_index(0);

        let ctx = egui::Context::default();
        for (key, modifiers) in [(egui::Key::Enter, ctrl_shift), (egui::Key::C, ctrl_alt)] {
            let raw = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                app.handle_input(ui.ctx());
            });
            out.textures_delta.clear();
        }
        assert_eq!(
            app.dispatched_row_actions,
            vec![
                RowAction::PastePlainTextAuto(33),
                RowAction::CopyPlainText(33),
            ]
        );
    }

    #[test]
    fn rich_text_row_exposes_plain_text_button_and_preserves_single_click_paste() {
        let mut entry = short_text_entry(77);
        entry.has_rich_text = true;
        entry.has_html = true;

        // 点击卡片正文区域仍触发普通单击复制（RowAction::Paste）。
        let (_, body_actions) = click_row(&entry, |rect| {
            pos2(rect.left() + 24.0, rect.bottom() - 16.0)
        });
        assert_eq!(body_actions, vec![RowAction::Paste(77)]);

        // 扫描顶部操作区，确认存在能触发 RowAction::CopyPlainText(77) 的「纯文本」按钮。
        let (card_rect, _) = click_row(&entry, |rect| pos2(rect.left() - 20.0, rect.top() - 20.0));
        let mut saw_plain_text_button = false;
        let top_y = card_rect.top() + 18.0;
        let mut x = card_rect.left() + 4.0;
        while x < card_rect.right() - 4.0 {
            let (_, actions) = click_row(&entry, |_| pos2(x, top_y));
            if actions == vec![RowAction::CopyPlainText(77)] {
                saw_plain_text_button = true;
                break;
            }
            x += 8.0;
        }
        assert!(
            saw_plain_text_button,
            "富文本卡片顶部操作栏应包含触发 RowAction::CopyPlainText 的「纯文本」按钮"
        );
    }

    /// 用无头 egui 模拟卡片上的按下 → 移动 → 抬起，返回全过程收集到的行内动作。
    fn drag_row(
        entry: &HistoryEntrySummary,
        start_point: impl Fn(Rect) -> Pos2,
        delta: Vec2,
    ) -> Vec<RowAction> {
        let palette = Palette::for_mode(ThemeMode::Dark);
        let formatter = TimestampFormatter::now();
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
            style.spacing.button_padding = Vec2::new(10.0, 4.0);
        });
        let collected = RefCell::new(Vec::new());
        let row_rect = RefCell::new(Rect::NOTHING);
        let drag_origin = RefCell::new(None);

        let render = |raw: egui::RawInput| {
            let mut frame_actions = Vec::new();
            let output = ctx.run_ui(raw, |ui| {
                if !ui.ctx().input(|input| input.pointer.primary_down()) {
                    *drag_origin.borrow_mut() = None;
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(palette.bg))
                    .show(ui, |ui| {
                        egui::Frame::NONE
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                let before = ui.cursor().min;
                                let width = ui.available_width();
                                let _ = render_row(
                                    ui,
                                    &palette,
                                    entry,
                                    &[],
                                    0,
                                    false,
                                    &formatter,
                                    &mut frame_actions,
                                    None,
                                    &mut drag_origin.borrow_mut(),
                                );
                                let mut rect = row_rect.borrow_mut();
                                if *rect == Rect::NOTHING {
                                    *rect =
                                        Rect::from_min_size(before, Vec2::new(width, ROW_HEIGHT));
                                }
                            });
                    });
            });
            output.drop_without_applying_deltas();
            collected.borrow_mut().extend(frame_actions);
        };

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let input = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        render(input(vec![]));
        render(input(vec![]));
        let rect = *row_rect.borrow();
        let start = start_point(rect);
        let mid = start + delta;
        let end = mid + delta;
        render(input(vec![
            egui::Event::PointerMoved(start),
            egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]));
        render(input(vec![egui::Event::PointerMoved(mid)]));
        // 再移动一帧，验证单次按压最多只派发一次 StartDrag。
        render(input(vec![egui::Event::PointerMoved(end)]));
        render(input(vec![egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]));
        collected.into_inner()
    }

    #[test]
    fn card_drag_threshold_disambiguates_paste_from_start_drag() {
        let entry = short_text_entry(88);

        // 小于阈值的轻微抖动（总共移动 2px）：保持单击复制（RowAction::Paste），不触发 StartDrag。
        let jitter_actions = drag_row(
            &entry,
            |rect| pos2(rect.left() + 24.0, rect.bottom() - 16.0),
            Vec2::new(1.0, 0.5),
        );
        assert_eq!(jitter_actions, vec![RowAction::Paste(88)]);

        // 超过阈值的拖拽（移动 12px）：只派发一次 RowAction::StartDrag，且不误触发 Paste。
        let drag_actions = drag_row(
            &entry,
            |rect| pos2(rect.left() + 24.0, rect.bottom() - 16.0),
            Vec2::new(12.0, 0.0),
        );
        assert_eq!(drag_actions, vec![RowAction::StartDrag(88)]);
    }

    #[test]
    fn dragging_from_row_action_button_does_not_start_card_drag() {
        let entry = short_text_entry(99);
        // 卡片右上角的「删除」按钮区域。
        let actions = drag_row(
            &entry,
            |rect| pos2(rect.right() - 24.0, rect.top() + 18.0),
            Vec2::new(16.0, 0.0),
        );
        assert!(
            !actions.contains(&RowAction::StartDrag(99)),
            "在行内操作按钮上按住拖动不应启动卡片拖拽，实际动作: {actions:?}"
        );
    }

    #[test]
    fn dragging_from_group_action_button_does_not_start_card_drag() {
        let entry = short_text_entry(100);
        // 先在顶行扫描定位「分组」按钮坐标（点击后仅打开分组弹出菜单，不触发其他行内动作）。
        let mut group_btn_offset = None;
        for step in 1..40 {
            let x_ratio = step as f32 / 40.0;
            let (_, actions, popup_open) = click_row_detailed(&entry, &[], move |rect| {
                pos2(rect.left() + rect.width() * x_ratio, rect.top() + 16.0)
            });
            if actions.is_empty() && popup_open {
                group_btn_offset = Some(x_ratio);
                break;
            }
        }
        let x_ratio = group_btn_offset.expect("应在卡片顶部找到「分组」按钮");
        let actions = drag_row(
            &entry,
            |rect| pos2(rect.left() + rect.width() * x_ratio, rect.top() + 16.0),
            Vec2::new(16.0, 0.0),
        );
        assert!(
            !actions.contains(&RowAction::StartDrag(100)),
            "在「分组」按钮上按住拖动不应启动卡片拖拽，实际动作: {actions:?}"
        );
    }

    #[test]
    fn ctrl_n_opens_inline_group_create_and_respects_guards() {
        let ctrl = egui::Modifiers::COMMAND;
        let dispatch_key =
            |app: &mut super::PyClipApp, key: egui::Key, modifiers: egui::Modifiers| {
                let ctx = egui::Context::default();
                let raw = egui::RawInput {
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                };
                let output = ctx.run_ui(raw, |ui| {
                    app.handle_input(ui.ctx());
                });
                output.drop_without_applying_deltas();
            };

        // 1. IME 组合中、录制热键中、设置面板打开时，Ctrl+N 不应打开内联新建分组。
        for setup in [
            |a: &mut super::PyClipApp| a.ime_composing = true,
            |a: &mut super::PyClipApp| a.recording_hotkey = true,
            |a: &mut super::PyClipApp| a.settings_open = true,
        ] {
            let mut app = test_app(None);
            setup(&mut app);
            dispatch_key(&mut app, egui::Key::N, ctrl);
            assert!(
                app.group_inline_mode.is_none(),
                "处于受保护状态时 Ctrl+N 不应打开内联新建分组"
            );
        }

        // 2. 正常状态下 Ctrl+N 打开内联新建分组，阻止失焦自动隐藏，按 Esc 关闭内联条。
        let mut app = test_app(None);
        assert!(app.can_auto_hide());
        dispatch_key(&mut app, egui::Key::N, ctrl);
        assert!(matches!(
            app.group_inline_mode,
            Some(super::GroupInlineMode::Create { .. })
        ));
        assert!(!app.can_auto_hide(), "打开内联分组条时不应触发失焦自动隐藏");

        dispatch_key(&mut app, egui::Key::Escape, egui::Modifiers::NONE);
        assert!(app.group_inline_mode.is_none());
        assert!(app.can_auto_hide());
    }

    #[test]
    fn group_inline_bar_renders_and_handles_crud_events() {
        let palette = Palette::for_mode(ThemeMode::Dark);
        let ctx = egui::Context::default();
        let mut app = test_app(None);

        // 塞入足够多分组，验证横向滚动条在 420px 宽度下可正常无头渲染。
        let many_groups: Vec<pyclip_core::ClipGroup> = (1..=12)
            .map(|i| pyclip_core::ClipGroup {
                id: i,
                name: format!("分组项目-{i}"),
                sort_order: i,
                created_at: "2026-12-28 08:00:00".to_owned(),
            })
            .collect();
        app.handle_event(
            &ctx,
            super::AppEvent::GroupsLoaded {
                result: Ok(many_groups.clone()),
            },
        );
        assert_eq!(app.groups.len(), 12);

        let modes = vec![
            None,
            Some(super::GroupInlineMode::Create {
                name: "工作模板".to_owned(),
                error: None,
                pending_focus: true,
            }),
            Some(super::GroupInlineMode::Rename {
                id: 1,
                name: "工作常用".to_owned(),
                error: None,
                pending_focus: true,
            }),
            Some(super::GroupInlineMode::DeleteConfirm {
                id: 1,
                name: "分组项目-1".to_owned(),
            }),
        ];
        for mode in modes {
            app.group_inline_mode = mode;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(super::WINDOW_WIDTH, 800.0),
                )),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    app.render_group_bar(ui, &palette);
                });
            });
            output.drop_without_applying_deltas();
        }

        // 1. 在「全部」视图中删除分组 3：保留条目，仅清空其 group_id。
        let mut grouped = short_text_entry(101);
        grouped.group_id = Some(3);
        app.list.entries = vec![grouped];
        app.list.filter = crate::list::Filter::All;
        app.handle_event(
            &ctx,
            super::AppEvent::GroupDeleted {
                id: 3,
                result: Ok(()),
            },
        );
        assert_eq!(app.list.filter, crate::list::Filter::All);
        assert!(app.groups.iter().all(|g| g.id != 3));
        assert_eq!(app.list.entries[0].group_id, None);

        // 2. 删除当前正在查看的分组 2：应切回「全部」并重置分页状态。
        let mut grouped2 = short_text_entry(102);
        grouped2.group_id = Some(2);
        app.list.entries = vec![grouped2];
        app.list.filter = crate::list::Filter::Group(2);
        app.handle_event(
            &ctx,
            super::AppEvent::GroupDeleted {
                id: 2,
                result: Ok(()),
            },
        );
        assert_eq!(app.list.filter, crate::list::Filter::All);
        assert!(app.groups.iter().all(|g| g.id != 2));
    }

    #[test]
    fn clip_editor_group_assignment_dirty_tracking_and_save_persists() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("editor_groups.db");
        let db = pyclip_core::Db::open(&db_path).unwrap();
        let entry_id = db
            .add_entry(
                "TEXT",
                "snippet for group",
                "hash_snippet_for_group",
                Some("snippet for group"),
                None,
            )
            .unwrap();
        let group = db.create_group("Snippets").unwrap();
        drop(db);

        let ctx = egui::Context::default();
        let session = super::DbSession::open(&db_path, &ctx).unwrap();
        let mut app = test_app(Some(session));
        app.groups = vec![group.clone()];
        let mut summary = short_text_entry(entry_id);
        summary.preview = Some("snippet for group".to_owned());
        app.list.entries = vec![summary];

        app.open_editor(entry_id, super::EditorFocusTarget::Content);
        {
            let editor = app.editor.as_mut().unwrap();
            assert_eq!(editor.group_id, None);
            assert!(!editor.is_dirty());
            editor.group_id = Some(group.id);
            assert!(
                editor.is_dirty(),
                "仅修改所属分组也应将编辑器标记为有未保存更改"
            );
        }

        app.submit_editor_save(false);

        // 轮询后台事件直到保存完成。
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.editor.is_some() && Instant::now() < deadline {
            app.poll_events(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.editor.is_none(), "保存成功后编辑器应关闭");

        let db = pyclip_core::Db::open(&db_path).unwrap();
        let reloaded = db.get_by_id(entry_id).unwrap().unwrap();
        assert_eq!(reloaded.group_id, Some(group.id));
    }

    #[test]
    fn grouped_row_renders_badge_and_preserves_fixed_row_height() {
        let group = pyclip_core::ClipGroup {
            id: 5,
            name: "开发常用".to_owned(),
            sort_order: 1,
            created_at: "2026-12-28 08:00:00".to_owned(),
        };
        let mut entry = short_text_entry(55);
        entry.group_id = Some(5);
        entry.note = Some("API token template".to_owned());
        let (rect, actions, popup_open) = click_row_detailed(&entry, &[group], |r| {
            pos2(r.left() + 24.0, r.bottom() - 16.0)
        });
        assert!((rect.height() - ROW_HEIGHT).abs() < 0.01);
        assert!(!popup_open);
        assert_eq!(actions, vec![RowAction::Paste(55)]);
    }

    #[test]
    fn custom_group_view_preserves_keyboard_shortcuts() {
        let mut app = test_app(None);
        let mut a = short_text_entry(10);
        a.group_id = Some(7);
        let mut b = short_text_entry(11);
        b.group_id = Some(7);
        app.list.filter = crate::list::Filter::Group(7);
        app.list.entries = vec![a, b];
        app.list.select_index(0);

        let ctx = egui::Context::default();
        let send = |app: &mut super::PyClipApp, key: egui::Key, modifiers: egui::Modifiers| {
            let raw = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                app.handle_input(ui.ctx());
            });
            output.drop_without_applying_deltas();
        };

        // ArrowDown -> 选中第 2 项 (id=11)
        send(&mut app, egui::Key::ArrowDown, egui::Modifiers::NONE);
        assert_eq!(app.list.selected_id(), Some(11));

        // Enter -> 自动粘贴选中项 (id=11)
        send(&mut app, egui::Key::Enter, egui::Modifiers::NONE);
        // Ctrl+1 -> 选中并粘贴第 1 项 (id=10)
        send(&mut app, egui::Key::Num1, egui::Modifiers::COMMAND);
        // F2 -> 打开编辑当前选中项 (id=10)
        send(&mut app, egui::Key::F2, egui::Modifiers::NONE);
        // 关闭编辑器后再测 Delete (id=10)
        app.editor = None;
        send(&mut app, egui::Key::Delete, egui::Modifiers::NONE);

        assert_eq!(
            app.dispatched_row_actions,
            vec![
                RowAction::PasteAuto(11),
                RowAction::PasteAuto(10),
                RowAction::Edit(10),
                RowAction::Delete(10),
            ]
        );
    }

    #[test]
    fn non_search_focused_blocks_enter_shortcuts_in_list_router() {
        for (key, modifiers) in [
            (egui::Key::Enter, egui::Modifiers::NONE),
            (egui::Key::Enter, egui::Modifiers::SHIFT),
            (
                egui::Key::Enter,
                egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
            ),
        ] {
            let ctx = egui::Context::default();
            let raw = egui::RawInput {
                events: vec![
                    egui::Event::ModifiersChanged(modifiers),
                    egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    },
                ],
                ..Default::default()
            };
            let mut action = None;
            let mut still_present = false;
            let output = ctx.run_ui(raw, |ui| {
                action = consume_list_keyboard_action(ui.ctx(), false, 6, false, true, true);
                still_present = ui.ctx().input(|input| input.key_pressed(key));
            });
            output.drop_without_applying_deltas();
            assert_eq!(
                action, None,
                "非搜索控件聚焦时 {modifiers:?}+{key:?} 不得触发列表快捷粘贴"
            );
            assert!(still_present, "非搜索控件聚焦时 Enter 按键不得被列表消费");
        }
    }

    #[test]
    fn post_widget_enter_activates_focused_buttons_without_pasting() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let palette = Palette::for_mode(ThemeMode::Dark);
        let key_event = |key: egui::Key| {
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                egui::Event::Key {
                    key,
                    physical_key: Some(key),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        // 1. 筛选按钮聚焦后按 Enter：应切换筛选，不得触发粘贴。
        {
            let ctx = egui::Context::default();
            let mut app = test_app(None);
            app.list.entries = vec![short_text_entry(101), short_text_entry(102)];
            app.list.select_index(0);
            assert_eq!(app.list.filter, Filter::All);

            let run = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    focused: true,
                    events,
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    let ui_ctx = ui.ctx().clone();
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.render_search(ui, &palette, &ui_ctx);
                        app.render_filters(ui, &palette);
                    });
                    app.handle_input(&ui_ctx);
                });
                out.drop_without_applying_deltas();
            };

            run(&mut app, vec![]);
            // 从搜索框 Tab 两次到第二个筛选按钮（收藏）。
            let search_id = app.search_id.expect("search_id 应已记录");
            ctx.memory_mut(|m| m.request_focus(search_id));
            run(&mut app, vec![]);
            run(&mut app, key_event(egui::Key::Tab));
            run(&mut app, key_event(egui::Key::Tab));
            let focused = ctx.memory(|m| m.focused());
            assert!(
                focused.is_some() && focused != Some(search_id),
                "Tab 后应聚焦到筛选按钮"
            );

            run(&mut app, key_event(egui::Key::Enter));
            assert_eq!(
                app.list.filter,
                Filter::Text,
                "聚焦「文本」筛选按钮按 Enter 应切换筛选"
            );
            assert!(
                app.dispatched_row_actions.is_empty(),
                "聚焦筛选按钮按 Enter 不得劫持为粘贴条目"
            );
        }

        // 2. 清空确认条中的取消按钮聚焦后按 Enter：应关闭确认条，不得触发粘贴。
        {
            let ctx = egui::Context::default();
            let mut app = test_app(None);
            app.list.entries = vec![short_text_entry(201)];
            app.list.select_index(0);
            app.clear_confirm_open = true;

            let run = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    focused: true,
                    events,
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    let ui_ctx = ui.ctx().clone();
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.render_clear_confirm(ui, &palette);
                    });
                    app.handle_input(&ui_ctx);
                });
                out.drop_without_applying_deltas();
            };

            run(&mut app, vec![]);
            // 依次 Tab 到确认面板的最后一个按钮（「取消」）。
            for _ in 0..5 {
                run(&mut app, key_event(egui::Key::Tab));
            }
            assert!(ctx.memory(|m| m.focused()).is_some());
            run(&mut app, key_event(egui::Key::Enter));
            assert!(
                !app.clear_confirm_open,
                "聚焦确认面板取消按钮按 Enter 应关闭确认面板"
            );
            assert!(
                app.dispatched_row_actions.is_empty(),
                "聚焦清空确认按钮按 Enter 不得劫持为粘贴条目"
            );
        }

        // 3. 卡片内操作按钮聚焦后按 Enter：应触发对应行操作（删除/收藏/编辑），不得额外触发 PasteAuto。
        {
            let ctx = egui::Context::default();
            let mut app = test_app(None);
            app.list.entries = vec![short_text_entry(301)];
            app.list.select_index(0);

            let run = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    focused: true,
                    events,
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    let ui_ctx = ui.ctx().clone();
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.render_list(ui, &palette, &ui_ctx);
                    });
                    app.handle_input(&ui_ctx);
                });
                out.drop_without_applying_deltas();
            };

            run(&mut app, vec![]);
            // 第 1 次 Tab 聚焦卡片本身，第 2 次 Tab 聚焦卡片内第一个操作按钮（「删除」）。
            run(&mut app, key_event(egui::Key::Tab));
            run(&mut app, key_event(egui::Key::Tab));
            assert!(ctx.memory(|m| m.focused()).is_some());
            run(&mut app, key_event(egui::Key::Enter));
            assert_eq!(
                app.dispatched_row_actions,
                vec![RowAction::Delete(301)],
                "聚焦行内操作按钮按 Enter 应仅激活该按钮，不得触发 PasteAuto"
            );
        }

        // 4. 底栏重试按钮可聚焦并响应 Enter 与 Space，且不得触发粘贴。
        for activate_key in [egui::Key::Enter, egui::Key::Space] {
            let ctx = egui::Context::default();
            let mut app = test_app(None);
            app.list.entries = vec![short_text_entry(401)];
            app.list.select_index(0);
            app.list.has_more = true;
            app.list.more_error = Some("模拟分页失败".to_owned());

            let run = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(screen),
                    focused: true,
                    events,
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    let ui_ctx = ui.ctx().clone();
                    egui::CentralPanel::default().show(ui, |ui| {
                        app.render_footer(ui, &palette);
                    });
                    app.handle_input(&ui_ctx);
                });
                out.drop_without_applying_deltas();
            };

            run(&mut app, vec![]);
            run(&mut app, key_event(egui::Key::Tab));
            assert!(
                ctx.memory(|m| m.focused()).is_some(),
                "more_error 存在时底栏重试控件应为可聚焦按钮"
            );
            run(&mut app, key_event(activate_key));
            assert_eq!(
                app.list.more_error.as_deref(),
                Some("数据库尚未打开"),
                "底栏重试按钮聚焦后按 {activate_key:?} 应触发 retry_more 并重新调用 load_more"
            );
            assert!(
                app.dispatched_row_actions.is_empty(),
                "底栏重试按钮按 {activate_key:?} 不得劫持为粘贴条目"
            );
        }

        // 5. 无错误时底栏状态文字为非交互标签，Tab 不会聚焦。
        {
            let ctx = egui::Context::default();
            let mut app = test_app(None);
            app.list.entries = vec![short_text_entry(402)];
            app.list.more_error = None;

            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events: key_event(egui::Key::Tab),
                ..Default::default()
            };
            let out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    app.render_footer(ui, &palette);
                });
            });
            out.drop_without_applying_deltas();
            assert!(
                ctx.memory(|m| m.focused()).is_none(),
                "普通底栏状态文本不应参与键盘焦点"
            );
        }
    }

    #[test]
    fn ctrl_d_toggles_favorite_and_shift_delete_works_while_search_focused() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0));
        let palette = Palette::for_mode(ThemeMode::Dark);
        let mut app = test_app(None);
        app.list.entries = vec![short_text_entry(501), short_text_entry(502)];
        app.list.select_index(0);
        app.query = "abc".to_owned();
        app.list.query = "abc".to_owned();
        app.pending_focus = true;

        let run = |app: &mut super::PyClipApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            let out = ctx.run_ui(raw, |ui| {
                let ui_ctx = ui.ctx().clone();
                egui::CentralPanel::default().show(ui, |ui| {
                    app.render_search(ui, &palette, &ui_ctx);
                });
                app.handle_input(&ui_ctx);
            });
            out.drop_without_applying_deltas();
        };

        // 首帧聚焦搜索框。
        run(&mut app, vec![]);
        assert_eq!(ctx.memory(|m| m.focused()), app.search_id);

        // 搜索框聚焦且非空时按 Ctrl+D：应派发 ToggleFavorite(501)。
        run(
            &mut app,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                egui::Event::Key {
                    key: egui::Key::D,
                    physical_key: Some(egui::Key::D),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
            ],
        );
        assert_eq!(
            app.dispatched_row_actions,
            vec![RowAction::ToggleFavorite(501)]
        );
        assert!(app.list.entries[0].is_favorite);

        // 搜索框聚焦且非空时按 Shift+Delete：应派发 Delete(501) 并进入待删除状态。
        app.dispatched_row_actions.clear();
        // test_app(None) 无 DB 会话，上一步 ToggleFavorite 触发了 reload_first 置位 loading_first。
        app.list.loading_first = false;
        run(
            &mut app,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::SHIFT),
                egui::Event::Key {
                    key: egui::Key::Delete,
                    physical_key: Some(egui::Key::Delete),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::SHIFT,
                },
            ],
        );
        assert_eq!(app.dispatched_row_actions, vec![RowAction::Delete(501)]);
        assert!(app.pending_delete.is_some());

        // 清空查询后按 Ctrl+Z：应撤销待删除条目。
        app.query.clear();
        app.list.query.clear();
        run(
            &mut app,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::COMMAND),
                egui::Event::Key {
                    key: egui::Key::Z,
                    physical_key: Some(egui::Key::Z),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
            ],
        );
        assert!(app.pending_delete.is_none());
        assert_eq!(app.list.entries.len(), 2);
        assert_eq!(app.list.entries[0].id, 501);
    }
}
