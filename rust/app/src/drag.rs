//! 原生 Win32 OLE 卡片拖出：纯 Rust 负载编码 + Windows `DoDragDrop` 拖拽源。
//!
//! 设计要点：
//! - 纯 Rust 编解码与阈值判定逻辑不依赖 Win32 API，可在 Linux 与 Windows 上完整单测；
//! - `TEXT` 导出 `CF_UNICODETEXT`（UTF-16LE + NUL）；
//! - `FILES` 导出 `CF_HDROP` 与 `Preferred DropEffect = DROPEFFECT_COPY`，严禁 `DROPEFFECT_MOVE`；
//! - `IMAGE` 导出 `CF_HDROP`（已校验位于 `ImageStore` 内的 PNG 文件）、注册格式 `PNG`、
//!   `CF_DIB`（32 位自底向上 BGRA 位图）与 `Preferred DropEffect = DROPEFFECT_COPY`，严禁 `DROPEFFECT_MOVE`；
//! - 非 Windows 平台提供无操作占位实现，保持编译与单测通过。

use eframe::egui::Pos2;
use pyclip_core::{encode_dropfiles_utf16, encode_utf16_nul};

/// 卡片拖拽启动的最小指针移动距离（egui 逻辑像素）。
///
/// 小于该阈值的按下与抬起保持普通点击语义（`RowAction::Paste`），避免轻触抖动误触发拖拽。
pub const CARD_DRAG_THRESHOLD_PX: f32 = 6.0;

/// Win32 `BITMAPINFOHEADER` 固定字节长度。
const BITMAPINFOHEADER_SIZE: usize = 40;

/// 判断当前指针状态是否已达到卡片拖拽启动阈值。
pub fn should_start_card_drag(
    press_origin: Option<Pos2>,
    current_pos: Option<Pos2>,
    primary_down: bool,
    threshold: f32,
) -> bool {
    if !primary_down {
        return false;
    }
    let (Some(origin), Some(current)) = (press_origin, current_pos) else {
        return false;
    };
    origin.distance(current) >= threshold.max(0.0)
}

/// 准备交给 OLE `DoDragDrop` 的纯字节负载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragPayload {
    /// 纯文本条目：`CF_UNICODETEXT`（UTF-16LE NUL 结尾）。
    Text { utf16_nul: Vec<u8> },
    /// 文件列表条目：`CF_HDROP`（UTF-16LE `DROPFILES`）。
    Files { dropfiles: Vec<u8> },
    /// 图片条目：`CF_HDROP`（PNG 文件路径）+ 原始 PNG 字节 + `CF_DIB`（32 位 BGRA）。
    Image {
        dropfiles: Vec<u8>,
        png: Vec<u8>,
        dib: Vec<u8>,
    },
}

/// 一次 OLE 拖出操作的最终结果。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // 各变体按平台构造：Windows 构造 Dropped/Cancelled/Failed，非 Windows 构造 Unsupported。
pub enum DragOutcome {
    /// 目标窗口接受了放置（`DRAGDROP_S_DROP` 且最终效果非 `DROPEFFECT_NONE`）。
    Dropped,
    /// 用户按 Esc 取消、在无效目标松手或系统取消拖拽。
    Cancelled,
    /// 非 Windows 平台不支持原生 OLE 拖拽。
    Unsupported,
    /// COM / OLE 初始化或执行失败。
    Failed(String),
}

/// 将 UTF-8 文本编码为 Win32 `CF_UNICODETEXT`（UTF-16LE + 末尾 NUL）。
pub fn encode_unicode_text(text: &str) -> Vec<u8> {
    encode_utf16_nul(text)
}

/// 去除 Windows `canonicalize()` 产生的扩展路径前缀（`\\?\` / `\\?\UNC\`），
/// 避免部分浏览器与旧版桌面应用拒绝接受带 verbatim 前缀的 `CF_HDROP` 路径。
pub fn strip_win32_verbatim_prefix(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        path.to_owned()
    }
}

/// 将 RGBA8 像素编码为 Win32 `CF_DIB`（40 字节 `BITMAPINFOHEADER` + 自底向上 32 位 BGRA）。
///
/// 采用 32 位 `BI_RGB`（每像素 4 字节，行宽天然 4 字节对齐），无需额外行填充，
/// 可被画图、Word、Photoshop 等仅接收位图的桌面目标直接粘贴。
pub fn encode_dib_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("图片尺寸无效（宽或高为 0）".to_owned());
    }
    let width_i32 = i32::try_from(width).map_err(|_| "图片宽度超出 DIB 限制".to_owned())?;
    let height_i32 = i32::try_from(height).map_err(|_| "图片高度超出 DIB 限制".to_owned())?;
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "图片行字节数溢出".to_owned())?;
    let pixel_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "图片像素字节数溢出".to_owned())?;
    let size_image = u32::try_from(pixel_bytes).map_err(|_| "图片体积超出 DIB 限制".to_owned())?;
    if rgba.len() != pixel_bytes {
        return Err(format!(
            "RGBA 像素长度不匹配：期望 {pixel_bytes} 字节，实际 {} 字节",
            rgba.len()
        ));
    }
    let total_bytes = BITMAPINFOHEADER_SIZE
        .checked_add(pixel_bytes)
        .ok_or_else(|| "DIB 缓冲区大小溢出".to_owned())?;

    let mut dib = Vec::with_capacity(total_bytes);
    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&(BITMAPINFOHEADER_SIZE as u32).to_le_bytes()); // biSize
    dib.extend_from_slice(&width_i32.to_le_bytes()); // biWidth
    dib.extend_from_slice(&height_i32.to_le_bytes()); // biHeight (>0: bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount (BGRA)
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression (BI_RGB)
    dib.extend_from_slice(&size_image.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // 自底向上逐行写入 BGRA 像素。
    for row in (0..height as usize).rev() {
        let start = row * row_bytes;
        let row_slice = &rgba[start..start + row_bytes];
        for px in row_slice.chunks_exact(4) {
            dib.push(px[2]); // B
            dib.push(px[1]); // G
            dib.push(px[0]); // R
            dib.push(px[3]); // A
        }
    }

    Ok(dib)
}

/// 构造文本拖拽负载。
pub fn build_text_payload(text: &str) -> DragPayload {
    DragPayload::Text {
        utf16_nul: encode_unicode_text(text),
    }
}

/// 构造文件列表拖拽负载（仅 `CF_HDROP`）。
pub fn build_files_payload(paths: &[String]) -> Result<DragPayload, String> {
    let cleaned: Vec<String> = paths
        .iter()
        .map(|path| strip_win32_verbatim_prefix(path))
        .collect();
    let dropfiles = encode_dropfiles_utf16(&cleaned)?;
    Ok(DragPayload::Files { dropfiles })
}

/// 构造图片拖拽负载（`CF_HDROP` + 原始 `PNG` + `CF_DIB`）。
pub fn build_image_payload(
    image_path: &str,
    png: Vec<u8>,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<DragPayload, String> {
    let clean_path = strip_win32_verbatim_prefix(image_path);
    let dropfiles = encode_dropfiles_utf16(&[clean_path])?;
    let dib = encode_dib_from_rgba(width, height, rgba)?;
    Ok(DragPayload::Image {
        dropfiles,
        png,
        dib,
    })
}

/// 在 UI 线程发起原生 OLE `DoDragDrop`。
///
/// 仅允许 `DROPEFFECT_COPY`，绝不导出 `DROPEFFECT_MOVE`。
pub fn start_ole_drag(payload: DragPayload) -> DragOutcome {
    imp::start_ole_drag(payload)
}

#[cfg(not(windows))]
mod imp {
    use super::{DragOutcome, DragPayload};

    pub(super) fn start_ole_drag(_payload: DragPayload) -> DragOutcome {
        DragOutcome::Unsupported
    }
}

#[cfg(windows)]
mod imp {
    use std::mem::ManuallyDrop;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};

    use pyclip_core::DROPEFFECT_COPY as PREFERRED_DROPEFFECT_COPY;
    use windows::Win32::Foundation::{
        DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
        DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_INVALIDARG, E_NOTIMPL,
        E_OUTOFMEMORY, GlobalFree, HGLOBAL, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{
        DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl,
        IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
    };
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    use windows::Win32::System::Ole::{
        CF_DIB, CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop,
        IDropSource, IDropSource_Impl, OleInitialize, OleUninitialize,
    };
    use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
    use windows::core::{BOOL, Error, HRESULT, Ref, Result as WinResult, implement_decl, w};

    use super::{DragOutcome, DragPayload};

    /// `OleInitialize` 在当前线程 COM 已以不兼容模式（MTA）初始化时返回的错误码。
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

    /// UI 线程 OLE 生命周期守卫：成功调用 `OleInitialize`（包括 `S_OK` 与 `S_FALSE`）后，
    /// 在离开作用域时平衡调用一次 `OleUninitialize`，避免 COM 引用计数泄漏。
    struct OleInitGuard {
        initialized: bool,
    }

    impl OleInitGuard {
        fn init() -> Result<Self, String> {
            // SAFETY: 在 UI 线程调用 `OleInitialize(None)` 初始化当前 STA 线程的 OLE 子系统。
            match unsafe { OleInitialize(None) } {
                Ok(()) => Ok(Self { initialized: true }),
                Err(err) if err.code().0 == RPC_E_CHANGED_MODE => {
                    Err("无法初始化 OLE 拖拽（当前线程 COM 模式不兼容）".to_owned())
                }
                Err(err) => Err(format!("初始化 OLE 拖拽失败：{err}")),
            }
        }
    }

    impl Drop for OleInitGuard {
        fn drop(&mut self) {
            if self.initialized {
                // SAFETY: 仅在 `OleInitialize` 成功返回 `Ok(())` 后平衡调用一次。
                unsafe { OleUninitialize() };
            }
        }
    }

    /// 缓存注册剪贴板格式 ID（`"PNG"` 与 `"Preferred DropEffect"`）。
    #[derive(Debug, Clone, Copy)]
    struct RegisteredFormats {
        png: u16,
        preferred_drop_effect: u16,
    }

    impl RegisteredFormats {
        fn get() -> &'static Self {
            static FORMATS: OnceLock<RegisteredFormats> = OnceLock::new();
            FORMATS.get_or_init(|| unsafe {
                let png = RegisterClipboardFormatW(w!("PNG"));
                let preferred = RegisterClipboardFormatW(w!("Preferred DropEffect"));
                Self {
                    png: u16::try_from(png).unwrap_or(0),
                    preferred_drop_effect: u16::try_from(preferred).unwrap_or(0),
                }
            })
        }
    }

    /// 尚未移交调用方的 `HGLOBAL` 守卫：在写入失败时自动释放，防止全局内存句柄泄漏。
    struct OwnedGlobal(Option<HGLOBAL>);

    impl OwnedGlobal {
        fn alloc_and_fill(bytes: &[u8]) -> WinResult<HGLOBAL> {
            let alloc_len = bytes.len().max(1);
            // SAFETY: 分配可移动且清零的全局内存块；失败时返回 `E_OUTOFMEMORY`。
            let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_len) }
                .map_err(|_| Error::from_hresult(E_OUTOFMEMORY))?;
            let mut guard = Self(Some(hglobal));
            // SAFETY: `hglobal` 由本函数刚分配，锁定后写入精确字节数并立即解锁。
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                return Err(Error::from_hresult(E_OUTOFMEMORY));
            }
            if !bytes.is_empty() {
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
                }
            }
            let _ = unsafe { GlobalUnlock(hglobal) };
            // 移交所有权给 `STGMEDIUM`（`pUnkForRelease = None`，由目标方调用 `ReleaseStgMedium` 释放）。
            guard.0 = None;
            Ok(hglobal)
        }
    }

    impl Drop for OwnedGlobal {
        fn drop(&mut self) {
            if let Some(hglobal) = self.0.take() {
                // SAFETY: 仅在未成功移交给调用方时释放。
                let _ = unsafe { GlobalFree(Some(hglobal)) };
            }
        }
    }

    struct FormatEntry {
        format_id: u16,
        bytes: Vec<u8>,
    }

    struct DragDropSource;

    implement_decl! {
        impl DragDropSource as DragDropSource_Impl: [IDropSource]
    }

    impl IDropSource_Impl for DragDropSource_Impl {
        fn QueryContinueDrag(
            &self,
            fescapepressed: BOOL,
            grfkeystate: MODIFIERKEYS_FLAGS,
        ) -> HRESULT {
            if fescapepressed.as_bool() {
                return DRAGDROP_S_CANCEL;
            }
            if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
                return DRAGDROP_S_DROP;
            }
            S_OK
        }

        fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
            DRAGDROP_S_USEDEFAULTCURSORS
        }
    }

    struct FormatEnumerator {
        formats: Arc<Vec<FormatEntry>>,
        index: AtomicUsize,
    }

    implement_decl! {
        impl FormatEnumerator as FormatEnumerator_Impl: [IEnumFORMATETC]
    }

    impl IEnumFORMATETC_Impl for FormatEnumerator_Impl {
        fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
            if rgelt.is_null() || (celt > 1 && pceltfetched.is_null()) {
                return E_INVALIDARG;
            }
            let mut fetched = 0u32;
            while fetched < celt {
                let current = self.index.load(Ordering::Relaxed);
                let Some(entry) = self.formats.get(current) else {
                    break;
                };
                self.index.store(current + 1, Ordering::Relaxed);
                let fmt = FORMATETC {
                    cfFormat: entry.format_id,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL.0 as u32,
                };
                // SAFETY: 调用方保证 `rgelt` 至少可容纳 `celt` 个 `FORMATETC`。
                unsafe {
                    rgelt.add(fetched as usize).write(fmt);
                }
                fetched += 1;
            }
            if !pceltfetched.is_null() {
                // SAFETY: 调用方提供了非空计数输出指针。
                unsafe {
                    *pceltfetched = fetched;
                }
            }
            if fetched == celt { S_OK } else { S_FALSE }
        }

        fn Skip(&self, celt: u32) -> WinResult<()> {
            let current = self.index.load(Ordering::Relaxed);
            let next = current.saturating_add(celt as usize);
            if next <= self.formats.len() {
                self.index.store(next, Ordering::Relaxed);
                Ok(())
            } else {
                self.index.store(self.formats.len(), Ordering::Relaxed);
                Err(Error::from_hresult(S_FALSE))
            }
        }

        fn Reset(&self) -> WinResult<()> {
            self.index.store(0, Ordering::Relaxed);
            Ok(())
        }

        fn Clone(&self) -> WinResult<IEnumFORMATETC> {
            let cloned = FormatEnumerator {
                formats: Arc::clone(&self.formats),
                index: AtomicUsize::new(self.index.load(Ordering::Relaxed)),
            };
            Ok(cloned.into())
        }
    }

    struct DragDataObject {
        formats: Arc<Vec<FormatEntry>>,
    }

    implement_decl! {
        impl DragDataObject as DragDataObject_Impl: [IDataObject]
    }

    impl DragDataObject_Impl {
        fn find_format(&self, pformatetc: *const FORMATETC) -> Result<&FormatEntry, HRESULT> {
            if pformatetc.is_null() {
                return Err(E_INVALIDARG);
            }
            // SAFETY: 已校验 `pformatetc` 非空。
            let req = unsafe { &*pformatetc };
            if req.dwAspect != DVASPECT_CONTENT.0 {
                return Err(DV_E_DVASPECT);
            }
            if req.lindex != -1 {
                return Err(DV_E_LINDEX);
            }
            if (req.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
                return Err(DV_E_TYMED);
            }
            self.formats
                .iter()
                .find(|entry| entry.format_id == req.cfFormat)
                .ok_or(DV_E_FORMATETC)
        }
    }

    impl IDataObject_Impl for DragDataObject_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
            let entry = self
                .find_format(pformatetcin)
                .map_err(Error::from_hresult)?;
            let hglobal = OwnedGlobal::alloc_and_fill(&entry.bytes)?;
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }

        fn GetDataHere(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *mut STGMEDIUM,
        ) -> WinResult<()> {
            Err(Error::from_hresult(E_NOTIMPL))
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
            match self.find_format(pformatetc) {
                Ok(_) => S_OK,
                Err(hr) => hr,
            }
        }

        fn GetCanonicalFormatEtc(
            &self,
            _pformatectin: *const FORMATETC,
            pformatetcout: *mut FORMATETC,
        ) -> HRESULT {
            if !pformatetcout.is_null() {
                // SAFETY: 调用方传入有效输出指针时清零 `ptd`。
                unsafe {
                    (*pformatetcout).ptd = std::ptr::null_mut();
                }
            }
            DATA_S_SAMEFORMATETC
        }

        fn SetData(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *const STGMEDIUM,
            _frelease: BOOL,
        ) -> WinResult<()> {
            Err(Error::from_hresult(E_NOTIMPL))
        }

        fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
            if dwdirection != DATADIR_GET.0 as u32 {
                return Err(Error::from_hresult(E_NOTIMPL));
            }
            let enumerator = FormatEnumerator {
                formats: Arc::clone(&self.formats),
                index: AtomicUsize::new(0),
            };
            Ok(enumerator.into())
        }

        fn DAdvise(
            &self,
            _pformatetc: *const FORMATETC,
            _advf: u32,
            _padvsink: Ref<IAdviseSink>,
        ) -> WinResult<u32> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }

        fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }

        fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
            Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
        }
    }

    fn build_format_entries(payload: DragPayload) -> Vec<FormatEntry> {
        let registered = RegisteredFormats::get();
        let copy_effect = PREFERRED_DROPEFFECT_COPY.to_le_bytes().to_vec();
        match payload {
            DragPayload::Text { utf16_nul } => vec![FormatEntry {
                format_id: CF_UNICODETEXT.0,
                bytes: utf16_nul,
            }],
            DragPayload::Files { dropfiles } => {
                let mut entries = vec![FormatEntry {
                    format_id: CF_HDROP.0,
                    bytes: dropfiles,
                }];
                if registered.preferred_drop_effect != 0 {
                    entries.push(FormatEntry {
                        format_id: registered.preferred_drop_effect,
                        bytes: copy_effect,
                    });
                }
                entries
            }
            DragPayload::Image {
                dropfiles,
                png,
                dib,
            } => {
                let mut entries = vec![FormatEntry {
                    format_id: CF_HDROP.0,
                    bytes: dropfiles,
                }];
                if registered.png != 0 {
                    entries.push(FormatEntry {
                        format_id: registered.png,
                        bytes: png,
                    });
                }
                entries.push(FormatEntry {
                    format_id: CF_DIB.0,
                    bytes: dib,
                });
                if registered.preferred_drop_effect != 0 {
                    entries.push(FormatEntry {
                        format_id: registered.preferred_drop_effect,
                        bytes: copy_effect,
                    });
                }
                entries
            }
        }
    }

    pub(super) fn start_ole_drag(payload: DragPayload) -> DragOutcome {
        // 先构造 OLE 守卫，利用 Rust 逆序 Drop 保证 COM 接口对象先于 `OleUninitialize` 释放。
        let _ole_guard = match OleInitGuard::init() {
            Ok(guard) => guard,
            Err(err) => return DragOutcome::Failed(err),
        };

        let formats = Arc::new(build_format_entries(payload));
        let data_object: IDataObject = DragDataObject { formats }.into();
        let drop_source: IDropSource = DragDropSource.into();
        let mut final_effect = DROPEFFECT_NONE;

        // 严禁导出 DROPEFFECT_MOVE，防止目标应用移动/删除原始文件或 ImageStore 内部 PNG。
        // SAFETY: 当前线程已完成 `OleInitialize`，传入有效的 COM 接口指针与输出指针。
        let hr = unsafe {
            DoDragDrop(
                &data_object,
                &drop_source,
                DROPEFFECT_COPY,
                &mut final_effect,
            )
        };

        if hr == DRAGDROP_S_DROP && final_effect != DROPEFFECT_NONE {
            DragOutcome::Dropped
        } else if hr == DRAGDROP_S_CANCEL || hr == DRAGDROP_S_DROP {
            DragOutcome::Cancelled
        } else {
            DragOutcome::Failed(format!("OLE 拖拽执行失败 (0x{:08X})", hr.0 as u32))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;
    use pyclip_core::parse_dropfiles_bytes;

    #[test]
    fn drag_threshold_disambiguates_click_jitter_from_real_drag() {
        let origin = Some(pos2(100.0, 200.0));
        // 指针未按下：绝不启动拖拽。
        assert!(!should_start_card_drag(
            origin,
            Some(pos2(120.0, 200.0)),
            false,
            CARD_DRAG_THRESHOLD_PX,
        ));
        // 缺少起点或当前点：绝不启动拖拽。
        assert!(!should_start_card_drag(
            None,
            Some(pos2(120.0, 200.0)),
            true,
            CARD_DRAG_THRESHOLD_PX,
        ));
        assert!(!should_start_card_drag(
            origin,
            None,
            true,
            CARD_DRAG_THRESHOLD_PX,
        ));
        // 移动距离小于阈值（例如 3px 抖动）：保持点击语义。
        assert!(!should_start_card_drag(
            origin,
            Some(pos2(103.0, 202.0)),
            true,
            CARD_DRAG_THRESHOLD_PX,
        ));
        // 恰好达到阈值：启动拖拽。
        assert!(should_start_card_drag(
            origin,
            Some(pos2(100.0 + CARD_DRAG_THRESHOLD_PX, 200.0)),
            true,
            CARD_DRAG_THRESHOLD_PX,
        ));
        // 对角线移动超过阈值：启动拖拽。
        assert!(should_start_card_drag(
            origin,
            Some(pos2(105.0, 205.0)),
            true,
            CARD_DRAG_THRESHOLD_PX,
        ));
    }

    #[test]
    fn unicode_text_payload_encodes_utf16le_with_null_terminator() {
        let payload = build_text_payload("Hi 世界😀");
        let DragPayload::Text { utf16_nul } = payload else {
            panic!("应构造 Text 负载");
        };
        assert_eq!(utf16_nul.len() % 2, 0);
        let units: Vec<u16> = utf16_nul
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0));
        let decoded = String::from_utf16(&units[..units.len() - 1]).expect("应为合法 UTF-16");
        assert_eq!(decoded, "Hi 世界😀");

        // 空字符串仍应包含单个 UTF-16 NUL 终止符。
        assert_eq!(encode_unicode_text(""), vec![0, 0]);
    }

    #[test]
    fn files_payload_encodes_cf_hdrop_and_strips_verbatim_prefix() {
        let paths = vec![
            r"\\?\C:\Users\Alice\report.pdf".to_owned(),
            r"\\?\UNC\server\share\notes.txt".to_owned(),
            r"D:\Photos\holiday.png".to_owned(),
        ];
        let payload = build_files_payload(&paths).expect("构造文件负载应成功");
        let DragPayload::Files { dropfiles } = payload else {
            panic!("应构造 Files 负载");
        };
        let parsed = parse_dropfiles_bytes(&dropfiles).expect("应能反解 CF_HDROP");
        assert_eq!(
            parsed,
            vec![
                r"C:\Users\Alice\report.pdf",
                r"\\server\share\notes.txt",
                r"D:\Photos\holiday.png",
            ]
        );

        assert!(build_files_payload(&[]).is_err());
    }

    #[test]
    fn image_payload_encodes_cf_hdrop_png_and_bottom_up_bgra_dib() {
        // 2x2 图像：
        // 行 0（顶部）：红 (255,0,0,255), 绿 (0,255,0,128)
        // 行 1（底部）：蓝 (0,0,255,64),  白 (255,255,255,255)
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 128, // row 0
            0, 0, 255, 64, 255, 255, 255, 255, // row 1
        ];
        let fake_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let payload = build_image_payload(
            r"\\?\C:\Users\Alice\.pyclipboard-history\storage\images\img_1.png",
            fake_png.clone(),
            2,
            2,
            &rgba,
        )
        .expect("构造图片负载应成功");

        let DragPayload::Image {
            dropfiles,
            png,
            dib,
        } = payload
        else {
            panic!("应构造 Image 负载");
        };

        assert_eq!(png, fake_png);
        assert_eq!(
            parse_dropfiles_bytes(&dropfiles).expect("应能反解图片 CF_HDROP"),
            vec![r"C:\Users\Alice\.pyclipboard-history\storage\images\img_1.png"]
        );

        // 校验 BITMAPINFOHEADER（40 字节）与 16 字节像素数据。
        assert_eq!(dib.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40); // biSize
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 2); // biWidth
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2); // biHeight
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1); // biPlanes
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32); // biBitCount
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0); // BI_RGB
        assert_eq!(u32::from_le_bytes(dib[20..24].try_into().unwrap()), 16); // biSizeImage

        // 自底向上：先输出原 row 1（蓝、白），再输出原 row 0（红、绿），通道为 BGRA。
        assert_eq!(
            &dib[40..],
            &[
                255, 0, 0, 64, 255, 255, 255, 255, // row 1 (bottom)
                0, 0, 255, 255, 0, 255, 0, 128, // row 0 (top)
            ]
        );
    }

    #[test]
    fn encode_dib_rejects_zero_dimensions_or_mismatched_length() {
        assert!(encode_dib_from_rgba(0, 1, &[]).is_err());
        assert!(encode_dib_from_rgba(1, 0, &[]).is_err());
        assert!(encode_dib_from_rgba(2, 2, &[0u8; 12]).is_err());
    }

    #[test]
    fn strip_win32_verbatim_prefix_preserves_normal_paths() {
        assert_eq!(
            strip_win32_verbatim_prefix(r"C:\Temp\a.png"),
            r"C:\Temp\a.png"
        );
        assert_eq!(
            strip_win32_verbatim_prefix(r"\\?\C:\Temp\a.png"),
            r"C:\Temp\a.png"
        );
        assert_eq!(
            strip_win32_verbatim_prefix(r"\\?\UNC\nas\share\a.png"),
            r"\\nas\share\a.png"
        );
    }
}
