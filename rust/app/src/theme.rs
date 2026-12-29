//! 系统主题检测与语义化 WCAG 2.2 调色板。
//!
//! - Windows 在注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
//!   的 `AppsUseLightTheme` 中保存应用主题：1 为亮色，0 为暗色；
//! - 同时通过 `SystemParametersInfoW(SPI_GETHIGHCONTRAST, ...)` 检测 Windows 高对比度模式；
//! - 解析逻辑抽成纯函数 `theme_mode_from_system`，便于在任意平台单测。

use eframe::egui::{self, Color32};

/// 应用生效的主题模式：暗色、亮色或 Windows 高对比度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
    HighContrast,
}

impl ThemeMode {
    /// 映射到 egui 基础主题（高对比度使用暗色基础主题并叠加纯黑高对比调色板）。
    pub fn egui_theme(self) -> egui::Theme {
        match self {
            Self::Light => egui::Theme::Light,
            Self::Dark | Self::HighContrast => egui::Theme::Dark,
        }
    }
}

/// 语义化配色令牌，按填充、文字、图标、边框与焦点环拆分角色，满足 WCAG 2.2 AA（高对比度达 AAA）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Color32,
    pub card: Color32,
    pub card_selected: Color32,
    pub badge_bg: Color32,
    pub badge_text: Color32,
    pub field: Color32,
    pub border: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent_fill: Color32,
    pub on_accent: Color32,
    pub accent_text: Color32,
    pub favorite: Color32,
    pub danger_fill: Color32,
    pub on_danger: Color32,
    pub danger_text: Color32,
    pub warning_bg: Color32,
    pub warning_text: Color32,
    pub focus_ring: Color32,
}

impl Palette {
    /// 根据当前主题模式返回对应的语义化调色板。
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Dark => Self {
                bg: Color32::from_rgb(0x18, 0x18, 0x1C),
                card: Color32::from_rgb(0x25, 0x25, 0x2B),
                card_selected: Color32::from_rgb(0x2F, 0x2B, 0x42),
                badge_bg: Color32::from_rgb(0x32, 0x32, 0x3E),
                badge_text: Color32::from_rgb(0xB8, 0xB8, 0xC8),
                field: Color32::from_rgb(0x1F, 0x1F, 0x24),
                border: Color32::from_rgb(0x7E, 0x7E, 0x8F),
                text: Color32::from_rgb(0xEC, 0xEC, 0xF2),
                muted: Color32::from_rgb(0xA2, 0xA2, 0xB2),
                accent_fill: Color32::from_rgb(0x70, 0x54, 0xF2),
                on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                accent_text: Color32::from_rgb(0xB3, 0x9D, 0xFF),
                favorite: Color32::from_rgb(0xF5, 0xBE, 0x50),
                danger_fill: Color32::from_rgb(0xB8, 0x25, 0x34),
                on_danger: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                danger_text: Color32::from_rgb(0xFF, 0x8C, 0x96),
                warning_bg: Color32::from_rgb(0x1D, 0x0B, 0x0E),
                warning_text: Color32::from_rgb(0xFF, 0xBE, 0xBE),
                focus_ring: Color32::from_rgb(0xF0, 0xEA, 0xFF),
            },
            ThemeMode::Light => Self {
                bg: Color32::from_rgb(0xF5, 0xF5, 0xF8),
                card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                card_selected: Color32::from_rgb(0xEF, 0xEB, 0xFF),
                badge_bg: Color32::from_rgb(0xEB, 0xEB, 0xF4),
                badge_text: Color32::from_rgb(0x5C, 0x5C, 0x6E),
                field: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                border: Color32::from_rgb(0x73, 0x73, 0x82),
                text: Color32::from_rgb(0x20, 0x20, 0x26),
                muted: Color32::from_rgb(0x59, 0x59, 0x66),
                accent_fill: Color32::from_rgb(0x5B, 0x3C, 0xE0),
                on_accent: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                accent_text: Color32::from_rgb(0x54, 0x36, 0xD6),
                favorite: Color32::from_rgb(0x8A, 0x53, 0x00),
                danger_fill: Color32::from_rgb(0xB8, 0x25, 0x34),
                on_danger: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                danger_text: Color32::from_rgb(0xB8, 0x25, 0x34),
                warning_bg: Color32::from_rgb(0xFD, 0xE8, 0xE8),
                warning_text: Color32::from_rgb(0xA0, 0x20, 0x20),
                focus_ring: Color32::from_rgb(0x2D, 0x1B, 0x8E),
            },
            ThemeMode::HighContrast => Self {
                bg: Color32::from_rgb(0x00, 0x00, 0x00),
                card: Color32::from_rgb(0x00, 0x00, 0x00),
                card_selected: Color32::from_rgb(0x00, 0x00, 0x00),
                badge_bg: Color32::from_rgb(0x1A, 0x1A, 0x1A),
                badge_text: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                field: Color32::from_rgb(0x00, 0x00, 0x00),
                border: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                text: Color32::from_rgb(0xFF, 0xFF, 0xFF),
                muted: Color32::from_rgb(0xE0, 0xE0, 0xE0),
                accent_fill: Color32::from_rgb(0xFF, 0xFF, 0x00),
                on_accent: Color32::from_rgb(0x00, 0x00, 0x00),
                accent_text: Color32::from_rgb(0xFF, 0xFF, 0x00),
                favorite: Color32::from_rgb(0xFF, 0xD7, 0x00),
                danger_fill: Color32::from_rgb(0xFF, 0x6B, 0x6B),
                on_danger: Color32::from_rgb(0x00, 0x00, 0x00),
                danger_text: Color32::from_rgb(0xFF, 0x6B, 0x6B),
                warning_bg: Color32::from_rgb(0x00, 0x00, 0x00),
                warning_text: Color32::from_rgb(0xFF, 0x80, 0x80),
                focus_ring: Color32::from_rgb(0x00, 0xFF, 0xFF),
            },
        }
    }
}

/// 由高对比度标志与 `AppsUseLightTheme` 注册表值推导主题模式；
/// 高对比度优先于亮/暗色，其余读不到或值未知时默认暗色。
pub fn theme_mode_from_system(high_contrast: bool, apps_use_light: Option<u32>) -> ThemeMode {
    if high_contrast {
        ThemeMode::HighContrast
    } else if apps_use_light == Some(1) {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    }
}

/// 读取当前系统主题模式（优先检测 Windows 高对比度，失败时默认暗色）。
pub fn read_system_theme_mode() -> ThemeMode {
    theme_mode_from_system(is_high_contrast_enabled(), read_apps_use_light_theme())
}

pub fn theme_mode_name(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Dark => "暗色",
        ThemeMode::Light => "亮色",
        ThemeMode::HighContrast => "高对比度",
    }
}

#[cfg(windows)]
fn is_high_contrast_enabled() -> bool {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    let mut info = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some((&mut info as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    ok && info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

#[cfg(not(windows))]
fn is_high_contrast_enabled() -> bool {
    false
}

#[cfg(windows)]
fn read_apps_use_light_theme() -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size as *mut u32),
        )
    };

    status.ok().ok().map(|()| value)
}

#[cfg(not(windows))]
fn read_apps_use_light_theme() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::{Palette, ThemeMode, theme_mode_from_system, theme_mode_name};
    use eframe::egui::{self, Color32};

    fn srgb_channel_to_linear(channel: u8) -> f64 {
        let c = f64::from(channel) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(color: Color32) -> f64 {
        0.2126 * srgb_channel_to_linear(color.r())
            + 0.7152 * srgb_channel_to_linear(color.g())
            + 0.0722 * srgb_channel_to_linear(color.b())
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
        (lighter + 0.05) / (darker + 0.05)
    }

    fn assert_contrast(mode: ThemeMode, label: &str, fg: Color32, bg: Color32, min_ratio: f64) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= min_ratio,
            "{mode:?} {label}: contrast {ratio:.2}:1 < {min_ratio:.1}:1 (fg=#{:02X}{:02X}{:02X}, bg=#{:02X}{:02X}{:02X})",
            fg.r(),
            fg.g(),
            fg.b(),
            bg.r(),
            bg.g(),
            bg.b(),
        );
    }

    #[test]
    fn system_theme_mode_resolution_prioritizes_high_contrast() {
        assert_eq!(
            theme_mode_from_system(true, Some(1)),
            ThemeMode::HighContrast
        );
        assert_eq!(
            theme_mode_from_system(true, Some(0)),
            ThemeMode::HighContrast
        );
        assert_eq!(theme_mode_from_system(true, None), ThemeMode::HighContrast);
        assert_eq!(theme_mode_from_system(false, Some(1)), ThemeMode::Light);
        assert_eq!(theme_mode_from_system(false, Some(0)), ThemeMode::Dark);
        assert_eq!(theme_mode_from_system(false, None), ThemeMode::Dark);
        assert_eq!(theme_mode_from_system(false, Some(2)), ThemeMode::Dark);

        assert_eq!(ThemeMode::Dark.egui_theme(), egui::Theme::Dark);
        assert_eq!(ThemeMode::Light.egui_theme(), egui::Theme::Light);
        assert_eq!(ThemeMode::HighContrast.egui_theme(), egui::Theme::Dark);
        assert_eq!(theme_mode_name(ThemeMode::Dark), "暗色");
        assert_eq!(theme_mode_name(ThemeMode::Light), "亮色");
        assert_eq!(theme_mode_name(ThemeMode::HighContrast), "高对比度");
    }

    #[test]
    fn wcag_contrast_pairs_pass_across_dark_light_and_high_contrast() {
        for mode in [ThemeMode::Dark, ThemeMode::Light, ThemeMode::HighContrast] {
            let p = Palette::for_mode(mode);
            let min_text = if mode == ThemeMode::HighContrast {
                7.0
            } else {
                4.5
            };
            let min_nontext = 3.0;

            // Text pairs (SC 1.4.3 >= 4.5:1; HighContrast SC 1.4.6 >= 7.0:1)
            let text_pairs = [
                ("text on bg", p.text, p.bg),
                ("text on card", p.text, p.card),
                ("text on card_selected", p.text, p.card_selected),
                ("text on field", p.text, p.field),
                ("muted on bg", p.muted, p.bg),
                ("muted on card", p.muted, p.card),
                ("muted on card_selected", p.muted, p.card_selected),
                ("muted on field", p.muted, p.field),
                ("badge_text on badge_bg", p.badge_text, p.badge_bg),
                ("on_accent on accent_fill", p.on_accent, p.accent_fill),
                ("accent_text on card", p.accent_text, p.card),
                (
                    "accent_text on card_selected",
                    p.accent_text,
                    p.card_selected,
                ),
                ("accent_text on badge_bg", p.accent_text, p.badge_bg),
                ("accent_text on field", p.accent_text, p.field),
                ("on_danger on danger_fill", p.on_danger, p.danger_fill),
                ("danger_text on card", p.danger_text, p.card),
                ("danger_text on field", p.danger_text, p.field),
                ("danger_text on warning_bg", p.danger_text, p.warning_bg),
                ("warning_text on warning_bg", p.warning_text, p.warning_bg),
                ("favorite on card", p.favorite, p.card),
                ("favorite on card_selected", p.favorite, p.card_selected),
                ("favorite on field", p.favorite, p.field),
            ];
            for (label, fg, bg) in text_pairs {
                assert_contrast(mode, label, fg, bg, min_text);
            }

            // Non-text boundaries, icons, indicators & focus rings (SC 1.4.11 >= 3.0:1)
            let nontext_pairs = [
                ("border on bg", p.border, p.bg),
                ("border on card", p.border, p.card),
                ("border on field", p.border, p.field),
                ("accent_fill on bg", p.accent_fill, p.bg),
                ("accent_fill on card", p.accent_fill, p.card),
                ("accent_text indicator on card", p.accent_text, p.card),
                (
                    "accent_text indicator on card_selected",
                    p.accent_text,
                    p.card_selected,
                ),
                ("danger_fill on warning_bg", p.danger_fill, p.warning_bg),
                ("focus_ring on bg", p.focus_ring, p.bg),
                ("focus_ring on card", p.focus_ring, p.card),
                ("focus_ring on card_selected", p.focus_ring, p.card_selected),
                ("focus_ring on field", p.focus_ring, p.field),
                ("focus_ring on warning_bg", p.focus_ring, p.warning_bg),
            ];
            for (label, fg, bg) in nontext_pairs {
                assert_contrast(mode, label, fg, bg, min_nontext);
            }
        }
    }
}
