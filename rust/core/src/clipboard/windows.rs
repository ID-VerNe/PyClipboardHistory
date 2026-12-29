//! Windows 剪贴板读取器与写回实现：序号变更检测 + 隐私/来源进程过滤 +
//! `CF_HDROP` 文件 / 图片 / 文本及 `HTML Format`、`Rich Text Format` 富文本捕获与写回。
//!
//! `GetClipboardSequenceNumber` 是廉价的系统调用，剪贴板内容每次变化序号都会递增；
//! 只有序号变化时才打开剪贴板检查标准隐私格式与来源进程，通过后按文件 > 图片 > 文本
//! （附带可选 HTML/RTF 负载）顺序读取内容。

use std::sync::OnceLock;

use arboard::Clipboard;
use windows::Win32::Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{PWSTR, w};

use super::super::files::{
    CF_HDROP_FORMAT, DROPEFFECT_COPY, encode_dropfiles_utf16, parse_dropfiles_bytes,
};
use super::super::privacy::{PrivacyMarkers, extract_executable_name, parse_dword};
use super::super::rich_text::{
    CF_UNICODETEXT_FORMAT, MAX_RICH_FORMAT_BYTES, encode_utf8_nul, encode_utf16_nul,
    parse_rich_format_bytes,
};
use super::{CapturePayload, CapturedItem, ClipboardReader};

/// 判断是否需要读取剪贴板：序号变化（或首次读取）才读取。
///
/// 首次读取时 `last` 为 `None`，返回 `true`，保证启动时能捕获已有内容。
pub(crate) fn should_read(last: Option<u32>, current: u32) -> bool {
    last != Some(current)
}

/// 缓存四个 Windows 隐私剪贴板格式 ID，避免 200ms 轮询重复注册。
#[derive(Debug, Clone, Copy)]
struct PrivacyFormatIds {
    exclude_from_monitor: u32,
    clipboard_viewer_ignore: u32,
    can_include_in_history: u32,
    can_upload_to_cloud: u32,
}

impl PrivacyFormatIds {
    fn get() -> &'static Self {
        static IDS: OnceLock<PrivacyFormatIds> = OnceLock::new();
        IDS.get_or_init(|| unsafe {
            Self {
                exclude_from_monitor: RegisterClipboardFormatW(w!(
                    "ExcludeClipboardContentFromMonitorProcessing"
                )),
                clipboard_viewer_ignore: RegisterClipboardFormatW(w!("Clipboard Viewer Ignore")),
                can_include_in_history: RegisterClipboardFormatW(w!(
                    "CanIncludeInClipboardHistory"
                )),
                can_upload_to_cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
            }
        })
    }
}

/// RAII 剪贴板打开守卫，保证离开作用域时总是调用 `CloseClipboard`。
struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open() -> Option<Self> {
        // SAFETY: `OpenClipboard(None)` 关联当前任务，无额外指针生命周期要求。
        unsafe { OpenClipboard(None) }.ok().map(|()| Self)
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: 仅在 `OpenClipboard` 成功构造本守卫后调用一次。
        let _ = unsafe { CloseClipboard() };
    }
}

/// 在已打开的剪贴板中检查指定格式是否存在。
fn is_format_available(format_id: u32) -> bool {
    if format_id == 0 {
        return false;
    }
    // SAFETY: 仅在持有 `OpenClipboardGuard` 期间调用。
    unsafe { IsClipboardFormatAvailable(format_id) }.is_ok()
}

/// 在已打开的剪贴板中读取 32 位 DWORD 格式值；不存在或数据不足 4 字节返回 `None`。
fn read_clipboard_dword(format_id: u32) -> Option<u32> {
    if !is_format_available(format_id) {
        return None;
    }
    // SAFETY: 仅在持有 `OpenClipboardGuard` 期间调用；返回句柄归系统所有，不得释放。
    let handle = unsafe { GetClipboardData(format_id) }.ok()?;
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size < std::mem::size_of::<u32>() {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `GlobalLock` 成功返回非空指针且 `GlobalSize >= 4`，按字节切片读取无对齐假设。
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, std::mem::size_of::<u32>()) };
    let value = parse_dword(bytes);
    let _ = unsafe { GlobalUnlock(hglobal) };
    value
}

/// 缓存 Windows 富文本剪贴板格式 ID（`HTML Format` 与 `Rich Text Format`），避免重复注册。
#[derive(Debug, Clone, Copy)]
struct RichTextFormatIds {
    html: u32,
    rtf: u32,
}

impl RichTextFormatIds {
    fn get() -> &'static Self {
        static IDS: OnceLock<RichTextFormatIds> = OnceLock::new();
        IDS.get_or_init(|| unsafe {
            Self {
                html: RegisterClipboardFormatW(w!("HTML Format")),
                rtf: RegisterClipboardFormatW(w!("Rich Text Format")),
            }
        })
    }
}

/// 缓存 `"Preferred DropEffect"` 剪贴板格式 ID。
fn preferred_drop_effect_format() -> u32 {
    static FORMAT_ID: OnceLock<u32> = OnceLock::new();
    *FORMAT_ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) })
}

/// 持有尚未移交剪贴板的 `HGLOBAL` 守卫：在 `SetClipboardData` 成功前发生任何错误
/// 都会自动调用 `GlobalFree` 释放；成功移交所有权后调用 `disarm` 取消释放。
struct OwnedGlobal(Option<HGLOBAL>);

impl OwnedGlobal {
    fn alloc_and_fill(bytes: &[u8]) -> Result<Self, String> {
        // SAFETY: `GMEM_MOVEABLE | GMEM_ZEROINIT` 分配可移动全局内存块，大小非零。
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()) }
            .map_err(|err| format!("分配剪贴板内存失败: {err}"))?;
        let owned = Self(Some(hglobal));
        // SAFETY: `hglobal` 由本函数刚分配，锁定后按精确长度写入并立即解锁。
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return Err("锁定剪贴板内存失败".to_owned());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(hglobal);
        }
        Ok(owned)
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.expect("HGLOBAL 尚未移交").0)
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for OwnedGlobal {
    fn drop(&mut self) {
        if let Some(hglobal) = self.0.take() {
            // SAFETY: 仅在 `SetClipboardData` 未接管所有权时释放。
            let _ = unsafe { GlobalFree(Some(hglobal)) };
        }
    }
}

/// 在已打开且已清空的剪贴板中写入指定格式的字节数据，并严格遵循 Win32 `HGLOBAL` 所有权规则。
fn set_clipboard_bytes(format_id: u32, bytes: &[u8]) -> Result<(), String> {
    let mut owned = OwnedGlobal::alloc_and_fill(bytes)?;
    let handle = owned.handle();
    // SAFETY: 调用方已持有 `OpenClipboardGuard`；成功后句柄所有权移交系统剪贴板。
    unsafe { SetClipboardData(format_id, Some(handle)) }
        .map_err(|err| format!("写入剪贴板格式 {format_id} 失败: {err}"))?;
    owned.disarm();
    Ok(())
}

/// 将文件路径列表以 `CF_HDROP`（UTF-16LE `DROPFILES`）与 `Preferred DropEffect = DROPEFFECT_COPY`
/// 写入 Windows 剪贴板。
pub fn write_files_to_clipboard(paths: &[String]) -> Result<(), String> {
    let dropfiles = encode_dropfiles_utf16(paths)?;
    let drop_effect_fmt = preferred_drop_effect_format();
    if drop_effect_fmt == 0 {
        return Err("注册 Preferred DropEffect 剪贴板格式失败".to_owned());
    }
    let drop_effect_bytes = DROPEFFECT_COPY.to_le_bytes();

    let _guard = OpenClipboardGuard::open()
        .ok_or_else(|| "无法打开剪贴板（可能正被其他程序占用）".to_owned())?;
    // SAFETY: 已持有 `OpenClipboardGuard`。
    unsafe { EmptyClipboard() }.map_err(|err| format!("清空剪贴板失败: {err}"))?;
    set_clipboard_bytes(CF_HDROP_FORMAT, &dropfiles)?;
    set_clipboard_bytes(drop_effect_fmt, &drop_effect_bytes)?;
    Ok(())
}

/// 将纯文本与可选的 `HTML Format` / `Rich Text Format` 原子写入 Windows 剪贴板。
///
/// 若 `html` 与 `rtf` 均为空或缺失，直接回退 `arboard::Clipboard::set_text`；
/// 否则在单次 `OpenClipboardGuard` 会话内清空剪贴板并依次写入 `CF_UNICODETEXT` 与可用富文本格式。
pub fn write_rich_text_to_clipboard(
    plain: &str,
    html: Option<&str>,
    rtf: Option<&str>,
) -> Result<(), String> {
    let html = html.filter(|s| !s.is_empty());
    let rtf = rtf.filter(|s| !s.is_empty());
    if html.is_none() && rtf.is_none() {
        return Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(plain.to_owned()))
            .map_err(|err| err.to_string());
    }

    let rich_ids = RichTextFormatIds::get();
    let utf16_bytes = encode_utf16_nul(plain);
    let html_bytes = html.map(encode_utf8_nul);
    let rtf_bytes = rtf.map(encode_utf8_nul);

    let _guard = OpenClipboardGuard::open()
        .ok_or_else(|| "无法打开剪贴板（可能正被其他程序占用）".to_owned())?;
    // SAFETY: 已持有 `OpenClipboardGuard`。
    unsafe { EmptyClipboard() }.map_err(|err| format!("清空剪贴板失败: {err}"))?;
    set_clipboard_bytes(CF_UNICODETEXT_FORMAT, &utf16_bytes)?;
    if rich_ids.html != 0
        && let Some(bytes) = html_bytes.as_deref()
    {
        set_clipboard_bytes(rich_ids.html, bytes)?;
    }
    if rich_ids.rtf != 0
        && let Some(bytes) = rtf_bytes.as_deref()
    {
        set_clipboard_bytes(rich_ids.rtf, bytes)?;
    }
    Ok(())
}

/// 在已打开的剪贴板中读取指定富文本格式的原始字节（受 2 MiB 上限约束）。
fn read_clipboard_rich_format(format_id: u32) -> Option<String> {
    if !is_format_available(format_id) {
        return None;
    }
    // SAFETY: 仅在持有 `OpenClipboardGuard` 期间调用；返回句柄归系统所有，不得释放。
    let handle = unsafe { GetClipboardData(format_id) }.ok()?;
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    // 允许少量尾部 NUL 对齐填充（GlobalAlloc 对齐粒度），超过上限则直接跳过不锁定复制。
    if size == 0 || size > MAX_RICH_FORMAT_BYTES + 64 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `GlobalLock` 返回非空指针且有效长度至少为 `size`。
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
    let parsed = parse_rich_format_bytes(bytes);
    let _ = unsafe { GlobalUnlock(hglobal) };
    parsed
}

/// 在已打开的剪贴板中读取 `CF_HDROP` 文件路径列表；不存在或畸形时返回 `None`。
fn read_clipboard_files() -> Option<Vec<String>> {
    if !is_format_available(CF_HDROP_FORMAT) {
        return None;
    }
    // SAFETY: 仅在持有 `OpenClipboardGuard` 期间调用；返回句柄归系统所有，不得释放。
    let handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) }.ok()?;
    let hglobal = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `GlobalLock` 返回非空指针且有效长度至少为 `size`。
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
    let parsed = parse_dropfiles_bytes(bytes);
    let _ = unsafe { GlobalUnlock(hglobal) };
    parsed
}

/// 单次打开剪贴板检查得到的结果：隐私标记、`CF_HDROP` 文件列表及可选 HTML/RTF 富文本负载。
struct ClipboardInspection {
    markers: PrivacyMarkers,
    files: Option<Vec<String>>,
    html_content: Option<String>,
    rtf_content: Option<String>,
}

/// 打开剪贴板，读取标准隐私格式标记、`CF_HDROP` 文件列表，以及在包含文本时的 HTML/RTF 负载。
fn inspect_clipboard(
    privacy_ids: &PrivacyFormatIds,
    rich_ids: &RichTextFormatIds,
    filter_privacy_formats: bool,
) -> Option<ClipboardInspection> {
    let _guard = OpenClipboardGuard::open()?;
    let markers = PrivacyMarkers {
        exclude_from_monitor: is_format_available(privacy_ids.exclude_from_monitor),
        clipboard_viewer_ignore: is_format_available(privacy_ids.clipboard_viewer_ignore),
        can_include_in_history: read_clipboard_dword(privacy_ids.can_include_in_history),
        can_upload_to_cloud: read_clipboard_dword(privacy_ids.can_upload_to_cloud),
    };
    if filter_privacy_formats && markers.should_skip() {
        return Some(ClipboardInspection {
            markers,
            files: None,
            html_content: None,
            rtf_content: None,
        });
    }
    let files = read_clipboard_files();
    let (html_content, rtf_content) =
        if files.is_none() && is_format_available(CF_UNICODETEXT_FORMAT) {
            (
                read_clipboard_rich_format(rich_ids.html),
                read_clipboard_rich_format(rich_ids.rtf),
            )
        } else {
            (None, None)
        };
    Some(ClipboardInspection {
        markers,
        files,
        html_content,
        rtf_content,
    })
}

/// RAII 进程句柄守卫，保证离开作用域时总是调用 `CloseHandle`。
struct ProcessHandleGuard(HANDLE);

impl Drop for ProcessHandleGuard {
    fn drop(&mut self) {
        // SAFETY: 仅在 `OpenProcess` 成功返回有效句柄后构造本守卫并释放一次。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// 通过 `GetClipboardOwner`（无所有者时回退 `GetForegroundWindow`）解析来源进程的可执行文件名。
///
/// 若 `OpenProcess` 被拒绝（例如提权进程）或查询失败，静默返回 `None`（fail-open），绝不阻塞轮询线程。
fn resolve_source_process_name() -> Option<String> {
    // SAFETY: `GetClipboardOwner` 与 `GetForegroundWindow` 无指针参数。
    let hwnd: HWND = unsafe { GetClipboardOwner() }
        .ok()
        .filter(|hwnd| !hwnd.0.is_null())
        .or_else(|| {
            let fg = unsafe { GetForegroundWindow() };
            (!fg.0.is_null()).then_some(fg)
        })?;

    let mut pid = 0u32;
    // SAFETY: `hwnd` 已校验非空，`pid` 为有效可写栈变量。
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }

    // 使用最小权限 `PROCESS_QUERY_LIMITED_INFORMATION`；若权限不足（如提权进程）直接 fail-open。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let _guard = ProcessHandleGuard(handle);

    let mut buffer = [0u16; 1024];
    let mut len = buffer.len() as u32;
    // SAFETY: `buffer` 有效且长度由 `len` 指明，调用成功后 `len` 为写入的 UTF-16 字符数（不含 NUL）。
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;

    let written = (len as usize).min(buffer.len());
    if written == 0 {
        return None;
    }
    let full_path = String::from_utf16_lossy(&buffer[..written]);
    extract_executable_name(&full_path)
}

/// 基于剪贴板序号的 Windows 读取器。
pub struct WindowsClipboardReader {
    clipboard: Option<Clipboard>,
    last_sequence: Option<u32>,
    last_error_sequence: Option<u32>,
    privacy_formats: &'static PrivacyFormatIds,
    rich_formats: &'static RichTextFormatIds,
    filter_privacy_formats: bool,
}

impl WindowsClipboardReader {
    /// 创建读取器；`arboard::Clipboard` 延迟到首次读取时初始化，隐私与富文本格式 ID 立即缓存。
    pub fn new() -> Self {
        Self {
            clipboard: None,
            last_sequence: None,
            last_error_sequence: None,
            privacy_formats: PrivacyFormatIds::get(),
            rich_formats: RichTextFormatIds::get(),
            filter_privacy_formats: true,
        }
    }

    /// 懒加载 `arboard::Clipboard`，失败时记录错误并返回 `None`。
    fn clipboard(&mut self) -> Option<&mut Clipboard> {
        if self.clipboard.is_none() {
            match Clipboard::new() {
                Ok(clipboard) => self.clipboard = Some(clipboard),
                Err(err) => {
                    eprintln!("pyclip: 初始化剪贴板读取器失败: {err}");
                    return None;
                }
            }
        }
        self.clipboard.as_mut()
    }
}

impl Default for WindowsClipboardReader {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardReader for WindowsClipboardReader {
    fn read(&mut self) -> Option<String> {
        self.read_with_source().map(|(text, _)| text)
    }

    fn read_capture(&mut self) -> Option<CapturePayload> {
        self.read_capture_with_source().map(|item| item.payload)
    }

    fn set_filter_privacy_formats(&mut self, enabled: bool) {
        self.filter_privacy_formats = enabled;
    }

    fn read_with_source(&mut self) -> Option<(String, Option<String>)> {
        let (sequence, _, _, _, source_process) = self.next_capturable()?;
        let text = self.try_read_text(sequence)?;
        Some((text, source_process))
    }

    fn read_capture_with_source(&mut self) -> Option<CapturedItem> {
        let (sequence, files, html_content, rtf_content, source_process) =
            self.next_capturable()?;
        if let Some(paths) = files {
            return Some(CapturedItem {
                payload: CapturePayload::Files(paths),
                source_process,
            });
        }

        // 图片优先：arboard 在 Windows 会依次尝试 CF_PNG、CF_DIBV5；
        // 实测仅提供 CF_DIB 的剪贴板会被系统合成为 DIBV5，无需额外解析。
        let image = {
            let clipboard = self.clipboard()?;
            clipboard.get_image()
        };

        let payload = match image {
            Ok(image) if !image.bytes.is_empty() => Some(CapturePayload::Image {
                width: image.width as u32,
                height: image.height as u32,
                rgba: image.bytes.into_owned(),
            }),
            Ok(_) => self
                .try_read_text(sequence)
                .map(|text| CapturePayload::Text {
                    text,
                    html_content,
                    rtf_content,
                }),
            Err(err) => {
                // 纯文本剪贴板读取图片必然失败，属正常情况，不刷日志。
                if !matches!(err, arboard::Error::ContentNotAvailable)
                    && self.last_error_sequence != Some(sequence)
                {
                    self.last_error_sequence = Some(sequence);
                    eprintln!("pyclip: 读取剪贴板图片失败（序号 {sequence}）: {err}");
                }
                self.try_read_text(sequence)
                    .map(|text| CapturePayload::Text {
                        text,
                        html_content,
                        rtf_content,
                    })
            }
        }?;

        Some(CapturedItem {
            payload,
            source_process,
        })
    }

    fn skip_current(&mut self) -> Option<CapturePayload> {
        // SAFETY: 该函数无参数、不涉及指针，仅查询当前窗口站的剪贴板序号。
        let current = unsafe { GetClipboardSequenceNumber() };
        self.last_sequence = Some(current);
        None
    }
}

impl WindowsClipboardReader {
    /// 序号变化时打开剪贴板，返回序号、`CF_HDROP` 文件列表、HTML/RTF 负载与来源进程名。
    ///
    /// - 只在序号变化时读取；即使本次因隐私标记或读取失败跳过，同一序号也不会重复处理。
    /// - 开启隐私格式过滤时，带标准隐私标记的内容直接跳过。
    /// - 来源进程解析失败（例如提权进程）时返回 `None`（fail-open），不阻塞轮询。
    #[allow(clippy::type_complexity)]
    fn next_capturable(
        &mut self,
    ) -> Option<(
        u32,
        Option<Vec<String>>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> {
        // SAFETY: 该函数无参数、不涉及指针，仅查询当前窗口站的剪贴板序号。
        let current = unsafe { GetClipboardSequenceNumber() };
        if !should_read(self.last_sequence, current) {
            return None;
        }
        let source_process = resolve_source_process_name();
        let inspection = inspect_clipboard(
            self.privacy_formats,
            self.rich_formats,
            self.filter_privacy_formats,
        )?;
        // 先记账再判定：即使本次因隐私格式跳过或后续读取失败，同一序号也不会被反复重试。
        self.last_sequence = Some(current);
        if self.filter_privacy_formats && inspection.markers.should_skip() {
            return None;
        }
        Some((
            current,
            inspection.files,
            inspection.html_content,
            inspection.rtf_content,
            source_process,
        ))
    }

    /// 读取文本；空文本返回 `None`。
    fn try_read_text(&mut self, sequence: u32) -> Option<String> {
        let result = {
            let clipboard = self.clipboard()?;
            clipboard.get_text()
        };

        match result {
            Ok(text) if !text.is_empty() => Some(text),
            Ok(_) => None,
            Err(err) => {
                // 同一序号只记录一次，避免每个 tick 刷屏。
                if self.last_error_sequence != Some(sequence) {
                    self.last_error_sequence = Some(sequence);
                    eprintln!("pyclip: 读取剪贴板文本失败（序号 {sequence}）: {err}");
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::should_read;

    #[test]
    fn reads_on_first_tick_and_on_sequence_change() {
        assert!(should_read(None, 7), "首次读取应返回 true");
        assert!(!should_read(Some(7), 7), "序号未变应返回 false");
        assert!(should_read(Some(7), 8), "序号变化应返回 true");
    }
}
