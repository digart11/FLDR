//! `IDataObject` implementation for FLDR drag-out.
//!
//! # Formats offered (Phase 1 — real files)
//! - `CF_HDROP`                — HGLOBAL with `DROPFILES` + UTF-16 path list
//! - `CFSTR_SHELLIDLIST`       — CIDA for link-enabled filesystem drags
//! - `CFSTR_PREFERREDDROPEFFECT` — explicit clipboard or single-effect intent
//! - `AtlasInternalSource`       — HGLOBAL with single `0u32` (signals intra-FLDR)
//!
//! # Formats consumed (written by target)
//! - `CFSTR_PERFORMEDDROPEFFECT` — stored in `performed_effect`; caller reads it
//!   after `DoDragDrop` returns to decide whether to delete source files.
//!
//! # Future (Phase 5 — virtual / archive)
//! Add `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS` (TYMED_ISTREAM) here.
#![allow(unsafe_code)]
// reason: COM vtable, HGLOBAL and raw-pointer manipulation are inherently unsafe.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use windows::core::{implement, Error, Ref, Result, BOOL, HRESULT};
use windows::Win32::Foundation::{
    GlobalFree, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, E_UNEXPECTED, HGLOBAL, S_FALSE,
};
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA,
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::Com::Urlmon::CopyStgMedium;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{ReleaseStgMedium, CF_HDROP, DROPEFFECT};
use windows::Win32::UI::Shell::DROPFILES;

use super::clipboard_formats::{
    cf_fldr_source, cf_performed_drop_effect, cf_preferred_drop_effect, cf_shell_id_list,
};

// ─── helpers ────────────────────────────────────────────────────────────────

/// Build an `HGLOBAL` containing a `DROPFILES` structure followed by a
/// double-null-terminated list of UTF-16 path strings.
///
/// # Safety
/// The returned `isize` is a valid HGLOBAL if non-zero.
/// The caller is responsible for calling `GlobalFree` eventually.
unsafe fn build_hdrop(paths: &[PathBuf]) -> isize {
    // Encode each path as a null-terminated UTF-16 string.
    let mut wide: Vec<u16> = Vec::new();
    for path in paths {
        wide.extend(OsStr::new(path).encode_wide());
        wide.push(0); // null terminator
    }
    wide.push(0); // double-null list terminator

    let dropfiles_size = std::mem::size_of::<DROPFILES>();
    let total = dropfiles_size + wide.len() * std::mem::size_of::<u16>();

    let hglobal = GlobalAlloc(GMEM_MOVEABLE, total).unwrap_or_default();
    if hglobal.is_invalid() {
        return 0;
    }
    let ptr = GlobalLock(hglobal) as *mut u8;
    if ptr.is_null() {
        let _ = GlobalFree(Some(hglobal));
        return 0;
    }

    // Zero the header.
    std::ptr::write_bytes(ptr, 0, dropfiles_size);

    let df = ptr as *mut DROPFILES;
    (*df).pFiles = dropfiles_size as u32;
    (*df).fWide = BOOL(1);

    // Copy wide chars after the DROPFILES header.
    let data_ptr = ptr.add(dropfiles_size) as *mut u16;
    std::ptr::copy_nonoverlapping(wide.as_ptr(), data_ptr, wide.len());

    let _ = GlobalUnlock(hglobal);
    hglobal.0 as isize
}

/// CIDA stores a count, then byte offsets to the parent and each item.
/// An empty desktop parent makes absolute PIDLs valid even across folders.
unsafe fn shell_id_list(paths: &[PathBuf]) -> Option<Vec<u8>> {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, ILGetSize};

    let count = u32::try_from(paths.len()).ok()?;
    let header = count.checked_add(2)?.checked_mul(4)?;
    let mut bytes = vec![0u8; header as usize + 2]; // terminating USHORT for desktop
    bytes[..4].copy_from_slice(&count.to_le_bytes());
    bytes[4..8].copy_from_slice(&header.to_le_bytes());
    for (i, path) in paths.iter().enumerate() {
        let offset = u32::try_from(bytes.len()).ok()?;
        let slot = 8 + i * 4;
        bytes[slot..slot + 4].copy_from_slice(&offset.to_le_bytes());

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        if pidl.is_null() {
            return None; // Never offer a partial selection.
        }
        let size = ILGetSize(Some(pidl));
        if size < 2 || offset.checked_add(size).is_none() {
            ILFree(Some(pidl));
            return None;
        }
        bytes.extend_from_slice(std::slice::from_raw_parts(pidl.cast::<u8>(), size as usize));
        ILFree(Some(pidl));
    }
    Some(bytes)
}

/// Build an `HGLOBAL` containing arbitrary bytes (e.g. PNG data or a DIB).
pub(super) unsafe fn build_bytes_hglobal(bytes: &[u8]) -> isize {
    if bytes.is_empty() {
        return 0;
    }
    let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).unwrap_or_default();
    if hglobal.is_invalid() {
        return 0;
    }
    let ptr = GlobalLock(hglobal) as *mut u8;
    if ptr.is_null() {
        let _ = GlobalFree(Some(hglobal));
        return 0;
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    let _ = GlobalUnlock(hglobal);
    hglobal.0 as isize
}

/// Build an `HGLOBAL` containing a single `u32` value (e.g. `DROPEFFECT`).
pub(super) unsafe fn build_u32_hglobal(value: u32) -> isize {
    let hglobal = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of::<u32>()).unwrap_or_default();
    if hglobal.is_invalid() {
        return 0;
    }
    let ptr = GlobalLock(hglobal) as *mut u32;
    if ptr.is_null() {
        let _ = GlobalFree(Some(hglobal));
        return 0;
    }
    ptr.write(value);
    let _ = GlobalUnlock(hglobal);
    hglobal.0 as isize
}

/// Clone an HGLOBAL by allocating a new one of the same size and `memcpy`.
unsafe fn clone_hglobal(src: isize) -> isize {
    let src_hg = HGLOBAL(src as *mut _);
    let size = GlobalSize(src_hg);
    if size == 0 {
        return 0;
    }
    let src_ptr = GlobalLock(src_hg) as *const u8;
    if src_ptr.is_null() {
        return 0;
    }
    let dst_hg = GlobalAlloc(GMEM_MOVEABLE, size).unwrap_or_default();
    if dst_hg.is_invalid() {
        let _ = GlobalUnlock(src_hg);
        return 0;
    }
    let dst_ptr = GlobalLock(dst_hg) as *mut u8;
    if dst_ptr.is_null() {
        let _ = GlobalUnlock(src_hg);
        let _ = GlobalFree(Some(dst_hg));
        return 0;
    }
    std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, size);
    let _ = GlobalUnlock(src_hg);
    let _ = GlobalUnlock(dst_hg);
    dst_hg.0 as isize
}

// ─── Format-entry cache (pre-built at construction) ─────────────────────────

/// One pre-rendered format: its descriptor + the raw HGLOBAL (or 0 if failed).
pub(super) struct FormatEntry {
    fmt: FORMATETC,
    hglobal: std::cell::Cell<isize>,
}

impl FormatEntry {
    pub(super) fn new_hglobal(cf: u16, hg: isize) -> Self {
        Self {
            fmt: FORMATETC {
                cfFormat: cf,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            },
            hglobal: std::cell::Cell::new(hg),
        }
    }
}

impl Drop for FormatEntry {
    fn drop(&mut self) {
        if self.hglobal.get() != 0 {
            unsafe {
                let _ = GlobalFree(Some(HGLOBAL(self.hglobal.get() as *mut _)));
            }
            self.hglobal.set(0);
        }
    }
}

/// Shell private formats include both bitmap HGLOBALs and the DragContext IStream.
/// CopyStgMedium/ReleaseStgMedium preserve COM ownership, including pUnkForRelease.
struct DynamicFormat {
    fmt: FORMATETC,
    medium: STGMEDIUM,
}

pub(super) struct ImageFormats {
    pub(super) reply: flume::Receiver<Option<(Vec<u8>, Vec<u8>)>>,
    png_format: u16,
    rendered: std::cell::OnceCell<Option<(Vec<u8>, Vec<u8>)>>,
}

impl ImageFormats {
    pub(super) fn new(png_format: u16, reply: flume::Receiver<Option<(Vec<u8>, Vec<u8>)>>) -> Self {
        Self { reply, png_format, rendered: Default::default() }
    }
    fn ids(&self) -> std::array::IntoIter<u16, 2> {
        [self.png_format, windows::Win32::System::Ole::CF_DIB.0].into_iter()
    }
    fn bytes(&self, format: u16) -> Option<&[u8]> {
        let (png, dib) = self.rendered.get_or_init(|| self.reply.recv().ok().flatten()).as_ref()?;
        if format == self.png_format { Some(png) }
        else if format == windows::Win32::System::Ole::CF_DIB.0 { Some(dib) }
        else { None }
    }
}
impl DynamicFormat {
    fn matches(&self, fmt: &FORMATETC) -> bool {
        self.fmt.cfFormat == fmt.cfFormat && self.fmt.lindex == fmt.lindex
            && (fmt.tymed == 0 || fmt.tymed & self.medium.tymed != 0)
    }
}
impl Drop for DynamicFormat {
    fn drop(&mut self) { unsafe { ReleaseStgMedium(&mut self.medium); } }
}

// ─── FldrDataObject ────────────────────────────────────────────────────────

/// FLDR `IDataObject` for drag-out.
///
/// File paths are kept until a client requests CF_HDROP. Optional image bytes
/// arrive from a blocking worker. COM and HGLOBAL ownership remain on the STA.
///
/// `performed_effect` is an `Arc<AtomicU32>` shared with the call site; after
/// `DoDragDrop` the target will have called `SetData(CFSTR_PERFORMEDDROPEFFECT, …)`
/// which stores the effect here.
// The UI owns the formats, lazy handles and media. Marshal other apartments
// back to its STA. Even there COM can reenter while copying or releasing data.
#[implement(IDataObject, Agile = false)]
pub struct FldrDataObject {
    formats: Vec<FormatEntry>,
    paths: Arc<Vec<PathBuf>>,
    image_bytes: Option<ImageFormats>,
    /// Arbitrary Shell private formats retain their actual storage medium.
    dynamic: std::cell::RefCell<Vec<Rc<DynamicFormat>>>,
    /// Receives the `CFSTR_PERFORMEDDROPEFFECT` written by the drop target.
    pub performed_effect: Arc<AtomicU32>,
    /// The format ID for `CFSTR_PERFORMEDDROPEFFECT` (registered at construction).
    cf_performed: u16,
    /// Clipboard use only: when the paste target reports a performed effect
    /// (e.g. Explorer pasting a cut), forward it to the App's drain loop so the
    /// sources can be trashed / the clipboard invalidated.
    on_performed: Option<(
        flume::Sender<fldr_model::app_state::BgResult>,
        Arc<AtomicU32>,
    )>,
}

impl FldrDataObject {
    /// Create a data object for dragging real filesystem `paths`.
    ///
    /// `allowed` is a bitmask of `DROPEFFECT_COPY | DROPEFFECT_MOVE` etc.
    /// `performed_effect` is written by the target after a drop.
    /// Returns `None` when the CF_HDROP block couldn't be built (allocation
    /// failure) — offering a broken object would fail opaquely in the consumer.
    pub fn new(
        paths: &[PathBuf],
        allowed: DROPEFFECT,
        performed_effect: Arc<AtomicU32>,
    ) -> Option<IDataObject> {
        Self::from_drag_paths(Arc::new(paths.to_vec()), allowed, performed_effect)
    }

    pub(super) fn from_drag_paths(mut paths: Arc<Vec<PathBuf>>, allowed: DROPEFFECT, performed_effect: Arc<AtomicU32>) -> Option<IDataObject> {
        if paths.iter().any(|path| fldr_core::fs::paths::wsl_unc_parts(path).is_some()) {
            let paths = Arc::make_mut(&mut paths);
            *paths = fldr_core::fs::paths::normalize_wsl_unc_paths(std::mem::take(paths));
        }
        Self::with_extras(paths, allowed, performed_effect, None, None)
    }

    /// Like [`Self::new`] but with extra pre-built formats (clipboard image
    /// formats) and a performed-effect notification channel (clipboard cut).
    pub(super) fn with_extras(
        paths: Arc<Vec<PathBuf>>,
        allowed: DROPEFFECT,
        performed_effect: Arc<AtomicU32>,
        image_bytes: Option<ImageFormats>,
        on_performed: Option<(
            flume::Sender<fldr_model::app_state::BgResult>,
            Arc<AtomicU32>,
        )>,
    ) -> Option<IDataObject> {
        if paths.is_empty() { return None; }
        let cf_performed = cf_performed_drop_effect();
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};

        let mut formats = vec![FormatEntry::new_hglobal(CF_HDROP.0, 0)];
        if allowed.contains(DROPEFFECT_LINK) {
            let id = cf_shell_id_list();
            if id != 0 {
                formats.push(FormatEntry::new_hglobal(id, 0));
            }
        }
        // A Move preference overrides the Shell's cross-volume Copy default.
        // Only publish an intent for clipboard Cut/Copy or a restricted source.
        if allowed == DROPEFFECT_COPY || allowed == DROPEFFECT_MOVE {
            let hg = unsafe { build_u32_hglobal(allowed.0) };
            if hg != 0 {
                formats.push(FormatEntry::new_hglobal(cf_preferred_drop_effect(), hg));
            }
        }
        let origin_marker = unsafe { build_u32_hglobal(0) };
        if origin_marker != 0 {
            formats.push(FormatEntry::new_hglobal(cf_fldr_source(), origin_marker));
        }
        if let Some(images) = &image_bytes {
            formats.extend(images.ids().map(|cf| FormatEntry::new_hglobal(cf, 0)));
        }
        Some(
            FldrDataObject {
                formats,
                paths,
                image_bytes,
                dynamic: Default::default(),
                performed_effect,
                cf_performed,
                on_performed,
            }
            .into(),
        )
    }

    /// Find the index of the matching format entry (TYMED and aspect insensitive
    /// for QueryGetData compatibility).
    fn find(&self, pfe: &FORMATETC) -> Option<usize> {
        self.formats.iter().position(|e| {
            e.fmt.cfFormat == pfe.cfFormat
                && (pfe.dwAspect == 0 || e.fmt.dwAspect == pfe.dwAspect)
                && (pfe.lindex == -1 || e.fmt.lindex == pfe.lindex)
        })
    }
}

impl IDataObject_Impl for FldrDataObject_Impl {
    /// Return an independently owned storage medium for the requested format.
    fn GetData(&self, pformatetcin: *const FORMATETC) -> Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(Error::from(E_INVALIDARG));
        }
        let fmt = unsafe { &*pformatetcin };
        // Snapshot the Rust owner only. CopyStgMedium can call AddRef and
        // synchronously replace the very entry being read.
        let entry = {
            let dynamic = self.dynamic.try_borrow().map_err(|_| Error::from(E_UNEXPECTED))?;
            dynamic.iter().find(|entry| entry.matches(fmt)).cloned()
        };
        if let Some(entry) = entry {
            return unsafe { CopyStgMedium(&entry.medium) };
        }
        let entry = self.find(fmt).map(|idx| &self.formats[idx])
            .ok_or_else(|| Error::from(DV_E_FORMATETC))?;
        if fmt.tymed != 0 && fmt.tymed & TYMED_HGLOBAL.0 as u32 == 0 {
            return Err(Error::from(DV_E_FORMATETC));
        }
        if entry.hglobal.get() == 0 {
            let global = if entry.fmt.cfFormat == CF_HDROP.0 {
                unsafe { build_hdrop(&self.paths) }
            } else if entry.fmt.cfFormat == cf_shell_id_list() {
                let bytes = unsafe { shell_id_list(&self.paths) }
                    .ok_or_else(|| Error::from(DV_E_FORMATETC))?;
                unsafe { build_bytes_hglobal(&bytes) }
            } else {
                let bytes = self.image_bytes.as_ref().and_then(|images| images.bytes(entry.fmt.cfFormat))
                    .ok_or_else(|| Error::from(DV_E_FORMATETC))?;
                unsafe { build_bytes_hglobal(bytes) }
            };
            if global == 0 { return Err(Error::from(E_OUTOFMEMORY)); }
            // A nested Shell ID-list request may have populated the cache.
            if entry.hglobal.get() == 0 {
                entry.hglobal.set(global);
            } else {
                unsafe { let _ = GlobalFree(Some(HGLOBAL(global as *mut _))); }
            }
        }
        let hg = entry.hglobal.get();
        if hg == 0 {
            return Err(Error::from(E_INVALIDARG));
        }
        let cloned = unsafe { clone_hglobal(hg) };
        if cloned == 0 {
            return Err(Error::from(E_OUTOFMEMORY));
        }
        let mut med: STGMEDIUM = unsafe { std::mem::zeroed() };
        med.tymed = TYMED_HGLOBAL.0 as u32;
        med.u.hGlobal = HGLOBAL(cloned as *mut _);
        med.pUnkForRelease = std::mem::ManuallyDrop::new(None);
        Ok(med)
    }

    fn GetDataHere(&self, _pformatetcin: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> Result<()> {
        Err(Error::from(DATA_E_FORMATETC))
    }

    fn QueryGetData(&self, pformatetcin: *const FORMATETC) -> HRESULT {
        if pformatetcin.is_null() {
            return E_INVALIDARG;
        }
        let fmt = unsafe { &*pformatetcin };
        if self.find(fmt).is_some() { return HRESULT(0); }
        let Ok(dynamic) = self.dynamic.try_borrow() else { return E_UNEXPECTED };
        if dynamic.iter().any(|entry| entry.matches(fmt)) { HRESULT(0) } else { DV_E_FORMATETC }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatetcin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            unsafe { (*pformatetcout).ptd = std::ptr::null_mut() };
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        pformatetcin: *const FORMATETC,
        pmedium: *const STGMEDIUM,
        frelease: BOOL,
    ) -> Result<()> {
        if pformatetcin.is_null() || pmedium.is_null() {
            return Err(Error::from(E_INVALIDARG));
        }
        let fmt = unsafe { &*pformatetcin };
        // Capture CFSTR_PERFORMEDDROPEFFECT so the caller can read it.
        if fmt.cfFormat == self.cf_performed {
            let med = unsafe { &*pmedium };
            if med.tymed == TYMED_HGLOBAL.0 as u32 && unsafe { GlobalSize(med.u.hGlobal) } >= std::mem::size_of::<u32>() {
                unsafe {
                    let ptr = GlobalLock(med.u.hGlobal) as *const u32;
                    if !ptr.is_null() {
                        let val = ptr.read();
                        self.performed_effect.store(val, Ordering::Relaxed);
                        let _ = GlobalUnlock(med.u.hGlobal);
                        // Clipboard paste: tell the App what the paste target
                        // did with our cut/copy (move ⇒ trash sources).
                        if let Some((tx, sequence)) = &self.on_performed {
                            let _ = tx.send(fldr_model::app_state::BgResult::ClipboardPerformed {
                                effect: val,
                                sequence: sequence.load(Ordering::Acquire),
                                paths: self.paths.as_ref().clone(),
                            });
                        }
                    }
                }
            }
            if frelease.as_bool() {
                unsafe {
                    ReleaseStgMedium(pmedium.cast_mut());
                }
            }
            return Ok(());
        }
        let medium = unsafe { &*pmedium };
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let size = unsafe { GlobalSize(medium.u.hGlobal) };
            if size == 0 || size > 16 * 1024 * 1024 { return Err(Error::from(E_INVALIDARG)); }
        }
        // No live Ref/RefMut during COM calls, including destruction of a
        // displaced medium. Copy first, then recheck the slot and capacity:
        // a nested SetData may have changed either during CopyStgMedium.
        let mut descriptor = *fmt;
        descriptor.ptd = std::ptr::null_mut();
        let copy = unsafe { CopyStgMedium(medium) }?;
        descriptor.tymed = copy.tymed;
        let entry = Rc::new(DynamicFormat { fmt: descriptor, medium: copy });
        let displaced = {
            let mut dynamic = self.dynamic.try_borrow_mut().map_err(|_| Error::from(E_UNEXPECTED))?;
            if let Some(slot) = dynamic.iter_mut().find(|old|
                old.fmt.cfFormat == descriptor.cfFormat && old.fmt.lindex == descriptor.lindex
            ) {
                Some(std::mem::replace(slot, entry))
            } else {
                if dynamic.len() >= 64 { return Err(Error::from(E_OUTOFMEMORY)); }
                dynamic.push(entry);
                None
            }
        };
        drop(displaced);
        if frelease.as_bool() { unsafe { ReleaseStgMedium(pmedium.cast_mut()); } }
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(Error::from(OLE_S_USEREG));
        }
        let mut formats: Vec<FORMATETC> = self.formats.iter().map(|e| e.fmt).collect();
        {
            let dynamic = self.dynamic.try_borrow().map_err(|_| Error::from(E_UNEXPECTED))?;
            formats.extend(dynamic.iter().map(|entry| entry.fmt));
        }
        Ok(FldrEnumFormatEtc {
            formats,
            index: std::cell::Cell::new(0),
        }
        .into())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<'_, IAdviseSink>,
    ) -> Result<u32> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> Result<()> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    #[test]
    fn dynamic_stream_survives_caller_release_and_replacement() {
        use windows::Win32::System::Com::{TYMED_ISTREAM, STATSTG, STATFLAG_NONAME};
        use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
        unsafe {
            let object = FldrDataObject::new(&[PathBuf::from(r"C:\fixture.txt")],
                windows::Win32::System::Ole::DROPEFFECT_COPY, Arc::new(AtomicU32::new(0))).unwrap();
            let id = windows::Win32::System::DataExchange::RegisterClipboardFormatW(
                windows::core::w!("FileOPStreamOwnershipTest")) as u16;
            let format = FORMATETC { cfFormat: id, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0,
                lindex: -1, tymed: TYMED_ISTREAM.0 as u32 };
            for release in [false, true] {
                let stream = CreateStreamOnHGlobal(HGLOBAL(build_u32_hglobal(42) as *mut _), true).unwrap();
                let mut medium: STGMEDIUM = std::mem::zeroed();
                medium.tymed = TYMED_ISTREAM.0 as u32;
                medium.u.pstm = std::mem::ManuallyDrop::new(Some(stream));
                object.SetData(&format, &medium, release).unwrap();
                if !release { ReleaseStgMedium(&mut medium); }
                object.QueryGetData(&format).ok().unwrap();
                let mut returned = object.GetData(&format).unwrap();
                assert_eq!(returned.tymed, TYMED_ISTREAM.0 as u32);
                let mut stat = STATSTG::default();
                returned.u.pstm.as_ref().unwrap().Stat(&mut stat, STATFLAG_NONAME).unwrap();
                assert_eq!(stat.cbSize, 4);
                ReleaseStgMedium(&mut returned);
            }
        }
    }
    #[test]
    fn dynamic_hglobal_is_cloned_replaced_enumerated_and_released() {
        unsafe {
            let object = FldrDataObject::new(&[PathBuf::from(r"C:\fixture.txt")],
                windows::Win32::System::Ole::DROPEFFECT_COPY, Arc::new(AtomicU32::new(0))).unwrap();
            let id = windows::Win32::System::DataExchange::RegisterClipboardFormatW(
                windows::core::w!("FldrDynamicOwnershipTest")) as u16;
            let format = FORMATETC { cfFormat: id, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0,
                lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            for (value, release) in [(42u32, false), (97u32, true)] {
                let original = build_u32_hglobal(value);
                let mut medium: STGMEDIUM = std::mem::zeroed();
                medium.tymed = TYMED_HGLOBAL.0 as u32;
                medium.u.hGlobal = HGLOBAL(original as *mut _);
                object.SetData(&format, &medium, release).unwrap();
                if !release { ReleaseStgMedium(&mut medium); }
                object.QueryGetData(&format).ok().unwrap();
                let mut copied = object.GetData(&format).unwrap();
                let pointer = GlobalLock(copied.u.hGlobal) as *const u32;
                assert!(!pointer.is_null());
                assert_eq!(pointer.read(), value);
                let _ = GlobalUnlock(copied.u.hGlobal);
                ReleaseStgMedium(&mut copied);
            }
            let formats = object.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap();
            let mut found = false;
            loop {
                let mut item: FORMATETC = std::mem::zeroed();
                let mut fetched = 0;
                if formats.Next(std::slice::from_mut(&mut item), Some(&mut fetched)).is_err() || fetched == 0 { break; }
                found |= item.cfFormat == id;
            }
            assert!(found);
        }
    }
}

// ─── FldrEnumFormatEtc ─────────────────────────────────────────────────────

/// Minimal `IEnumFORMATETC` over a snapshot of the data object's format list.
#[implement(IEnumFORMATETC, Agile = false)]
struct FldrEnumFormatEtc {
    formats: Vec<FORMATETC>,
    index: std::cell::Cell<usize>,
}

impl IEnumFORMATETC_Impl for FldrEnumFormatEtc_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if rgelt.is_null() {
            return E_POINTER;
        }
        let current = self.index.get();
        let remaining = self.formats.len().saturating_sub(current);
        let to_copy = (celt as usize).min(remaining);
        for i in 0..to_copy {
            unsafe { rgelt.add(i).write(self.formats[current + i]) };
        }
        self.index.set(current + to_copy);
        if !pceltfetched.is_null() {
            unsafe { pceltfetched.write(to_copy as u32) };
        }
        if to_copy == celt as usize {
            HRESULT(0) // S_OK
        } else {
            S_FALSE
        }
    }

    fn Skip(&self, celt: u32) -> Result<()> {
        let new_idx = (self.index.get() + celt as usize).min(self.formats.len());
        self.index.set(new_idx);
        Ok(())
    }

    fn Reset(&self) -> Result<()> {
        self.index.set(0);
        Ok(())
    }

    fn Clone(&self) -> Result<IEnumFORMATETC> {
        Ok(FldrEnumFormatEtc {
            formats: self.formats.clone(),
            index: std::cell::Cell::new(self.index.get()),
        }
        .into())
    }
}

// ─── HRESULT constants not in windows-rs (or inconvenient to import) ────────

// DV_E_FORMATETC — the requested format is not available.
const DV_E_FORMATETC: HRESULT = HRESULT(0x8004_0064_u32 as i32);
// DATA_E_FORMATETC — same value, alternate name.
const DATA_E_FORMATETC: HRESULT = DV_E_FORMATETC;
// DATA_S_SAMEFORMATETC — GetCanonicalFormatEtc: caller should use original.
const DATA_S_SAMEFORMATETC: HRESULT = HRESULT(0x0004_0130_u32 as i32);
// OLE_S_USEREG — use the registry for this operation.
const OLE_S_USEREG: HRESULT = HRESULT(0x0004_0000_u32 as i32);
// OLE_E_ADVISENOTSUPPORTED
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x8004_0003_u32 as i32);

#[cfg(test)]
#[path = "callback_tests.rs"]
mod callback_tests;
