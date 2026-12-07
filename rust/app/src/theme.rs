//! 系统主题检测。
//!
//! Windows 在注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
//! 的 `AppsUseLightTheme` 中保存应用主题：1 为亮色，0 为暗色。
//! 解析逻辑抽成纯函数，便于在任意平台单测。

use egui::Theme;

/// 由注册表值推导主题；读不到或值未知时默认暗色。
pub fn theme_from_registry(value: Option<u32>) -> Theme {
    match value {
        Some(1) => Theme::Light,
        _ => Theme::Dark,
    }
}

/// 读取当前系统主题，失败时默认暗色。
pub fn read_system_theme() -> Theme {
    theme_from_registry(read_apps_use_light_theme())
}

pub fn theme_name(theme: Theme) -> &'static str {
    match theme {
        Theme::Dark => "暗色",
        Theme::Light => "亮色",
    }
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
    use super::theme_from_registry;
    use egui::Theme;

    #[test]
    fn light_value_maps_to_light_theme() {
        assert_eq!(theme_from_registry(Some(1)), Theme::Light);
    }

    #[test]
    fn dark_value_maps_to_dark_theme() {
        assert_eq!(theme_from_registry(Some(0)), Theme::Dark);
    }

    #[test]
    fn missing_value_defaults_to_dark() {
        assert_eq!(theme_from_registry(None), Theme::Dark);
    }

    #[test]
    fn unknown_value_defaults_to_dark() {
        assert_eq!(theme_from_registry(Some(2)), Theme::Dark);
    }
}
