//! Windows 剪贴板隐私格式判定、应用排除规则与隐私配置持久化（平台无关，便于跨平台单元测试）。
//!
//! 对齐 CopyQ（`docs/security.rst`）、Ditto（`src/ClipboardViewer.cpp`）与微软剪贴板历史规范：
//! - 存在 `ExcludeClipboardContentFromMonitorProcessing` 或 `Clipboard Viewer Ignore` 时跳过；
//! - 存在 `CanIncludeInClipboardHistory` 且 32 位 DWORD 值为 `0` 时跳过；
//! - 存在 `CanUploadToCloudClipboard` 且 32 位 DWORD 值为 `0` 时跳过；
//! - 支持大小写不敏感的进程名精确匹配与 `*` 通配符匹配；
//! - 隐私配置以 JSON 形式持久化在数据库 `app_settings` 表中，不改动 SQLite schema；
//! - 「暂停采集」保持会话内状态，不随配置持久化。

use thiserror::Error;

/// 微软标准：禁止剪贴板监听程序处理当前内容。
pub const FORMAT_EXCLUDE_FROM_MONITOR: &str = "ExcludeClipboardContentFromMonitorProcessing";
/// 传统密码管理器（KeePass 等）使用的忽略标记。
pub const FORMAT_CLIPBOARD_VIEWER_IGNORE: &str = "Clipboard Viewer Ignore";
/// 微软标准：DWORD 为 0 表示不得加入剪贴板历史。
pub const FORMAT_CAN_INCLUDE_IN_HISTORY: &str = "CanIncludeInClipboardHistory";
/// 微软标准：DWORD 为 0 表示不得上传到云剪贴板。
pub const FORMAT_CAN_UPLOAD_TO_CLOUD: &str = "CanUploadToCloudClipboard";

/// 默认排除的常见密码管理器进程名列表。
pub const DEFAULT_EXCLUDED_PROCESSES: &[&str] = &[
    "keepass.exe",
    "keepassxc.exe",
    "1password.exe",
    "bitwarden.exe",
    "lastpass.exe",
    "dashlane.exe",
    "enpass.exe",
    "roboform.exe",
    "nordpass.exe",
];

/// 从剪贴板检查到的隐私标记集合。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrivacyMarkers {
    /// 是否存在 `ExcludeClipboardContentFromMonitorProcessing`。
    pub exclude_from_monitor: bool,
    /// 是否存在 `Clipboard Viewer Ignore`。
    pub clipboard_viewer_ignore: bool,
    /// `CanIncludeInClipboardHistory` 的 32 位 DWORD 值（不存在时为 `None`）。
    pub can_include_in_history: Option<u32>,
    /// `CanUploadToCloudClipboard` 的 32 位 DWORD 值（不存在时为 `None`）。
    pub can_upload_to_cloud: Option<u32>,
}

impl PrivacyMarkers {
    /// 根据隐私标记判断是否应跳过本次剪贴板捕获。
    pub const fn should_skip(self) -> bool {
        self.exclude_from_monitor
            || self.clipboard_viewer_ignore
            || matches!(self.can_include_in_history, Some(0))
            || matches!(self.can_upload_to_cloud, Some(0))
    }
}

/// 解析 Windows 剪贴板中的小端 32 位 DWORD；字节不足 4 字节返回 `None`。
pub fn parse_dword(bytes: &[u8]) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(raw))
}

/// 隐私配置读写错误。
#[derive(Debug, Error)]
pub enum PrivacyConfigError {
    /// JSON 解析失败。
    #[error("隐私配置 JSON 格式无效: {0}")]
    Parse(String),
}

/// 隐私配置：隐私格式过滤开关与按应用排除规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyConfig {
    /// 是否自动跳过带有 Windows 标准隐私格式的剪贴板内容。
    pub filter_privacy_formats: bool,
    /// 按进程名或 `*` 通配符排除的应用列表（大小写不敏感）。
    pub excluded_processes: Vec<String>,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            filter_privacy_formats: true,
            excluded_processes: DEFAULT_EXCLUDED_PROCESSES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }
}

impl PrivacyConfig {
    /// 判断来源进程名是否命中任一排除规则（大小写不敏感，支持 `*` 通配符）。
    pub fn is_process_excluded(&self, process_name: &str) -> bool {
        self.excluded_processes
            .iter()
            .any(|pattern| matches_process_pattern(process_name, pattern))
    }

    /// 添加一条排除规则：去除首尾空白、拒绝空串、大小写不敏感去重。
    ///
    /// 返回 `true` 表示确实新增了规则。
    pub fn add_excluded_process(&mut self, pattern: &str) -> bool {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lowered = trimmed.to_lowercase();
        if self
            .excluded_processes
            .iter()
            .any(|existing| existing.trim().to_lowercase() == lowered)
        {
            return false;
        }
        self.excluded_processes.push(trimmed.to_owned());
        true
    }

    /// 按索引移除一条排除规则。
    pub fn remove_excluded_process(&mut self, index: usize) -> Option<String> {
        if index < self.excluded_processes.len() {
            Some(self.excluded_processes.remove(index))
        } else {
            None
        }
    }

    /// 将排除列表重置为默认密码管理器集合。
    pub fn reset_default_excluded_processes(&mut self) {
        self.excluded_processes = DEFAULT_EXCLUDED_PROCESSES
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
    }

    /// 序列化为格式化 JSON 字符串。
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        out.push_str("  \"filter_privacy_formats\": ");
        out.push_str(if self.filter_privacy_formats {
            "true"
        } else {
            "false"
        });
        out.push_str(",\n  \"excluded_processes\": [");
        if !self.excluded_processes.is_empty() {
            out.push('\n');
            for (index, item) in self.excluded_processes.iter().enumerate() {
                out.push_str("    ");
                push_json_string(&mut out, item);
                if index + 1 < self.excluded_processes.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str("  ");
        }
        out.push_str("]\n}\n");
        out
    }

    /// 从 JSON 字符串解析配置；缺失字段回退默认值，忽略未知字段以保持前向兼容。
    pub fn from_json(raw: &str) -> Result<Self, PrivacyConfigError> {
        let mut parser = JsonParser::new(raw);
        let mut config = Self::default();
        parser.skip_ws();
        parser.expect_byte(b'{')?;
        parser.skip_ws();

        if parser.peek_byte() == Some(b'}') {
            parser.advance();
            parser.skip_ws();
            parser.expect_eof()?;
            return Ok(config);
        }

        loop {
            parser.skip_ws();
            let key = parser.parse_string()?;
            parser.skip_ws();
            parser.expect_byte(b':')?;
            parser.skip_ws();

            match key.as_str() {
                "filter_privacy_formats" => {
                    config.filter_privacy_formats = parser.parse_bool()?;
                }
                "paused" => {
                    // 兼容旧版本配置：读取后直接丢弃，暂停状态不持久化。
                    let _ = parser.parse_bool()?;
                }
                "excluded_processes" => {
                    let items = parser.parse_string_array()?;
                    config.excluded_processes.clear();
                    for item in items {
                        config.add_excluded_process(&item);
                    }
                }
                _ => {
                    parser.skip_value()?;
                }
            }

            parser.skip_ws();
            match parser.peek_byte() {
                Some(b',') => {
                    parser.advance();
                }
                Some(b'}') => {
                    parser.advance();
                    break;
                }
                _ => {
                    return Err(PrivacyConfigError::Parse(format!(
                        "位置 {} 期望 ',' 或 '}}'",
                        parser.pos
                    )));
                }
            }
        }

        parser.skip_ws();
        parser.expect_eof()?;
        Ok(config)
    }
}

/// 从完整可执行文件路径（支持 `\` 与 `/` 分隔符）中提取可执行文件名。
pub fn extract_executable_name(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed
        .rsplit(['\\', '/'])
        .find(|segment| !segment.is_empty())?
        .trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// 大小写不敏感地匹配进程名与规则（支持精确进程名和 `*` 通配符）。
///
/// 采用线性时间双指针算法，避免连续 `*` 引起的回溯爆炸。
pub fn matches_process_pattern(process_name: &str, pattern: &str) -> bool {
    let Some(name) = extract_executable_name(process_name) else {
        return false;
    };
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let text: Vec<char> = name.to_lowercase().chars().collect();
    let pat: Vec<char> = pat.to_lowercase().chars().collect();

    let mut ti = 0;
    let mut pi = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == text[ti] {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}

fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn advance(&mut self) {
        self.pos += 1;
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek_byte() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), PrivacyConfigError> {
        match self.peek_byte() {
            Some(actual) if actual == expected => {
                self.pos += 1;
                Ok(())
            }
            _ => Err(PrivacyConfigError::Parse(format!(
                "位置 {} 期望 '{}'",
                self.pos, expected as char
            ))),
        }
    }

    fn expect_eof(&self) -> Result<(), PrivacyConfigError> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(PrivacyConfigError::Parse(format!(
                "位置 {} 存在多余字符",
                self.pos
            )))
        }
    }

    fn parse_bool(&mut self) -> Result<bool, PrivacyConfigError> {
        if self.bytes[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(true)
        } else if self.bytes[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(false)
        } else {
            Err(PrivacyConfigError::Parse(format!(
                "位置 {} 期望布尔值",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String, PrivacyConfigError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let byte = self.bytes[self.pos];
            if byte == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if byte == b'\\' {
                self.pos += 1;
                let escaped = self
                    .peek_byte()
                    .ok_or_else(|| PrivacyConfigError::Parse("字符串转义意外结束".to_owned()))?;
                self.pos += 1;
                match escaped {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex_bytes =
                            self.bytes.get(self.pos..self.pos + 4).ok_or_else(|| {
                                PrivacyConfigError::Parse("无效的 \\u 转义长度".to_owned())
                            })?;
                        let hex_str = std::str::from_utf8(hex_bytes).map_err(|_| {
                            PrivacyConfigError::Parse("无效的 \\u UTF-8 序列".to_owned())
                        })?;
                        let code = u32::from_str_radix(hex_str, 16).map_err(|_| {
                            PrivacyConfigError::Parse(format!("无效的 \\u 编码: {hex_str}"))
                        })?;
                        let ch = char::from_u32(code).ok_or_else(|| {
                            PrivacyConfigError::Parse(format!("无效的 Unicode 码点: {code}"))
                        })?;
                        out.push(ch);
                        self.pos += 4;
                    }
                    other => {
                        return Err(PrivacyConfigError::Parse(format!(
                            "未知转义字符 '\\{}'",
                            other as char
                        )));
                    }
                }
                continue;
            }
            let rest = std::str::from_utf8(&self.bytes[self.pos..])
                .map_err(|_| PrivacyConfigError::Parse("字符串包含非法 UTF-8".to_owned()))?;
            let ch = rest
                .chars()
                .next()
                .ok_or_else(|| PrivacyConfigError::Parse("字符串意外结束".to_owned()))?;
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err(PrivacyConfigError::Parse("字符串缺少闭合引号".to_owned()))
    }

    fn parse_string_array(&mut self) -> Result<Vec<String>, PrivacyConfigError> {
        self.expect_byte(b'[')?;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek_byte() == Some(b']') {
            self.pos += 1;
            return Ok(items);
        }
        loop {
            self.skip_ws();
            items.push(self.parse_string()?);
            self.skip_ws();
            match self.peek_byte() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(items);
                }
                _ => {
                    return Err(PrivacyConfigError::Parse(format!(
                        "位置 {} 期望 ',' 或 ']'",
                        self.pos
                    )));
                }
            }
        }
    }

    fn skip_value(&mut self) -> Result<(), PrivacyConfigError> {
        self.skip_ws();
        match self.peek_byte() {
            Some(b'"') => {
                let _ = self.parse_string()?;
                Ok(())
            }
            Some(b'{') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_ws();
                    let _ = self.parse_string()?;
                    self.skip_ws();
                    self.expect_byte(b':')?;
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek_byte() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(PrivacyConfigError::Parse(format!(
                                "位置 {} 期望 ',' 或 '}}'",
                                self.pos
                            )));
                        }
                    }
                }
            }
            Some(b'[') => {
                self.pos += 1;
                self.skip_ws();
                if self.peek_byte() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value()?;
                    self.skip_ws();
                    match self.peek_byte() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => {
                            return Err(PrivacyConfigError::Parse(format!(
                                "位置 {} 期望 ',' 或 ']'",
                                self.pos
                            )));
                        }
                    }
                }
            }
            Some(b't') => {
                let _ = self.parse_bool()?;
                Ok(())
            }
            Some(b'f') => {
                let _ = self.parse_bool()?;
                Ok(())
            }
            Some(b'n') => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err(PrivacyConfigError::Parse(format!(
                        "位置 {} 无效字面量",
                        self.pos
                    )))
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                while let Some(b) = self.peek_byte() {
                    if matches!(b, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(())
            }
            _ => Err(PrivacyConfigError::Parse(format!(
                "位置 {} 无法解析的值",
                self.pos
            ))),
        }
    }
}
