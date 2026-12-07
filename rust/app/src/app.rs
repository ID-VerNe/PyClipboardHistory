//! GUI 外壳：窗口行为、中文界面与 IME PoC。
//!
//! Step 4 只验证窗口外壳与中文输入链路，列表使用演示数据，不读写数据库。

use eframe::egui::{self, Color32, FontId, Margin, RichText, Stroke, Vec2};

use crate::fonts;
use crate::platform;
use crate::theme;

pub const WINDOW_WIDTH: f32 = 420.0;
pub const WINDOW_HEIGHT: f32 = 800.0;

const ACCENT: Color32 = Color32::from_rgb(124, 92, 255);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Text,
    Image,
    Favorites,
}

const FILTERS: &[(Filter, &str)] = &[
    (Filter::All, "All"),
    (Filter::Text, "TEXT"),
    (Filter::Image, "IMAGE"),
    (Filter::Favorites, "Favorites"),
];

struct DemoEntry {
    kind: Filter,
    badge: &'static str,
    content: &'static str,
    meta: &'static str,
    favorite: bool,
}

const DEMO_ENTRIES: &[DemoEntry] = &[
    DemoEntry {
        kind: Filter::Text,
        badge: "文本",
        content: "今天下午三点在 3 号会议室开产品评审会，记得带上原型稿和需求清单。",
        meta: "2 分钟前",
        favorite: false,
    },
    DemoEntry {
        kind: Filter::Text,
        badge: "文本",
        content: "SELECT id, content, created_at FROM history WHERE favorite = 1 ORDER BY created_at DESC;",
        meta: "5 分钟前",
        favorite: true,
    },
    DemoEntry {
        kind: Filter::Image,
        badge: "图片",
        content: "截图 1920×1080 · 1.2 MB · 已写入演示缓存",
        meta: "18 分钟前",
        favorite: false,
    },
    DemoEntry {
        kind: Filter::Text,
        badge: "文本",
        content: "https://github.com/ID-VerNe/PyClipboardHistory",
        meta: "32 分钟前",
        favorite: false,
    },
    DemoEntry {
        kind: Filter::Text,
        badge: "文本",
        content: "会议纪要：Step 4 只做窗口外壳与 IME PoC，不接数据库、不做列表逻辑。",
        meta: "1 小时前",
        favorite: true,
    },
];

impl DemoEntry {
    fn matches_filter(&self, filter: Filter) -> bool {
        match filter {
            Filter::All => true,
            Filter::Text => self.kind == Filter::Text,
            Filter::Image => self.kind == Filter::Image,
            Filter::Favorites => self.favorite,
        }
    }

    fn matches_query(&self, needle: &str) -> bool {
        needle.is_empty()
            || self.content.to_lowercase().contains(needle)
            || self.meta.to_lowercase().contains(needle)
            || self.badge.to_lowercase().contains(needle)
    }
}

/// 主题相关的配色，尽量贴近 Electron 版的暗色卡片风格。
struct Palette {
    bg: Color32,
    card: Color32,
    field: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    on_accent: Color32,
    warning_bg: Color32,
    warning_text: Color32,
}

impl Palette {
    fn for_theme(theme: egui::Theme) -> Self {
        match theme {
            egui::Theme::Dark => Self {
                bg: Color32::from_rgb(24, 24, 28),
                card: Color32::from_rgb(37, 37, 43),
                field: Color32::from_rgb(31, 31, 36),
                border: Color32::from_rgb(58, 58, 68),
                text: Color32::from_rgb(236, 236, 242),
                muted: Color32::from_rgb(148, 148, 160),
                accent: ACCENT,
                on_accent: Color32::WHITE,
                warning_bg: Color32::from_rgb(70, 32, 36),
                warning_text: Color32::from_rgb(255, 190, 190),
            },
            egui::Theme::Light => Self {
                bg: Color32::from_rgb(245, 245, 248),
                card: Color32::from_rgb(255, 255, 255),
                field: Color32::from_rgb(255, 255, 255),
                border: Color32::from_rgb(220, 220, 228),
                text: Color32::from_rgb(32, 32, 38),
                muted: Color32::from_rgb(112, 112, 124),
                accent: ACCENT,
                on_accent: Color32::WHITE,
                warning_bg: Color32::from_rgb(253, 232, 232),
                warning_text: Color32::from_rgb(160, 32, 32),
            },
        }
    }
}

pub struct PyClipApp {
    query: String,
    filter: Filter,
    /// 默认失焦隐藏；`--no-auto-hide` 时关闭。
    auto_hide: bool,
    theme: egui::Theme,
    font_name: Option<String>,
    font_warning: Option<String>,
    /// 等待窗口真正获得焦点后再聚焦搜索框。
    pending_focus: bool,
    was_focused: bool,
    /// 至少获得过一次焦点后才允许失焦隐藏，避免启动瞬间误隐藏。
    ever_focused: bool,
    window_configured: bool,
    flags_reapplied: bool,
    ime_events: u32,
    ime_reported: bool,
}

impl PyClipApp {
    pub fn new(cc: &eframe::CreationContext<'_>, no_auto_hide: bool) -> Self {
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

        Self {
            query: String::new(),
            filter: Filter::All,
            auto_hide: !no_auto_hide,
            theme,
            font_name: font.loaded.as_deref().map(fonts::display_name),
            font_warning: font.warning,
            pending_focus: true,
            was_focused: false,
            ever_focused: false,
            window_configured: false,
            flags_reapplied: false,
            ime_events: 0,
            ime_reported: false,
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
        if focused {
            self.ever_focused = true;
        }
        if focused && !self.was_focused {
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

        let ime_events = ctx.input(|input| {
            input
                .events
                .iter()
                .filter(|event| matches!(event, egui::Event::Ime(_)))
                .count()
        });
        self.ime_events += ime_events as u32;
    }

    fn ime_active(&self, ctx: &egui::Context) -> bool {
        ctx.output(|output| output.ime.is_some())
    }
}

impl eframe::App for PyClipApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.configure_window_once(frame);
        if let Some(hwnd) = window_hwnd(frame) {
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
        self.follow_focus_and_theme(ctx);
        self.handle_input(ctx);

        if self.auto_hide && self.ever_focused && !ctx.input(|input| input.focused) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        let palette = Palette::for_theme(self.theme);
        let active_filter = self.filter;
        let needle = self.query.trim().to_lowercase();
        let visible_entries: Vec<&DemoEntry> = DEMO_ENTRIES
            .iter()
            .filter(|entry| entry.matches_filter(active_filter) && entry.matches_query(&needle))
            .collect();

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette.bg))
            .show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("剪贴板历史")
                                .size(20.0)
                                .strong()
                                .color(palette.text),
                        );
                        ui.label(
                            RichText::new("Rust 原生 GUI · Step 4 · 演示数据")
                                .size(11.5)
                                .color(palette.muted),
                        );

                        if let Some(warning) = &self.font_warning {
                            ui.add_space(8.0);
                            egui::Frame::NONE
                                .fill(palette.warning_bg)
                                .stroke(Stroke::new(1.0, palette.warning_text))
                                .corner_radius(10.0)
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(warning)
                                            .size(11.5)
                                            .color(palette.warning_text),
                                    );
                                });
                        }

                        ui.add_space(10.0);
                        let search_width = ui.available_width();
                        let search = ui.add(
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
                                )
                                .desired_width(search_width),
                        );
                        if self.pending_focus && ctx.input(|input| input.focused) {
                            search.request_focus();
                            self.pending_focus = false;
                        }

                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            for (filter, label) in FILTERS {
                                let selected = self.filter == *filter;
                                let (fill, text_color, border) = if selected {
                                    (palette.accent, palette.on_accent, palette.accent)
                                } else {
                                    (palette.card, palette.muted, palette.border)
                                };
                                let button = egui::Button::new(
                                    RichText::new(*label).size(12.0).color(text_color),
                                )
                                .fill(fill)
                                .stroke(Stroke::new(1.0, border))
                                .corner_radius(13.0)
                                .min_size(Vec2::new(0.0, 26.0));
                                if ui.add(button).clicked() {
                                    self.filter = *filter;
                                }
                            }
                        });

                        ui.add_space(8.0);
                        let ime_active = self.ime_active(&ctx);
                        if ime_active && !self.ime_reported {
                            self.ime_reported = true;
                            println!(
                                "[ime] 搜索框已聚焦，egui 已设置 IME 区域（egui-winit 会启用 set_ime_allowed）"
                            );
                        }
                        let font_label = self.font_name.as_deref().unwrap_or("未加载");
                        ui.label(
                            RichText::new(format!(
                                "主题 {} · 字体 {} · IME 区域 {}",
                                theme::theme_name(self.theme),
                                font_label,
                                if ime_active { "已设置" } else { "未设置" }
                            ))
                            .size(10.5)
                            .color(palette.muted),
                        );
                        ui.label(
                            RichText::new(format!(
                                "演示数据 · IME 组合事件 {} 次 · 此版本不读写数据库",
                                self.ime_events
                            ))
                            .size(10.5)
                            .color(palette.muted),
                        );

                        ui.add_space(8.0);
                        egui::ScrollArea::vertical()
                            .id_salt("demo-cards")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if visible_entries.is_empty() {
                                    empty_state(ui, &palette);
                                } else {
                                    for entry in &visible_entries {
                                        demo_card(ui, &palette, entry);
                                        ui.add_space(8.0);
                                    }
                                }

                                ui.add_space(4.0);
                                egui::Frame::NONE
                                    .fill(palette.card)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .corner_radius(10.0)
                                    .inner_margin(Margin::same(10))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(
                                                "空状态说明：接入数据库后，搜索无结果时这里会显示「没有匹配的剪贴板记录」。",
                                            )
                                            .size(11.0)
                                            .color(palette.muted),
                                        );
                                    });
                            });
                    });
            });
    }
}

fn demo_card(ui: &mut egui::Ui, palette: &Palette, entry: &DemoEntry) {
    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(12.0)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(entry.badge)
                        .size(10.5)
                        .strong()
                        .color(palette.accent),
                );
                if entry.favorite {
                    ui.label(RichText::new("收藏").size(10.5).color(palette.muted));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(entry.meta).size(10.5).color(palette.muted));
                });
            });
            ui.add_space(6.0);
            ui.label(RichText::new(entry.content).size(13.0).color(palette.text));
        });
}

fn empty_state(ui: &mut egui::Ui, palette: &Palette) {
    egui::Frame::NONE
        .fill(palette.card)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(12.0)
        .inner_margin(Margin::same(20))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("没有匹配的剪贴板记录")
                        .size(14.0)
                        .color(palette.text),
                );
                ui.label(
                    RichText::new("这是 PoC 空状态；接入数据库后会展示真实搜索结果。")
                        .size(11.0)
                        .color(palette.muted),
                );
            });
        });
}

/// 判断 Esc 是否应隐藏窗口：仅当自动隐藏开启时生效。
///
/// `--no-auto-hide` 用于调试/常驻可见，此时 Esc 既不隐藏也不退出。
fn escape_hides_window(auto_hide: bool, escape_pressed: bool) -> bool {
    auto_hide && escape_pressed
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
    use super::escape_hides_window;

    #[test]
    fn escape_hides_only_in_auto_hide_mode() {
        assert!(escape_hides_window(true, true));
        assert!(!escape_hides_window(false, true));
        assert!(!escape_hides_window(true, false));
    }
}
