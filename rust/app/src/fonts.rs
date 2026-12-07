//! 系统中文字体加载。
//!
//! egui 自带字体不含 CJK，这里按优先级读取 Windows 自带中文字体，
//! 注册为 Proportional / Monospace 家族的 fallback。字体文件不进入仓库。

use std::path::Path;
use std::sync::Arc;

/// 字体加载结果，供界面展示。
pub struct FontInstall {
    /// 成功加载的字体文件路径。
    pub loaded: Option<String>,
    /// 全部候选都失败时的可见警告文案。
    pub warning: Option<String>,
}

/// 候选字体（路径，TTC face index），按优先级排列。
const CANDIDATES: &[(&str, u32)] = &[
    (r"C:\Windows\Fonts\msyh.ttc", 0),
    (r"C:\Windows\Fonts\simhei.ttf", 0),
    (r"C:\Windows\Fonts\Deng.ttf", 0),
    (r"C:\Windows\Fonts\simsun.ttc", 0),
];

const FONT_NAME: &str = "cjk-system-fallback";

/// 读取并注册第一个可用的系统中文字体。
pub fn install(ctx: &egui::Context) -> FontInstall {
    let mut failures = Vec::new();

    for (path, index) in CANDIDATES {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                failures.push(format!("{path}: {err}"));
                continue;
            }
        };

        if !looks_like_font(&bytes) {
            failures.push(format!("{path}: 不是可识别的 TTF/OTF/TTC 文件"));
            continue;
        }

        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            FONT_NAME.to_owned(),
            Arc::new(egui::FontData::from_blob(Arc::new(bytes), *index)),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push(FONT_NAME.to_owned());
        }
        ctx.set_fonts(fonts);

        return FontInstall {
            loaded: Some((*path).to_owned()),
            warning: None,
        };
    }

    FontInstall {
        loaded: None,
        warning: Some(format!(
            "未能加载任何系统中文字体，中文可能显示为方框。已尝试：{}",
            failures.join("；")
        )),
    }
}

/// 粗略校验字体文件头，避免把错误文件交给字体引擎导致 panic。
fn looks_like_font(bytes: &[u8]) -> bool {
    bytes.starts_with(b"ttcf")
        || bytes.starts_with(b"OTTO")
        || bytes.starts_with(b"true")
        || bytes.starts_with(b"typ1")
        || bytes.starts_with(&[0x00, 0x01, 0x00, 0x00])
}

/// 从路径中取文件名，用于界面展示。
pub fn display_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::looks_like_font;

    #[test]
    fn recognizes_common_font_headers() {
        assert!(looks_like_font(b"ttcf\x00\x01"));
        assert!(looks_like_font(b"OTTOrest"));
        assert!(looks_like_font(b"true"));
        assert!(looks_like_font(&[0x00, 0x01, 0x00, 0x00]));
    }

    #[test]
    fn rejects_non_font_bytes() {
        assert!(!looks_like_font(b""));
        assert!(!looks_like_font(b"hello world"));
    }
}
