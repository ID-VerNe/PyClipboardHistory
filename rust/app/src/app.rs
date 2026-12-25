//! GUI 主界面：历史列表、搜索、筛选与核心交互。
//!
//! Step 5 首次接入真实数据库与剪贴板监听：
//! - 查询在线程池外通过 `DbSession` 异步执行，UI 不阻塞；
//! - 剪贴板捕获通过 mpsc + `request_repaint` 增量刷新列表；
//! - 列表使用 `ScrollArea::show_rows` 虚拟化，仅渲染可视行。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, FontId, Margin, Rect, RichText, Stroke, Vec2, pos2};
use pyclip_core::{CaptureEvent, HistoryEntry};

use crate::debounce::{DEFAULT_DEBOUNCE, QueryDebounce};
use crate::fonts;
use crate::format::TimestampFormatter;
use crate::list::{Filter, ListState, RowAction, should_trigger_fuzzy};
use crate::platform;
use crate::preview::{HoverOutcome, HoverState, PreviewCache, PreviewState, panel_layout};
use crate::session::{AppEvent, DbRequest, DbSession};
use crate::system::{self, SystemAction};
use crate::theme;
use crate::thumbnails::{ThumbnailCache, ThumbnailState};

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

const ACCENT: Color32 = Color32::from_rgb(124, 92, 255);

/// 主题相关的配色，尽量贴近 Electron 版的暗色卡片风格。
struct Palette {
    bg: Color32,
    card: Color32,
    card_selected: Color32,
    field: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    on_accent: Color32,
    favorite: Color32,
    danger: Color32,
    warning_bg: Color32,
    warning_text: Color32,
}

impl Palette {
    fn for_theme(theme: egui::Theme) -> Self {
        match theme {
            egui::Theme::Dark => Self {
                bg: Color32::from_rgb(24, 24, 28),
                card: Color32::from_rgb(37, 37, 43),
                card_selected: Color32::from_rgb(50, 44, 72),
                field: Color32::from_rgb(31, 31, 36),
                border: Color32::from_rgb(58, 58, 68),
                text: Color32::from_rgb(236, 236, 242),
                muted: Color32::from_rgb(148, 148, 160),
                accent: ACCENT,
                on_accent: Color32::WHITE,
                favorite: Color32::from_rgb(245, 190, 80),
                danger: Color32::from_rgb(240, 120, 130),
                warning_bg: Color32::from_rgb(70, 32, 36),
                warning_text: Color32::from_rgb(255, 190, 190),
            },
            egui::Theme::Light => Self {
                bg: Color32::from_rgb(245, 245, 248),
                card: Color32::from_rgb(255, 255, 255),
                card_selected: Color32::from_rgb(241, 236, 255),
                field: Color32::from_rgb(255, 255, 255),
                border: Color32::from_rgb(220, 220, 228),
                text: Color32::from_rgb(32, 32, 38),
                muted: Color32::from_rgb(112, 112, 124),
                accent: ACCENT,
                on_accent: Color32::WHITE,
                favorite: Color32::from_rgb(214, 142, 20),
                danger: Color32::from_rgb(200, 52, 64),
                warning_bg: Color32::from_rgb(253, 232, 232),
                warning_text: Color32::from_rgb(160, 32, 32),
            },
        }
    }
}

/// 一条短暂提示（4 秒后自动消失）。
struct Notice {
    text: String,
    until: Instant,
}

/// GUI 应用状态。
pub struct PyClipApp {
    db_path: Option<PathBuf>,
    session: Option<DbSession>,
    thumbnails: Option<ThumbnailCache>,
    /// 悬停放大预览的纹理缓存（后台解码原图并缩放）。
    preview: Option<PreviewCache>,
    /// 悬停放大预览状态机：停留超过延迟才展开，离开图片卡片立即收起。
    hover_preview: HoverState,
    db_open_error: Option<String>,
    list: ListState,
    /// 搜索框实时文本；防抖后才写入 `list.query`。
    query: String,
    debounce: QueryDebounce,
    ime_composing: bool,
    ime_commit_frame: bool,
    auto_hide: bool,
    theme: egui::Theme,
    font_name: Option<String>,
    font_warning: Option<String>,
    /// 等待窗口真正获得焦点后再聚焦搜索框。
    pending_focus: bool,
    was_focused: bool,
    /// 至少获得过一次焦点后才允许失焦隐藏，也用于区分“首次显示”与“重新显示”。
    ever_focused: bool,
    /// 在此之前不允许失焦自动隐藏（程序化显示后的抑制期）。
    suppress_auto_hide_until: Option<Instant>,
    /// 启动后等待一次“补隐藏”：eframe 会在首帧渲染后强制显示窗口，
    /// 这里等它真正可见后再隐藏，确保开机自启时只驻留托盘。
    startup_hide_pending: bool,
    window_configured: bool,
    flags_reapplied: bool,
    scroll_to_top: bool,
    scroll_to_selected: bool,
    notice: Option<Notice>,
    /// 托盘、全局快捷键与单实例集成。
    system: Option<system::SystemIntegration>,
    shutdown_done: bool,
    startup_frame_logged: bool,
    startup_paint_logged: bool,
    startup_visible_logged: bool,
}

impl PyClipApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        no_auto_hide: bool,
        db_path: Option<PathBuf>,
    ) -> Self {
        let font = fonts::install(&cc.egui_ctx);
        let theme = theme::read_system_theme();
        cc.egui_ctx.set_theme(theme);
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
        println!("[theme] 系统主题: {}", theme::theme_name(theme));

        let mut app = Self {
            db_path,
            session: None,
            thumbnails: None,
            preview: None,
            hover_preview: HoverState::default(),
            db_open_error: None,
            list: ListState::new(),
            query: String::new(),
            debounce: QueryDebounce::new(DEFAULT_DEBOUNCE),
            ime_composing: false,
            ime_commit_frame: false,
            auto_hide: !no_auto_hide,
            theme,
            font_name: font.loaded.as_deref().map(fonts::display_name),
            font_warning: font.warning,
            pending_focus: true,
            was_focused: false,
            ever_focused: false,
            suppress_auto_hide_until: None,
            startup_hide_pending: true,
            window_configured: false,
            flags_reapplied: false,
            scroll_to_top: true,
            scroll_to_selected: false,
            notice: None,
            system: Some(system::SystemIntegration::install(&cc.egui_ctx)),
            shutdown_done: false,
            startup_frame_logged: false,
            startup_paint_logged: false,
            startup_visible_logged: false,
        };
        app.try_open_db(&cc.egui_ctx);
        app
    }

    /// 打开（或重新打开）数据库并启动后台会话。
    fn try_open_db(&mut self, ctx: &egui::Context) {
        // 先释放旧会话（停止监听与查询线程），再重新打开。
        self.session = None;
        self.thumbnails = None;
        self.preview = None;
        self.hover_preview = HoverState::default();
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
                self.session = Some(session);
                self.list = ListState::new();
                self.query.clear();
                self.debounce.reset();
                self.reload_first(true);
            }
            Err(err) => {
                eprintln!("[db] 打开数据库失败 {}: {err}", path.display());
                self.db_open_error = Some(format!("无法打开数据库\n{}\n{err}", path.display()));
            }
        }
    }

    /// 重置分页并查询第一页（使用已生效的筛选与搜索词）。
    fn reload_first(&mut self, clear_entries: bool) {
        if clear_entries {
            self.list.entries.clear();
        }
        // 列表内容即将整体更换，悬停放大预览的旧状态不再有效。
        self.hover_preview = HoverState::default();
        let (generation, filter, query) = self.list.begin_first();
        self.scroll_to_top = true;
        self.scroll_to_selected = false;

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
    fn poll_events(&mut self) {
        let mut events = Vec::new();
        if let Some(session) = self.session.as_ref() {
            while let Some(event) = session.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.handle_event(event);
        }
    }

    fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::FirstPage { generation, result } => match result {
                Ok(entries) => {
                    let count = entries.len();
                    if self.list.apply_first(generation, entries) {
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
            AppEvent::Captured(event) => {
                let (id, kind) = match &event {
                    CaptureEvent::Text(capture) => (capture.id, "文本"),
                    CaptureEvent::Image(capture) => (capture.id, "图片"),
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

    /// 窗口重新获得焦点：重置搜索/筛选并刷新第一页。
    ///
    /// egui 0.38 没有独立的“窗口已显示”事件，用焦点 false→true 近似；
    /// Step 7 接入托盘/快捷键后，真实的重新唤起也会触发同一逻辑。
    fn on_window_shown(&mut self) {
        self.query.clear();
        self.debounce.reset();
        self.list.filter = Filter::All;
        self.list.query.clear();
        self.scroll_to_top = true;
        self.pending_focus = true;
        self.notice = None;
        self.reload_first(false);
        println!("[list] 窗口重新显示：已重置搜索/筛选并刷新第一页");
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            until: Instant::now() + Duration::from_secs(4),
        });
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

    /// 处理托盘、全局快捷键与第二实例事件。
    ///
    /// 返回本帧是否执行了“显示窗口”。调用方用它在同一帧排除自动隐藏，
    /// 否则会紧接着下发 `Visible(false)` 抵消刚发出的显示命令。
    fn poll_system(&mut self, ctx: &egui::Context) -> bool {
        let (activation, was_visible, was_focused, shown) = {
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
            for event in events {
                match system::plan_action(event, visible) {
                    SystemAction::ShowWindow => {
                        system.show_window(event.label());
                        visible = true;
                        shown = true;
                    }
                    SystemAction::HideWindow => {
                        system.hide_window(event.label());
                        visible = false;
                    }
                    SystemAction::RequestClose => system.request_quit(event.label()),
                }
            }
            (system.take_activation(), was_visible, was_focused, shown)
        };

        // 窗口本来可见且聚焦时不会产生焦点切换，需要在这里主动重置；
        // 隐藏 → 显示的焦点切换由 `follow_focus_and_theme` 处理，避免重复刷新。
        if activation && was_visible && was_focused {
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
        println!("[system] 退出清理完成");
    }

    fn expire_notice(&mut self, ctx: &egui::Context) {
        let Some(notice) = &self.notice else {
            return;
        };
        let now = Instant::now();
        if now >= notice.until {
            self.notice = None;
        } else {
            ctx.request_repaint_after(notice.until.saturating_duration_since(now));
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
            if self.ever_focused {
                self.on_window_shown();
            }
            self.ever_focused = true;

            let theme = theme::read_system_theme();
            if theme != self.theme {
                self.theme = theme;
                ctx.set_theme(theme);
                println!("[theme] 跟随系统切换为: {}", theme::theme_name(theme));
            }
        }
        self.was_focused = focused;
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        let escape_pressed =
            ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        // Esc 只在自动隐藏模式下隐藏窗口；`--no-auto-hide` 用于调试/常驻可见，不应被 Esc 关闭。
        if escape_hides_window(self.auto_hide, escape_pressed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
            self.pending_focus = true;
        }
        if let Some(action) = consume_list_keyboard_input(
            ctx,
            &mut self.list,
            self.ime_composing || self.ime_commit_frame,
            &mut self.scroll_to_selected,
        ) {
            self.handle_row_action(ctx, action);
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
            self.reload_first(true);
            return;
        }
        if self.debounce.has_pending() {
            // IME 组合/提交帧会顺延截止时间；这里必须继续安排重绘，
            // 否则最终查询要等到光标闪烁或下一次输入才会触发。
            ctx.request_repaint_after(self.debounce.remaining(now));
        }
    }

    fn handle_row_action(&mut self, ctx: &egui::Context, action: RowAction) {
        match action {
            RowAction::Paste(id) => {
                let Some(entry) = self
                    .list
                    .entries
                    .iter()
                    .find(|entry| entry.id == id)
                    .cloned()
                else {
                    return;
                };
                if entry.data_type == "IMAGE" {
                    self.paste_image(ctx, &entry);
                    return;
                }
                match arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(entry.content.clone()))
                {
                    Ok(()) => {
                        println!("[paste] 已写回剪贴板并隐藏窗口: #{}", entry.id);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                    Err(err) => self.set_notice(format!("写入剪贴板失败：{err}")),
                }
            }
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
            RowAction::Delete(id) => {
                self.list.remove_entry(id);
                let result = match self.session.as_ref() {
                    Some(session) => session.send(DbRequest::Delete { id }),
                    None => Err("数据库尚未打开".to_owned()),
                };
                if let Err(err) = result {
                    self.set_notice(format!("删除失败：{err}"));
                    self.reload_first(false);
                }
            }
        }
    }

    /// 图片回贴：路径必须位于当前数据库的 images 目录内，读取原图后写入剪贴板。
    fn paste_image(&mut self, ctx: &egui::Context, entry: &HistoryEntry) {
        let Some(session) = self.session.as_ref() else {
            self.set_notice("数据库尚未打开，无法回贴图片");
            return;
        };
        let store = session.image_store();
        let path = Path::new(&entry.content);
        match store.decode_original_rgba(path) {
            Ok((width, height, rgba)) => {
                let image = arboard::ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: std::borrow::Cow::Owned(rgba),
                };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_image(image))
                {
                    Ok(()) => {
                        println!("[paste] 已写回图片并隐藏窗口: #{}", entry.id);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                    Err(err) => self.set_notice(format!("写入剪贴板图片失败：{err}")),
                }
            }
            Err(err) => self.set_notice(format!("读取原图失败：{err}")),
        }
    }

    fn render_header(&self, ui: &mut egui::Ui, palette: &Palette) {
        ui.label(
            RichText::new("剪贴板历史")
                .size(20.0)
                .strong()
                .color(palette.text),
        );
        let (hotkey, registered) = match self.system.as_ref() {
            Some(system) => (system.hotkey_label(), system.hotkey_registered()),
            None => (system::DEFAULT_HOTKEY, false),
        };
        let hotkey_text = if registered {
            format!("{hotkey} 开关窗口")
        } else {
            format!("{hotkey} 注册失败")
        };
        let subtitle = match &self.font_name {
            Some(font) => format!("Rust 原生 GUI · {hotkey_text} · 字体 {font}"),
            None => format!("Rust 原生 GUI · {hotkey_text}"),
        };
        ui.label(RichText::new(subtitle).size(11.0).color(palette.muted));
    }

    fn render_search(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.query)
                .id_salt("clipboard-search")
                .hint_text("搜索剪贴板历史（Ctrl+F）")
                .font(FontId::proportional(14.0))
                .text_color(palette.text)
                .frame(
                    egui::Frame::NONE
                        .fill(palette.field)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(10.0)
                        .inner_margin(Margin {
                            left: 12,
                            right: 12,
                            top: 9,
                            bottom: 9,
                        }),
                ),
        );
        if response.changed() {
            self.debounce.note_change(&self.query, Instant::now());
            // 输入事件所在帧的 logic 已经跑过，这里主动安排下一次轮询。
            ctx.request_repaint_after(DEFAULT_DEBOUNCE);
        }
        if self.pending_focus && ctx.input(|input| input.focused) {
            response.request_focus();
            self.pending_focus = false;
        }
    }

    fn render_filters(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            for filter in Filter::ALL {
                let selected = self.list.filter == filter;
                let (fill, text_color, border) = if selected {
                    (palette.accent, palette.on_accent, palette.accent)
                } else {
                    (palette.card, palette.muted, palette.border)
                };
                let button =
                    egui::Button::new(RichText::new(filter.label()).size(12.0).color(text_color))
                        .fill(fill)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(13.0)
                        .min_size(Vec2::new(0.0, 26.0));
                if ui.add(button).clicked() && self.list.filter != filter {
                    self.list.filter = filter;
                    self.reload_first(true);
                }
            }
        });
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
        let Some(notice) = &self.notice else {
            return;
        };
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(palette.warning_bg)
            .stroke(Stroke::new(1.0, palette.warning_text))
            .corner_radius(8.0)
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(&notice.text)
                        .size(11.0)
                        .color(palette.warning_text),
                );
            });
    }

    fn render_body(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        if let Some(error) = self.db_open_error.clone() {
            if error_card(ui, palette, &error, "重试打开数据库") {
                self.try_open_db(ctx);
            }
            return;
        }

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
                placeholder_card(ui, palette, "正在加载剪贴板历史…");
            } else if let Some(error) = self.list.error.clone() {
                if error_card(ui, palette, &error, "重试查询") {
                    self.reload_first(false);
                }
            } else {
                let (title, hint) = empty_message(self.list.filter, &self.list.query);
                placeholder_card(ui, palette, &format!("{title}\n{hint}"));
            }
            return;
        }

        self.render_list(ui, palette, ctx);
    }

    fn render_list(&mut self, ui: &mut egui::Ui, palette: &Palette, ctx: &egui::Context) {
        let formatter = TimestampFormatter::now();
        let mut actions = Vec::new();
        let mut want_more = false;
        // 本帧指针悬停的图片卡片（条目 id 与卡片矩形），供悬停放大预览使用。
        let mut hovered_image: Option<(i64, Rect)> = None;

        let total = self.list.entries.len();
        let footer_height = 24.0;
        let available = (ui.available_height() - footer_height).max(120.0);
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("history-list")
            .auto_shrink([false, false])
            .max_height(available);
        if self.scroll_to_top {
            scroll = scroll.vertical_scroll_offset(0.0);
        }

        {
            let entries = &self.list.entries;
            let selected_index = self.list.selected_index;
            let scroll_to_selected = self.scroll_to_selected && !self.scroll_to_top;
            let mut thumbnails = self.thumbnails.as_mut();
            scroll.show_rows(ui, ROW_HEIGHT, total, |ui, range| {
                let end = range.end;
                if scroll_to_selected {
                    if let Some(selected_idx) = selected_index {
                        let target = row_rect_in_viewport(
                            ui.max_rect(),
                            range.start,
                            selected_idx,
                            ui.spacing().item_spacing.y,
                        );
                        ui.scroll_to_rect(target, None);
                    }
                }
                for index in range {
                    if let Some(entry) = entries.get(index) {
                        if let Some(rect) = render_row(
                            ui,
                            palette,
                            entry,
                            selected_index == Some(index),
                            &formatter,
                            &mut actions,
                            thumbnails.as_deref_mut(),
                        ) {
                            hovered_image = Some((entry.id, rect));
                        }
                    }
                }
                if should_prefetch_more(end, selected_index, total) {
                    want_more = true;
                }
            });
        }

        self.scroll_to_top = false;
        self.scroll_to_selected = false;
        if want_more && self.list.has_more {
            self.load_more();
        }
        for action in actions {
            self.handle_row_action(ctx, action);
        }
        self.render_hover_preview(ctx, palette, hovered_image);
        self.render_footer(ui, palette);
    }

    /// 绘制图片卡片的悬停放大预览浮层。
    ///
    /// 指针在图片卡片上停留超过 `HOVER_DELAY` 后展开：高清预览未就绪时先用列表
    /// 缩略图占位，后台解码完成后替换为原图缩放图并标注原图尺寸。浮层直接画在
    /// 前景图层上、不注册任何交互，因此不会打断卡片的悬停/点击命中。
    fn render_hover_preview(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        hovered_image: Option<(i64, Rect)>,
    ) {
        let outcome = self
            .hover_preview
            .update(hovered_image.map(|(id, _)| id), Instant::now());
        let id = match outcome {
            HoverOutcome::Show(id) => id,
            HoverOutcome::Hidden { wake_in } => {
                if let Some(delay) = wake_in {
                    ctx.request_repaint_after(delay);
                }
                return;
            }
        };
        let Some((_, card_rect)) = hovered_image else {
            return;
        };
        let Some(entry) = self.list.entries.iter().find(|entry| entry.id == id) else {
            return;
        };
        let Some(cache) = self.preview.as_mut() else {
            return;
        };
        let preview = cache.get(&entry.content);
        let placeholder = match (entry.thumbnail_path.as_deref(), self.thumbnails.as_mut()) {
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
            PreviewState::Failed => return,
        };
        let resolution = texture.resolution();
        if resolution[0] == 0 || resolution[1] == 0 {
            return;
        }
        let layout = panel_layout(
            card_rect,
            [resolution[0] as u32, resolution[1] as u32],
            ctx.pixels_per_point(),
            ctx.content_rect(),
            caption.is_some(),
        );

        let layer = egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("image-hover-preview"),
        );
        let painter = ctx.layer_painter(layer);
        painter.rect(
            layout.panel,
            12.0,
            palette.card,
            Stroke::new(1.0, palette.accent),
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
        let (text, retry) = if self.list.loading_more {
            ("正在加载更多…".to_owned(), false)
        } else if self.list.more_error.is_some() {
            ("加载更多失败，点击重试".to_owned(), true)
        } else if self.list.has_more {
            ("滚动加载更多".to_owned(), false)
        } else {
            ("已加载全部".to_owned(), false)
        };
        ui.horizontal(|ui| {
            let label = ui.add(
                egui::Label::new(
                    RichText::new(format!("已加载 {count} 条 · {text}"))
                        .size(10.5)
                        .color(palette.muted),
                )
                .sense(egui::Sense::click()),
            );
            if retry && label.clicked() {
                self.list.retry_more();
                self.load_more();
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

        // 启动补隐藏：eframe 会在首帧渲染后无条件显示窗口，构造参数只能控制
        // 创建时的状态。这里等窗口真正可见后再隐藏一次，保证开机自启只驻留托盘。
        if self.startup_hide_pending {
            if shown_this_frame {
                // 启动瞬间用户已主动唤起窗口，尊重该操作。
                self.startup_hide_pending = false;
            } else if visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.startup_hide_pending = false;
                println!("[window] 启动完成，窗口保持隐藏（快捷键或托盘唤起）");
            } else if hwnd.is_some() {
                // eframe 还没执行完首帧显示，保持唤醒等待下一次判定。
                ctx.request_repaint();
            }
        }

        self.follow_focus_and_theme(ctx);
        self.track_ime(ctx);
        self.handle_input(ctx);
        self.poll_events();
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
            && should_auto_hide(
                self.auto_hide,
                focused,
                shown_this_frame,
                now,
                self.suppress_auto_hide_until,
            )
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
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
        let palette = Palette::for_theme(self.theme);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.bg))
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        self.render_header(ui, &palette);
                        self.render_font_warning(ui, &palette);
                        ui.add_space(10.0);
                        self.render_search(ui, &palette, &ctx);
                        ui.add_space(8.0);
                        self.render_filters(ui, &palette);
                        ui.add_space(8.0);
                        self.render_body(ui, &palette, &ctx);
                    });
            });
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

/// 渲染单行卡片。返回 `Some(rect)` 表示这是一张正被指针悬停的图片卡片
/// （`rect` 为卡片矩形），供上层绘制悬停放大预览。
fn render_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    entry: &HistoryEntry,
    selected: bool,
    formatter: &TimestampFormatter,
    actions: &mut Vec<RowAction>,
    thumbnails: Option<&mut ThumbnailCache>,
) -> Option<Rect> {
    let desired = Vec2::new(ui.available_width(), ROW_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    if !ui.is_rect_visible(rect) {
        return None;
    }

    let hovered = response.hovered();
    let (fill, stroke) = row_visuals(palette, selected, hovered);
    ui.painter().rect_filled(rect, 12.0, fill);
    ui.painter()
        .rect_stroke(rect, 12.0, stroke, egui::StrokeKind::Inside);
    if selected {
        let indicator = Rect::from_min_max(
            pos2(rect.left() + 3.0, rect.top() + 10.0),
            pos2(rect.left() + 6.0, rect.bottom() - 10.0),
        );
        ui.painter().rect_filled(indicator, 1.5, palette.accent);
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
        if entry.data_type == "IMAGE" {
            render_thumbnail(ui, palette, entry.thumbnail_path.as_deref(), thumbnails);
            ui.add_space(6.0);
        }

        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // 卡片内的展示文字必须关闭文本选区（selectable(false)）：
                // egui 0.38 默认可选中 Label 会注册 click_and_drag，在命中测试中
                // 盖过整行的点击响应，导致点在文字上时卡片不触发回贴。
                ui.add(
                    egui::Label::new(
                        RichText::new(type_label(&entry.data_type))
                            .size(10.0)
                            .strong()
                            .color(palette.accent),
                    )
                    .selectable(false),
                );
                if entry.is_favorite {
                    ui.add(
                        egui::Label::new(
                            RichText::new("已收藏").size(10.0).color(palette.favorite),
                        )
                        .selectable(false),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if action_button(ui, "删除", palette, palette.danger).clicked() {
                        actions.push(RowAction::Delete(entry.id));
                    }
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
                    if fav.clicked() {
                        actions.push(RowAction::ToggleFavorite(entry.id));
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
            });

            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(preview_text(entry))
                        .size(13.0)
                        .color(palette.text),
                )
                .truncate()
                .selectable(false),
            );
        });
    });

    if response.clicked() {
        actions.push(RowAction::Paste(entry.id));
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if entry.data_type == "IMAGE" {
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

fn action_button(
    ui: &mut egui::Ui,
    label: &str,
    palette: &Palette,
    color: Color32,
) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(11.0).color(color))
            .fill(palette.field)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(6.0)
            .min_size(Vec2::new(0.0, 20.0)),
    )
}

fn type_label(data_type: &str) -> &str {
    match data_type {
        "TEXT" => "TEXT",
        "IMAGE" => "IMAGE",
        "FILES" => "FILES",
        other => other,
    }
}

/// 行内预览：单行显示，换行/制表符折叠为空格，最多 240 个字符。
fn preview_text(entry: &HistoryEntry) -> String {
    if entry.data_type == "IMAGE" {
        return "图片 · 点击贴回原图".to_owned();
    }
    let raw = entry
        .preview
        .as_deref()
        .filter(|preview| !preview.is_empty())
        .unwrap_or(&entry.content);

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
        Filter::Favorites => ("暂无收藏", "点击条目上的星标即可收藏。"),
    }
}

fn placeholder_card(ui: &mut egui::Ui, palette: &Palette, message: &str) {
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
            });
        });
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
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(action).size(12.0).color(palette.on_accent),
                        )
                        .fill(palette.accent)
                        .corner_radius(8.0),
                    )
                    .clicked()
                {
                    clicked = true;
                }
            });
        });
    clicked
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
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(action).size(11.0).color(palette.on_accent),
                            )
                            .fill(palette.accent)
                            .corner_radius(6.0),
                        )
                        .clicked()
                    {
                        clicked = true;
                    }
                });
            });
        });
    clicked
}

/// 判断 Esc 是否应隐藏窗口：仅当自动隐藏开启时生效。
///
/// `--no-auto-hide` 用于调试/常驻可见，此时 Esc 既不隐藏也不退出。
fn escape_hides_window(auto_hide: bool, escape_pressed: bool) -> bool {
    auto_hide && escape_pressed
}

/// 处理列表键盘导航与回车回贴；在 IME 组合或提交帧内完全放行，避免误触。
fn consume_list_keyboard_input(
    ctx: &egui::Context,
    list: &mut ListState,
    ime_busy: bool,
    scroll_to_selected: &mut bool,
) -> Option<RowAction> {
    if ime_busy {
        return None;
    }
    let (down, up, home, end, enter) = ctx.input_mut(|input| {
        (
            input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
            input.consume_key(egui::Modifiers::NONE, egui::Key::Home),
            input.consume_key(egui::Modifiers::NONE, egui::Key::End),
            input.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
        )
    });

    let navigated = if down {
        list.select_next().is_some()
    } else if up {
        list.select_prev().is_some()
    } else if home {
        list.select_first().is_some()
    } else if end {
        list.select_last().is_some()
    } else {
        false
    };
    if navigated {
        *scroll_to_selected = true;
    }

    if enter && !list.loading_first {
        return list
            .selected_entry()
            .map(|entry| RowAction::Paste(entry.id));
    }
    None
}

/// 计算单行卡片的背景色与描边样式：键盘选中态与指针悬停态保持明显区分。
fn row_visuals(palette: &Palette, selected: bool, hovered: bool) -> (Color32, Stroke) {
    if selected {
        (palette.card_selected, Stroke::new(1.5, palette.accent))
    } else if hovered {
        (palette.card, Stroke::new(1.0, palette.accent))
    } else {
        (palette.card, Stroke::new(1.0, palette.border))
    }
}

/// 在 `ScrollArea::show_rows` 视口坐标系中计算指定行的矩形，支持跨屏跳转到任意下标。
fn row_rect_in_viewport(
    viewport_max_rect: Rect,
    visible_start: usize,
    target_index: usize,
    item_spacing_y: f32,
) -> Rect {
    let row_height_with_spacing = ROW_HEIGHT + item_spacing_y;
    let content_top = viewport_max_rect.top() - visible_start as f32 * row_height_with_spacing;
    let row_top = content_top + target_index as f32 * row_height_with_spacing;
    Rect::from_min_max(
        pos2(viewport_max_rect.left(), row_top),
        pos2(viewport_max_rect.right(), row_top + ROW_HEIGHT),
    )
}

/// 当可见尾部或键盘选中项进入 `PREFETCH_ROWS` 阈值时触发下一页预取。
fn should_prefetch_more(visible_end: usize, selected_index: Option<usize>, total: usize) -> bool {
    visible_end.saturating_add(PREFETCH_ROWS) >= total
        || selected_index.is_some_and(|idx| idx.saturating_add(PREFETCH_ROWS + 1) >= total)
}

/// 判断当前帧是否应因失焦自动隐藏窗口（调用方只在窗口确实可见时调用）。
///
/// 规则：
/// - `--no-auto-hide` 永不自动隐藏；
/// - 窗口已聚焦时不隐藏；
/// - 本帧刚执行了程序化显示时，焦点状态尚是旧值，必须排除；
/// - 程序化显示后的抑制期内同样不隐藏，等待 winit 的 Focus 生效。
///
/// 是否“曾经聚焦过”不参与判定：窗口可能因系统拒绝前台激活而从未收到焦点，
/// 此时点击其他位置仍必须能关闭面板。
fn should_auto_hide(
    auto_hide: bool,
    focused: bool,
    shown_this_frame: bool,
    now: Instant,
    suppress_until: Option<Instant>,
) -> bool {
    if !auto_hide || focused || shown_this_frame {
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
        ListState, Margin, PREFETCH_ROWS, Palette, ROW_HEIGHT, Rect, RowAction, Vec2,
        consume_list_keyboard_input, escape_hides_window, pos2, render_row, row_rect_in_viewport,
        row_visuals, should_auto_hide, should_prefetch_more,
    };
    use crate::format::TimestampFormatter;
    use eframe::egui::Pos2;
    use pyclip_core::HistoryEntry;
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    /// 用无头 egui 在卡片上模拟一次真实左键点击（移动 → 按下 → 抬起）。
    ///
    /// `point` 接收卡片矩形并返回点击位置；返回卡片矩形与本次点击触发的行内操作。
    fn click_row(entry: &HistoryEntry, point: impl Fn(Rect) -> Pos2) -> (Rect, Vec<RowAction>) {
        let palette = Palette::for_theme(egui::Theme::Dark);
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
                                let _ = render_row(
                                    ui,
                                    &palette,
                                    entry,
                                    false,
                                    &formatter,
                                    &mut actions.borrow_mut(),
                                    None,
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
        (rect, triggered)
    }

    /// 用无头 egui 把指针移到卡片上的指定位置，返回 `render_row` 报告的
    /// 悬停图片卡片矩形（仅悬停的图片卡片会返回 `Some`）。
    fn hover_row(entry: &HistoryEntry, point: impl Fn(Rect) -> Pos2) -> Option<Rect> {
        let palette = Palette::for_theme(egui::Theme::Dark);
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
                                let result = render_row(
                                    ui,
                                    &palette,
                                    entry,
                                    false,
                                    &formatter,
                                    &mut actions.borrow_mut(),
                                    None,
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
    fn long_text_entry(id: i64) -> HistoryEntry {
        let text = "The quick brown fox jumps over the lazy dog. ".repeat(6);
        HistoryEntry {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "TEXT".to_owned(),
            preview: Some(text.clone()),
            content: text,
            thumbnail_path: None,
            is_favorite: false,
        }
    }

    fn image_entry(id: i64) -> HistoryEntry {
        HistoryEntry {
            id,
            timestamp: "2020-01-01 08:00:00".to_owned(),
            data_type: "IMAGE".to_owned(),
            content: "C:/images/img_1.png".to_owned(),
            preview: Some("[Image]".to_owned()),
            thumbnail_path: None,
            is_favorite: false,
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
    fn hovering_image_card_reports_card_rect_for_zoom_preview() {
        // 悬停在图片卡片上：返回卡片矩形（供悬停放大预览定位）。
        let image = image_entry(11);
        let card = hover_row(&image, |r| r.center()).expect("悬停图片卡片应返回卡片矩形");
        assert!((card.height() - ROW_HEIGHT).abs() < 0.01);
        assert!(card.width() > 300.0);

        // 悬停在文本卡片上：不触发图片放大预览。
        let text = long_text_entry(12);
        assert!(hover_row(&text, |r| r.center()).is_none());

        // 指针在卡片外：不触发。
        assert!(hover_row(&image, |r| pos2(r.left() - 30.0, r.center().y)).is_none());
    }

    #[test]
    fn every_card_point_pastes_or_triggers_only_its_button() {
        let entry = long_text_entry(3);
        let cols = 16;
        let rows = 10;
        let mut paste = 0;
        let mut favorite = 0;
        let mut delete = 0;
        for row in 0..rows {
            for col in 0..cols {
                let (_, actions) = click_row(&entry, move |r| {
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
                    [RowAction::Delete(id)] => {
                        assert_eq!(*id, 3);
                        delete += 1;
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
            favorite > 0 && delete > 0,
            "网格扫描应覆盖收藏/删除按钮：favorite={favorite}, delete={delete}"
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
            now,
            Some(suppress_until)
        ));
        // 抑制期内焦点尚未稳定：保持可见。
        assert!(!should_auto_hide(
            true,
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
            now + Duration::from_millis(400),
            Some(now + Duration::from_millis(300))
        ));
        // 没有任何抑制期时，失焦立即隐藏。
        assert!(should_auto_hide(true, false, false, now, None));
    }

    #[test]
    fn hides_even_if_window_never_received_focus() {
        // 回归：开机自启等场景下窗口可能从未收到焦点事件（例如系统拒绝前台激活），
        // 旧实现要求“曾经聚焦过”才允许自动隐藏，导致点击其他位置无法关闭面板。
        let now = Instant::now();
        assert!(should_auto_hide(true, false, false, now, None));
    }

    #[test]
    fn never_auto_hides_without_auto_hide() {
        let now = Instant::now();
        assert!(!should_auto_hide(false, false, false, now, None));
        assert!(!should_auto_hide(
            false,
            false,
            false,
            now + Duration::from_secs(10),
            Some(now)
        ));
    }

    fn key_press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn run_ime_and_keys(
        ctx: &egui::Context,
        list: &mut ListState,
        ime_composing: &mut bool,
        ime_commit_frame: &mut bool,
        scroll_to_selected: &mut bool,
        events: Vec<egui::Event>,
    ) -> Option<RowAction> {
        let mut action = None;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            let ctx = ui.ctx();
            // 复现 PyClipApp::logic 中的顺序：先 track_ime 再 handle_input。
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
                *ime_composing = active;
            }
            *ime_commit_frame = committed;

            action = consume_list_keyboard_input(
                ctx,
                list,
                *ime_composing || *ime_commit_frame,
                scroll_to_selected,
            );
        });
        output.drop_without_applying_deltas();
        action
    }

    #[test]
    fn keyboard_navigation_and_enter_paste_work_and_ignore_empty_or_loading() {
        let ctx = egui::Context::default();
        let mut list = ListState::new();
        let mut ime_composing = false;
        let mut ime_commit_frame = false;
        let mut scroll_to_selected = false;

        // 空列表时按回车不触发回贴。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::Enter)],
        );
        assert_eq!(action, None);
        assert!(!scroll_to_selected);

        // 加载首屏列表：默认选中第 0 行。
        let (generation, _, _) = list.begin_first();
        list.apply_first(
            generation,
            vec![long_text_entry(10), long_text_entry(20), image_entry(30)],
        );
        assert_eq!(list.selected_index, Some(0));

        // ArrowDown -> 第 1 行，并请求滚动到选中项。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::ArrowDown)],
        );
        assert_eq!(action, None);
        assert_eq!(list.selected_index, Some(1));
        assert!(scroll_to_selected);

        // End -> 最后一行（图片条目）。
        scroll_to_selected = false;
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::End)],
        );
        assert_eq!(action, None);
        assert_eq!(list.selected_index, Some(2));
        assert!(scroll_to_selected);

        // Enter -> 回贴当前选中行（图片或文本均走 RowAction::Paste(id)）。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::Enter)],
        );
        assert_eq!(action, Some(RowAction::Paste(30)));

        // Home -> 回到第 0 行；ArrowUp 保持在 0。
        run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::Home)],
        );
        assert_eq!(list.selected_index, Some(0));
        run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::ArrowUp)],
        );
        assert_eq!(list.selected_index, Some(0));

        // 首屏搜索加载中时按回车应被忽略。
        list.begin_first();
        assert!(list.loading_first);
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::Enter)],
        );
        assert_eq!(action, None);
    }

    #[test]
    fn ime_preedit_and_same_frame_commit_block_navigation_and_enter() {
        let ctx = egui::Context::default();
        let mut list = ListState::new();
        let (generation, _, _) = list.begin_first();
        list.apply_first(generation, vec![long_text_entry(1), long_text_entry(2)]);

        let mut ime_composing = false;
        let mut ime_commit_frame = false;
        let mut scroll_to_selected = false;

        // 中文输入法组合中：方向键与回车均不得移动选中项或触发回贴。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit {
                    text: "ni".to_owned(),
                    active_range_chars: None,
                }),
                key_press(egui::Key::ArrowDown),
                key_press(egui::Key::Enter),
            ],
        );
        assert!(ime_composing);
        assert_eq!(list.selected_index, Some(0));
        assert_eq!(action, None);
        assert!(!scroll_to_selected);

        // 组合提交帧：Commit 与 Enter 同帧到达，因先 track_ime 后 handle_input，必须拦截回车。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("你".to_owned())),
                key_press(egui::Key::Enter),
            ],
        );
        assert!(!ime_composing);
        assert!(ime_commit_frame);
        assert_eq!(action, None);

        // 下一帧无 IME 事件：回车恢复正常回贴。
        let action = run_ime_and_keys(
            &ctx,
            &mut list,
            &mut ime_composing,
            &mut ime_commit_frame,
            &mut scroll_to_selected,
            vec![key_press(egui::Key::Enter)],
        );
        assert!(!ime_commit_frame);
        assert_eq!(action, Some(RowAction::Paste(1)));
    }

    #[test]
    fn arrow_navigation_keeps_search_input_focused() {
        let ctx = egui::Context::default();
        let mut list = ListState::new();
        let (generation, _, _) = list.begin_first();
        list.apply_first(generation, vec![long_text_entry(1), long_text_entry(2)]);

        let mut query = "hello".to_owned();
        let mut scroll_to_selected = false;
        let mut pending_focus = true;

        let mut step = |events: Vec<egui::Event>| -> (bool, Option<usize>) {
            let mut search_focused = false;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 800.0))),
                focused: true,
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                consume_list_keyboard_input(ui.ctx(), &mut list, false, &mut scroll_to_selected);
                egui::CentralPanel::default().show(ui, |ui| {
                    let response =
                        ui.add(egui::TextEdit::singleline(&mut query).id_salt("clipboard-search"));
                    if pending_focus {
                        response.request_focus();
                        pending_focus = false;
                    }
                    search_focused = response.has_focus();
                });
            });
            output.drop_without_applying_deltas();
            (search_focused, list.selected_index)
        };

        step(vec![]);
        let (focused, _) = step(vec![]);
        assert!(focused, "搜索框应自动获得焦点");

        let (focused, selected) = step(vec![key_press(egui::Key::ArrowDown)]);
        assert_eq!(selected, Some(1));
        assert!(focused, "方向键导航后搜索框必须保持焦点");
    }

    #[test]
    fn scrolling_to_offscreen_selected_row_moves_scroll_viewport_and_prefetches() {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        });
        let total = 30;
        let target_index = 26;
        let mut scroll_to_selected = true;
        let mut last_range = 0..0;
        let mut last_offset_y = 0.0_f32;

        for frame in 0..8 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 400.0))),
                time: Some(frame as f64 * 0.1),
                ..Default::default()
            };
            let output = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let out = egui::ScrollArea::vertical()
                        .id_salt("test-history-list")
                        .auto_shrink([false, false])
                        .max_height(300.0)
                        .show_rows(ui, ROW_HEIGHT, total, |ui, range| {
                            if scroll_to_selected {
                                let target = row_rect_in_viewport(
                                    ui.max_rect(),
                                    range.start,
                                    target_index,
                                    ui.spacing().item_spacing.y,
                                );
                                ui.scroll_to_rect(target, None);
                            }
                            for _ in range.clone() {
                                ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), ROW_HEIGHT),
                                    egui::Sense::hover(),
                                );
                            }
                            last_range = range;
                        });
                    last_offset_y = out.state.clamped_offset().y;
                });
            });
            output.drop_without_applying_deltas();
            scroll_to_selected = false;
        }

        assert!(last_offset_y > 0.0, "滚动容器应向下滚动以展示选中行");
        assert!(
            last_range.contains(&target_index),
            "选中行 {target_index} 应进入可见范围 {last_range:?}"
        );

        // 即使视口尚未滚到底部，选中项进入 PREFETCH_ROWS 阈值也应触发预取。
        assert!(!should_prefetch_more(10, Some(20), total));
        assert!(should_prefetch_more(
            10,
            Some(total - PREFETCH_ROWS - 1),
            total
        ));
        assert!(should_prefetch_more(10, Some(total - 1), total));
    }

    #[test]
    fn selected_row_visuals_are_distinct_from_hover_in_both_themes() {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let palette = Palette::for_theme(theme);
            let normal = row_visuals(&palette, false, false);
            let hovered = row_visuals(&palette, false, true);
            let selected = row_visuals(&palette, true, false);
            assert_ne!(selected, normal);
            assert_ne!(selected, hovered);
            assert_ne!(selected.0, hovered.0, "选中态与悬停态背景色应明显区分");
            assert!(selected.1.width > hovered.1.width);
        }
    }
}
