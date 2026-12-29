//! Windows `CF_HDROP` 文件路径编解码、规范化、去重哈希与存在性校验。
//!
//! 本模块不依赖 Win32 API，全部为纯 Rust 实现，确保在非 Windows 平台同样
//! 可以通过单元测试完整验证 `DROPFILES` 二进制布局、路径规范化与缺失过滤逻辑。

use std::collections::HashSet;
use std::path::Path;

use md5::{Digest, Md5};

/// Win32 标准 `CF_HDROP` 剪贴板格式编号。
pub const CF_HDROP_FORMAT: u32 = 15;
/// Win32 `DROPEFFECT_COPY`（强制复制语义，避免回贴曾被剪切的文件时删除源文件）。
pub const DROPEFFECT_COPY: u32 = 1;
/// Win32 壳层放置效果剪贴板格式名。
pub const FORMAT_PREFERRED_DROP_EFFECT: &str = "Preferred DropEffect";

/// Win32 `DROPFILES` 结构体头部固定字节长度：
/// `DWORD pFiles (4) + POINT pt (8) + BOOL fNC (4) + BOOL fWide (4) = 20`。
const DROPFILES_HEADER_SIZE: usize = 20;

/// 一次成功写入数据库的文件路径列表捕获。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesCapture {
    /// 数据库记录 id（重复内容为原 id）。
    pub id: i64,
    /// 数据库记录的时间戳（`YYYY-MM-DD HH:MM:SS`）。
    pub timestamp: String,
    /// 列表展示摘要（例如 `report.pdf` 或 `report.pdf 等 3 项`）。
    pub preview: String,
    /// 序列化后的规范路径列表（每行一个路径）。
    pub content: String,
    /// 规范化后的文件/文件夹路径列表。
    pub paths: Vec<String>,
    /// 该记录当前的收藏状态（重复内容可能早已被收藏）。
    pub is_favorite: bool,
    /// 该记录当前所属的自定义分组 id（重复内容可能早已归属某分组）。
    pub group_id: Option<i64>,
}

/// 路径存在性校验结果：区分仍存在的路径与已移动/删除的路径。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExistingPathsSplit {
    /// 磁盘上仍然存在的路径（保持原始顺序）。
    pub existing: Vec<String>,
    /// 磁盘上已不存在的路径（保持原始顺序）。
    pub missing: Vec<String>,
}

/// 单次捕获允许保存的最大路径数量；超出部分直接截断，避免超大目录拖垮索引与渲染。
pub const MAX_FILE_PATHS: usize = 1024;

/// 单次捕获允许保存的路径内容最大字节数（换行分隔后的近似上限）。
pub const MAX_FILES_CONTENT_BYTES: usize = 256 * 1024;

/// 规范化文件路径列表：过滤空串与含控制字符的异常路径、去掉非根目录尾部斜杠，
/// 并按首次出现顺序去重；超过数量或字节上限时截断。
pub fn normalize_file_paths(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(paths.len().min(MAX_FILE_PATHS));
    let mut total_bytes = 0usize;
    for raw in paths {
        if normalized.len() >= MAX_FILE_PATHS {
            break;
        }
        let Some(clean) = normalize_single_path(raw) else {
            continue;
        };
        let next_total = total_bytes + clean.len() + 1;
        if next_total > MAX_FILES_CONTENT_BYTES {
            break;
        }
        if seen.insert(clean.clone()) {
            total_bytes = next_total;
            normalized.push(clean);
        }
    }
    normalized
}

fn normalize_single_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(|ch| ch == '\0' || ch == '\r' || ch == '\n');
    if trimmed.is_empty() || trimmed.chars().all(char::is_whitespace) {
        return None;
    }
    if trimmed.contains(['\0', '\r', '\n']) {
        return None;
    }

    // 去掉冗余的尾部斜杠，但保留盘符根目录（如 `C:\`、`C:/`）与 POSIX 根目录（`/`）。
    let mut end = trimmed.len();
    while end > 1 {
        let prefix = &trimmed[..end];
        if !prefix.ends_with(['\\', '/']) {
            break;
        }
        // 保留 `X:\` 或 `X:/` 盘符根目录。
        if prefix.len() == 3 && prefix.as_bytes()[1] == b':' {
            break;
        }
        end -= 1;
    }

    Some(trimmed[..end].to_owned())
}

/// 将路径列表规范化并序列化为换行分隔字符串，存入 `clipboard_history.content`。
pub fn serialize_file_paths(paths: &[String]) -> String {
    normalize_file_paths(paths).join("\n")
}

/// 从 `clipboard_history.content` 解析文件路径列表。
pub fn parse_file_paths(content: &str) -> Vec<String> {
    let raw: Vec<String> = content.lines().map(str::to_owned).collect();
    normalize_file_paths(&raw)
}

/// 计算 `FILES` 条目的确定性 MD5（小写十六进制）。
///
/// 使用 `"FILES\n"` 域前缀，确保复制文件 `C:\a.txt` 不会与复制纯文本 `"C:\a.txt"`
/// 在 `clipboard_history.content_hash` 上发生哈希碰撞。
pub fn files_hash(serialized_content: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(b"FILES\n");
    hasher.update(serialized_content.as_bytes());
    hex::encode(hasher.finalize())
}

/// 从完整路径提取用于卡片展示的主文件/文件夹名。
pub fn file_display_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return path;
    }
    // 盘符根目录（如 `C:\` 去掉尾斜杠后剩 `C:`）直接返回原路径。
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return path;
    }
    trimmed.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// 生成 `FILES` 条目的简洁摘要，存入 `clipboard_history.preview`（最多 200 字符）。
pub fn files_preview(paths: &[String]) -> String {
    let Some(first) = paths.first() else {
        return String::new();
    };
    let primary = file_display_name(first);
    let summary = if paths.len() == 1 {
        primary.to_owned()
    } else {
        format!("{primary} 等 {} 项", paths.len())
    };
    summary.chars().take(200).collect()
}

/// 校验路径列表中哪些在磁盘上仍然存在，哪些已缺失。
pub fn partition_existing_paths(paths: &[String]) -> ExistingPathsSplit {
    partition_paths_with(paths, |path| Path::new(path).exists())
}

/// 使用自定义存在性判定函数拆分路径列表（便于单元测试覆盖缺失路径场景）。
pub fn partition_paths_with<F>(paths: &[String], mut exists: F) -> ExistingPathsSplit
where
    F: FnMut(&str) -> bool,
{
    let mut split = ExistingPathsSplit::default();
    for path in paths {
        if exists(path.as_str()) {
            split.existing.push(path.clone());
        } else {
            split.missing.push(path.clone());
        }
    }
    split
}

/// 解析 Win32 `CF_HDROP`（`DROPFILES`）原始字节缓冲，提取规范化后的路径列表。
///
/// 校验头部长度与 `pFiles` 偏移边界；仅接受 `fWide = TRUE`（UTF-16LE 双空终止）。
/// `fWide = FALSE` 的 ANSI 负载按系统代码页编码，直接按 UTF-8 解码会落库乱码，
/// 因此宁可放弃该次捕获也不写入损坏路径。缓冲区畸形或无有效路径时返回 `None`。
pub fn parse_dropfiles_bytes(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.len() < DROPFILES_HEADER_SIZE {
        return None;
    }
    let p_files = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
    let f_wide = u32::from_le_bytes(bytes[16..20].try_into().ok()?) != 0;

    if p_files < DROPFILES_HEADER_SIZE || p_files >= bytes.len() {
        return None;
    }
    if !f_wide {
        return None;
    }
    let payload = &bytes[p_files..];

    let mut raw_paths = Vec::new();
    let mut current = Vec::new();
    for chunk in payload.chunks_exact(2) {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            if current.is_empty() {
                break;
            }
            if let Ok(path) = String::from_utf16(&current) {
                raw_paths.push(path);
            }
            current.clear();
        } else {
            current.push(unit);
        }
    }
    if !current.is_empty() {
        if let Ok(path) = String::from_utf16(&current) {
            raw_paths.push(path);
        }
    }

    let normalized = normalize_file_paths(&raw_paths);
    (!normalized.is_empty()).then_some(normalized)
}

/// 将路径列表编码为 Win32 `DROPFILES`（`fWide = TRUE`，UTF-16LE 双空终止）字节缓冲。
///
/// 写入 `SetClipboardData(CF_HDROP, ...)` 之前调用，拒绝空列表与含控制字符的非法路径。
pub fn encode_dropfiles_utf16(paths: &[String]) -> Result<Vec<u8>, String> {
    if paths.is_empty() {
        return Err("文件路径列表为空".to_owned());
    }
    let mut validated = Vec::with_capacity(paths.len());
    for raw in paths {
        if raw.contains(['\0', '\r', '\n']) {
            return Err("文件路径包含非法控制字符".to_owned());
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("文件路径列表包含空路径".to_owned());
        }
        validated.push(trimmed);
    }

    let utf16_units: usize = validated
        .iter()
        .map(|path| path.encode_utf16().count() + 1)
        .sum::<usize>()
        + 1;
    let total_bytes = DROPFILES_HEADER_SIZE
        .checked_add(
            utf16_units
                .checked_mul(2)
                .ok_or_else(|| "文件路径缓冲区大小溢出".to_owned())?,
        )
        .ok_or_else(|| "文件路径缓冲区大小溢出".to_owned())?;

    let mut buf = Vec::with_capacity(total_bytes);
    // pFiles: 偏移 20 字节
    buf.extend_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes());
    // pt.x, pt.y: 0, 0
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    // fNC: FALSE (0)
    buf.extend_from_slice(&0u32.to_le_bytes());
    // fWide: TRUE (1)
    buf.extend_from_slice(&1u32.to_le_bytes());

    for path in validated {
        for unit in path.encode_utf16() {
            buf.extend_from_slice(&unit.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }
    // 末尾双空终止符的第二个 NUL。
    buf.extend_from_slice(&0u16.to_le_bytes());

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::text_hash;

    #[test]
    fn normalizes_serializes_and_parses_paths() {
        let input = vec![
            r"C:\Users\Alice\report.pdf".to_owned(),
            r"C:\Users\Alice\Docs\".to_owned(),
            r"C:\Users\Alice\report.pdf".to_owned(), // 重复项应去重
            r"C:\".to_owned(),                       // 盘符根目录保留尾斜杠
            "   ".to_owned(),                        // 纯空白过滤
            "bad\0path".to_owned(),                  // 含 NUL 过滤
        ];

        let normalized = normalize_file_paths(&input);
        assert_eq!(
            normalized,
            vec![r"C:\Users\Alice\report.pdf", r"C:\Users\Alice\Docs", r"C:\",]
        );

        let serialized = serialize_file_paths(&input);
        assert_eq!(
            serialized,
            "C:\\Users\\Alice\\report.pdf\nC:\\Users\\Alice\\Docs\nC:\\"
        );
        assert_eq!(parse_file_paths(&serialized), normalized);
    }

    #[test]
    fn files_hash_is_deterministic_and_disjoint_from_text_hash() {
        let content = serialize_file_paths(&[r"C:\Users\Alice\report.pdf".to_owned()]);
        let h1 = files_hash(&content);
        let h2 = files_hash(&content);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 32);
        assert_ne!(
            h1,
            text_hash(&content),
            "FILES 哈希不应与相同路径纯文本的 TEXT 哈希碰撞"
        );
    }

    #[test]
    fn display_name_and_preview_handle_single_multi_and_root() {
        assert_eq!(
            file_display_name(r"C:\Users\Alice\季度报告.pdf"),
            "季度报告.pdf"
        );
        assert_eq!(file_display_name(r"C:\Projects\demo\"), "demo");
        assert_eq!(file_display_name(r"C:\"), r"C:\");

        assert_eq!(
            files_preview(&[r"C:\Users\Alice\季度报告.pdf".to_owned()]),
            "季度报告.pdf"
        );
        assert_eq!(
            files_preview(&[
                r"C:\Users\Alice\季度报告.pdf".to_owned(),
                r"C:\Users\Alice\notes.txt".to_owned(),
                r"C:\Users\Alice\folder".to_owned(),
            ]),
            "季度报告.pdf 等 3 项"
        );
        assert_eq!(files_preview(&[]), "");
    }

    #[test]
    fn dropfiles_utf16_encode_and_parse_round_trip() {
        let paths = vec![
            r"C:\Users\Alice\文档\季度报告.pdf".to_owned(),
            r"D:\Photos\holiday 2026".to_owned(),
        ];
        let encoded = encode_dropfiles_utf16(&paths).expect("编码应成功");
        // 头部 20 字节 + fWide = 1 + 末尾 4 字节双空终止。
        assert!(encoded.len() > DROPFILES_HEADER_SIZE + 4);
        assert_eq!(
            u32::from_le_bytes(encoded[0..4].try_into().unwrap()) as usize,
            DROPFILES_HEADER_SIZE
        );
        assert_eq!(u32::from_le_bytes(encoded[16..20].try_into().unwrap()), 1);
        assert_eq!(&encoded[encoded.len() - 4..], &[0, 0, 0, 0]);

        let parsed = parse_dropfiles_bytes(&encoded).expect("解码应成功");
        assert_eq!(parsed, paths);
    }

    #[test]
    fn dropfiles_parser_rejects_ansi_and_malformed_buffers() {
        // ANSI DROPFILES (fWide = 0) 按 UTF-8 解码会乱码，必须放弃而非落库损坏路径。
        let mut ansi = Vec::new();
        ansi.extend_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes());
        ansi.extend_from_slice(&[0u8; 12]);
        ansi.extend_from_slice(&0u32.to_le_bytes()); // fWide = FALSE
        ansi.extend_from_slice(b"C:\\a.txt\0C:\\b.txt\0\0");
        assert_eq!(parse_dropfiles_bytes(&ansi), None);

        // 过短缓冲
        assert_eq!(parse_dropfiles_bytes(&[0u8; 10]), None);
        // pFiles 越界
        let mut bad_offset = vec![0u8; 24];
        bad_offset[0..4].copy_from_slice(&100u32.to_le_bytes());
        assert_eq!(parse_dropfiles_bytes(&bad_offset), None);
        // 仅双空终止符（无路径）
        let mut empty_list = vec![0u8; 24];
        empty_list[0..4].copy_from_slice(&(DROPFILES_HEADER_SIZE as u32).to_le_bytes());
        empty_list[16..20].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_dropfiles_bytes(&empty_list), None);

        // 编码拒绝空列表与控制字符
        assert!(encode_dropfiles_utf16(&[]).is_err());
        assert!(encode_dropfiles_utf16(&["C:\\a\0b.txt".to_owned()]).is_err());
        assert!(encode_dropfiles_utf16(&["C:\\a\nb.txt".to_owned()]).is_err());
    }

    #[test]
    fn normalize_file_paths_caps_count_and_total_size() {
        let many: Vec<String> = (0..MAX_FILE_PATHS + 32)
            .map(|index| format!("C:\\tmp\\{index}.txt"))
            .collect();
        assert_eq!(normalize_file_paths(&many).len(), MAX_FILE_PATHS);

        let long = "C:\\".to_owned() + &"a".repeat(MAX_FILES_CONTENT_BYTES);
        assert!(normalize_file_paths(&[long]).is_empty());
    }

    #[test]
    fn partition_existing_paths_splits_real_and_missing_entries() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let existing_file = dir.path().join("report.txt");
        std::fs::write(&existing_file, "ok").expect("写入临时文件失败");
        let existing_dir = dir.path().join("subdir");
        std::fs::create_dir(&existing_dir).expect("创建临时子目录失败");
        let missing_file = dir.path().join("deleted.txt");

        let paths = vec![
            existing_file.to_string_lossy().into_owned(),
            missing_file.to_string_lossy().into_owned(),
            existing_dir.to_string_lossy().into_owned(),
        ];

        let split = partition_existing_paths(&paths);
        assert_eq!(
            split.existing,
            vec![
                existing_file.to_string_lossy().into_owned(),
                existing_dir.to_string_lossy().into_owned(),
            ]
        );
        assert_eq!(
            split.missing,
            vec![missing_file.to_string_lossy().into_owned()]
        );
    }
}
