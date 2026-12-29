//! 富文本剪贴板格式（`HTML Format` / `Rich Text Format` / `CF_UNICODETEXT`）的纯 Rust 编解码与大小上限校验。
//!
//! 跨平台纯函数模块：Windows 读取器与写回函数调用这些辅助函数，
//! 所有边界条件（2 MiB 上限、NUL 截断、UTF-16LE 编码）可在任意平台通过单元测试验证。

/// Windows 标准 Unicode 文本剪贴板格式 `CF_UNICODETEXT` 的系统常量值。
pub const CF_UNICODETEXT_FORMAT: u32 = 13;

/// Windows 注册剪贴板格式名：HTML 富文本。
pub const FORMAT_HTML: &str = "HTML Format";

/// Windows 注册剪贴板格式名：RTF 富文本。
pub const FORMAT_RTF: &str = "Rich Text Format";

/// 单个富文本格式（HTML 或 RTF）允许捕获的最大字节数（2 MiB）。
///
/// 超过该上限的大选区（如大型电子表格或整页网页）跳过富文本负载并平稳回退到纯文本。
pub const MAX_RICH_FORMAT_BYTES: usize = 2 * 1024 * 1024;

/// 解析从剪贴板读取的 `HTML Format` 或 `Rich Text Format` 原始字节。
///
/// - 遇首个 NUL (`0x00`) 截断（兼容 Win32 `GlobalSize` 按对齐粒度向上取整带来的尾部填充）；
/// - 跳过空负载或超过 [`MAX_RICH_FORMAT_BYTES`]（2 MiB）的负载，返回 `None`；
/// - 仅接受合法 UTF-8（CF_HTML 规范要求 UTF-8，标准 RTF 为 7-bit ASCII 兼容 UTF-8）。
pub fn parse_rich_format_bytes(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let slice = &raw[..end];
    if slice.is_empty() || slice.len() > MAX_RICH_FORMAT_BYTES {
        return None;
    }
    std::str::from_utf8(slice).ok().map(str::to_owned)
}

/// 将纯文本编码为带单个 UTF-16 NUL 终止符的 UTF-16LE 字节序列（用于写入 `CF_UNICODETEXT`）。
pub fn encode_utf16_nul(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((text.len() + 1) * 2);
    for unit in text.encode_utf16().chain(std::iter::once(0u16)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// 将 `HTML Format` 或 `Rich Text Format` 字符串编码为带单个尾部 NUL 的 UTF-8 字节序列。
pub fn encode_utf8_nul(text: &str) -> Vec<u8> {
    let trimmed = text.trim_end_matches('\0');
    let mut bytes = Vec::with_capacity(trimmed.len() + 1);
    bytes.extend_from_slice(trimmed.as_bytes());
    bytes.push(0);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rich_format_trims_nul_padding_and_rejects_empty() {
        assert_eq!(parse_rich_format_bytes(b""), None);
        assert_eq!(parse_rich_format_bytes(b"\0\0\0"), None);
        assert_eq!(
            parse_rich_format_bytes(b"Version:0.9\r\n<b>Hello</b>\0\0\0"),
            Some("Version:0.9\r\n<b>Hello</b>".to_owned())
        );
        assert_eq!(
            parse_rich_format_bytes(b"{\\rtf1\\ansi Hello}\0garbage-after-nul"),
            Some("{\\rtf1\\ansi Hello}".to_owned())
        );
    }

    #[test]
    fn parse_rich_format_enforces_2_mib_cap() {
        let mut exact = vec![b'a'; MAX_RICH_FORMAT_BYTES];
        exact.push(0);
        exact.push(0);
        let parsed = parse_rich_format_bytes(&exact).expect("恰好 2 MiB 应允许捕获");
        assert_eq!(parsed.len(), MAX_RICH_FORMAT_BYTES);

        let oversized = vec![b'a'; MAX_RICH_FORMAT_BYTES + 1];
        assert_eq!(
            parse_rich_format_bytes(&oversized),
            None,
            "超过 2 MiB 的富文本负载应被跳过并回退为纯文本"
        );
    }

    #[test]
    fn parse_rich_format_rejects_invalid_utf8() {
        let invalid = [0xFFu8, 0xFE, 0x00];
        assert_eq!(parse_rich_format_bytes(&invalid), None);
    }

    #[test]
    fn encode_utf16_nul_round_trips_ascii_and_cjk() {
        let encoded = encode_utf16_nul("Hello 世界");
        assert_eq!(encoded.len() % 2, 0);
        let units: Vec<u16> = encoded
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0));
        let decoded = String::from_utf16(&units[..units.len() - 1]).expect("合法 UTF-16");
        assert_eq!(decoded, "Hello 世界");
    }

    #[test]
    fn encode_utf8_nul_appends_single_nul() {
        assert_eq!(encode_utf8_nul("<b>hi</b>"), b"<b>hi</b>\0");
        assert_eq!(encode_utf8_nul("<b>hi</b>\0\0"), b"<b>hi</b>\0");
        assert_eq!(encode_utf8_nul(""), b"\0");
    }
}
