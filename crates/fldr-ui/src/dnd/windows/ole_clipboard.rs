//! System-clipboard interop via OLE, reusing the drag-and-drop `FldrDataObject`.
//!
//! Copy/Cut publish `CF_HDROP` + `CFSTR_PREFERREDDROPEFFECT` (+ "PNG"/`CF_DIB`
//! for a single image) with `OleSetClipboard`, so Explorer and other apps can
//! paste FLDR files. Paste reads the same formats back with `OleGetClipboard`.
//!
//! Cut semantics follow the shell protocol: when another app pastes our cut it
//! writes `Performed DropEffect` via `SetData` — the data object forwards that
//! to the App ([`BgResult::ClipboardPerformed`]) which removes the sources
//! (unoptimized move) or just invalidates the clipboard (optimized move).
#![allow(unsafe_code)]
// reason: OLE clipboard and HGLOBAL access are inherently unsafe Win32 calls.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use fldr_model::app_state::BgResult;
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    OleFlushClipboard, OleGetClipboard, OleSetClipboard, DROPEFFECT_COPY, DROPEFFECT_MOVE,
};

use super::clipboard_formats::{cf_performed_drop_effect, cf_preferred_drop_effect};
use super::data_object::{FldrDataObject, ImageFormats};
use super::drop_target::read_cf_hdrop;

/// Don't decode images above this size for the PNG/DIB clipboard extras —
/// `set_clipboard_files` runs on the UI thread.
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

const fn fmt_u32(cf: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

pub(super) unsafe fn read_u32_format(obj: &IDataObject, cf: u16) -> Option<u32> {
    use windows::Win32::System::Ole::ReleaseStgMedium;
    let fmt = fmt_u32(cf);
    let mut medium = obj.GetData(std::ptr::from_ref(&fmt)).ok()?;
    if medium.tymed != TYMED_HGLOBAL.0 as u32
        || medium.u.hGlobal.is_invalid()
        || GlobalSize(medium.u.hGlobal) < std::mem::size_of::<u32>()
    {
        ReleaseStgMedium(&mut medium);
        return None;
    }
    let ptr = GlobalLock(medium.u.hGlobal) as *const u32;
    let val = if ptr.is_null() {
        None
    } else {
        Some(ptr.read())
    };
    if !ptr.is_null() {
        let _ = GlobalUnlock(medium.u.hGlobal);
    }
    ReleaseStgMedium(std::ptr::from_mut(&mut medium));
    val
}

// ─── image extras ────────────────────────────────────────────────────────────

fn is_image_ext(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        matches!(
            e.to_string_lossy().to_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tiff" | "ico"
        )
    })
}

/// "PNG" registered clipboard format (used by browsers, Discord, GIMP…).
fn cf_png() -> u16 {
    use std::sync::OnceLock;
    use windows::core::w;
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    static ID: OnceLock<u16> = OnceLock::new();
    *ID.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) as u16 })
}

/// Build a packed 32-bpp `CF_DIB` (BITMAPINFOHEADER + bottom-up BGRA rows).
fn build_dib(img: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = (img.width() as i32, img.height() as i32);
    let mut out = Vec::with_capacity(40 + (w * h * 4) as usize);
    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&w.to_le_bytes()); // biWidth
    out.extend_from_slice(&h.to_le_bytes()); // biHeight (positive = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&[0u8; 16]); // x/y ppm, clr used/important
                                       // Bottom-up BGRA pixel rows.
    for row in img.rows().rev() {
        for px in row {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    out
}

/// PNG + DIB clipboard entries for a single image file, when cheap enough.
fn image_format_bytes(path: &Path) -> Option<(Vec<u8>, Vec<u8>)> {
    if fldr_core::fs::preview::is_cloud_placeholder(path)
        || !path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() <= MAX_IMAGE_BYTES)
    {
        return None;
    }
    #[allow(clippy::disallowed_methods)]
    // Called only on the blocking worker for a single eligible image.
    let bytes = std::fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?;
    let rgba = img.to_rgba8();
    let png_bytes = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        bytes
    } else {
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).ok()?;
        buf.into_inner()
    };
    Some((png_bytes, build_dib(&rgba)))
}

thread_local! {
    static PUBLISHED: std::cell::RefCell<Option<(u32, bool, std::sync::Weak<Vec<PathBuf>>)>> = const { std::cell::RefCell::new(None) };
}

// ─── public API ──────────────────────────────────────────────────────────────

/// Publish `paths` to the system clipboard as a copy (`cut = false`) or cut.
/// `tx` receives [`BgResult::ClipboardPerformed`] when a paste target reports
/// what it did with the data.
pub fn set_clipboard_files(
    paths: Arc<Vec<PathBuf>>,
    cut: bool,
    tx: flume::Sender<BgResult>,
    rt: &tokio::runtime::Handle,
) -> Result<u32, String> {
    let effect = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY
    };
    let images = match paths.as_slice() {
        [path] if !cut && is_image_ext(path) => {
            let path = path.clone();
            let (tx, reply) = flume::bounded(1);
            rt.spawn_blocking(move || { let _ = tx.send(image_format_bytes(&path)); });
            Some(ImageFormats::new(cf_png(), reply))
        }
        _ => None,
    };
    let generation = Arc::new(AtomicU32::new(0));
    let obj = FldrDataObject::with_extras(
        paths.clone(),
        effect,
        Arc::new(AtomicU32::new(0)),
        images,
        cut.then(|| (tx, generation.clone())),
    )
    .ok_or_else(|| "no se pudo preparar el contenido".to_string())?;
    unsafe { OleSetClipboard(&obj) }.map_err(|e| e.message())?;
    let sequence = published_sequence(&obj)
        .ok_or_else(|| rust_i18n::t!("clipboard_unavailable").into_owned())?;
    generation.store(sequence, std::sync::atomic::Ordering::Release);
    PUBLISHED.with(|published| *published.borrow_mut() = Some((sequence, cut, Arc::downgrade(&paths))));
    Ok(sequence)
}

// OleSetClipboard may dispatch callbacks before returning. A new owner
// must never inherit our cached paths or the authority to consume a cut.
fn published_sequence(object: &IDataObject) -> Option<u32> {
    use windows::core::{Interface, HRESULT};
    // The projected Result<()> erases S_FALSE, which means "different object".
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleIsCurrentClipboard(object: *mut std::ffi::c_void) -> HRESULT;
    }
    let before = sequence();
    (before != 0 && unsafe { OleIsCurrentClipboard(object.as_raw()) } == HRESULT(0)
        && sequence() == before).then_some(before)
}

pub struct ClipboardContents {
    pub paths: Vec<PathBuf>,
    /// The source prefers a move (it was a cut).
    pub preferred_move: bool,
}

/// Read file paths (`CF_HDROP`) from the system clipboard, if any.
pub fn get_clipboard_files() -> Option<ClipboardContents> {
    read_clipboard_files(false)
}

pub(super) fn cut_clipboard_paths(sequence: u32) -> Arc<Vec<PathBuf>> {
    let owned = PUBLISHED.with(|published| {
        let mut remembered = published.borrow_mut();
        match remembered.as_ref() {
            Some((saved, cut, paths)) if *saved == sequence =>
                if *cut { paths.upgrade() } else { Some(Arc::default()) },
            _ => { *remembered = None; None }
        }
    });
    owned.unwrap_or_else(|| Arc::new(read_clipboard_files(true).map(|contents| contents.paths).unwrap_or_default()))
}

fn read_clipboard_files(only_cut: bool) -> Option<ClipboardContents> {
    let obj = unsafe { OleGetClipboard() }.ok()?;
    let preferred = unsafe { read_u32_format(&obj, cf_preferred_drop_effect()) };
    let preferred_move = preferred.unwrap_or(0) & DROPEFFECT_MOVE.0 != 0;
    if only_cut && !preferred_move { return None; }
    read_paths(&obj, preferred_move)
}

fn read_paths(data: &IDataObject, preferred_move: bool) -> Option<ClipboardContents> {
    let paths = unsafe { read_cf_hdrop(data) };
    (!paths.is_empty()).then_some(ClipboardContents { paths, preferred_move })
}

/// After successfully pasting files cut in another app: report
/// `Performed DropEffect = MOVE` back to the source data object so it clears
/// its cut state (e.g. Explorer un-ghosts and stops offering the cut).
pub fn acknowledge_external_cut(expected: u32) {
    unsafe {
        if expected == 0 || sequence() != expected { return; }
        let Ok(obj) = OleGetClipboard() else { return };
        if sequence() != expected { return; }
        let hg = super::data_object::build_u32_hglobal(DROPEFFECT_MOVE.0);
        if hg == 0 {
            return;
        }
        let mut medium: windows::Win32::System::Com::STGMEDIUM = std::mem::zeroed();
        medium.tymed = TYMED_HGLOBAL.0 as u32;
        medium.u.hGlobal = windows::Win32::Foundation::HGLOBAL(hg as *mut _);
        medium.pUnkForRelease = std::mem::ManuallyDrop::new(None);
        let fmt = fmt_u32(cf_performed_drop_effect());
        // Keep ownership local even if a foreign object rejects SetData.
        let _ = obj.SetData(&fmt, &medium, false);
        windows::Win32::System::Ole::ReleaseStgMedium(&mut medium);
        // SetData can pump messages or publish a replacement itself.
        clear_if_current(expected);
    }
}

/// Compare on the UI/OLE thread before consuming a completed paste. A new cut
/// or copy during a transfer belongs to the user and must remain untouched.
pub(crate) fn sequence() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

pub(crate) fn clear_if_current(expected: u32) {
    if expected != 0 && sequence() == expected { clear(); }
}

/// Empty the system clipboard (after our own cut has been consumed).
pub fn clear() {
    unsafe {
        let _ = OleSetClipboard(None);
    }
}

/// Make the clipboard contents outlive the app (called on shutdown).
pub fn flush() {
    unsafe {
        let _ = OleFlushClipboard();
    }
}

/// Format presence only: never materialize another process's OLE data in render.
pub(crate) fn has_file_format() -> bool {
    unsafe { windows::Win32::System::DataExchange::IsClipboardFormatAvailable(
        windows::Win32::System::Ole::CF_HDROP.0 as u32).is_ok() }
}

fn available(format: u16) -> bool {
    format != 0 && unsafe {
        windows::Win32::System::DataExchange::IsClipboardFormatAvailable(format.into()).is_ok()
    }
}

pub(crate) fn offers_files() -> bool {
    has_file_format() || available(super::clipboard_formats::cf_shell_id_list())
        || available(super::clipboard_formats::cf_file_descriptor_w())
}

// Explorer may advertise descriptors alongside real paths. Keep path transfers
// on the normal route, including conflict handling and external copy managers.
pub(crate) fn virtual_files_only() -> bool {
    use_virtual_files(has_file_format(), available)
}

fn use_virtual_files(has_paths: bool, offers: impl FnOnce(u16) -> bool) -> bool {
    !has_paths && offers(super::clipboard_formats::cf_file_descriptor_w())
}

pub(crate) enum FilePaste {
    Paths(ClipboardContents),
    VirtualCopy,
}

/// Some providers advertise CF_HDROP but cannot render a path list. Decide
/// before submitting any transfer, while the same OLE object is still in hand.
pub(crate) fn files_for_paste() -> Option<FilePaste> {
    let data = unsafe { OleGetClipboard() }.ok()?;
    file_offer(&data, available)
}

fn file_offer(data: &IDataObject, offers: impl FnOnce(u16) -> bool) -> Option<FilePaste> {
    let preferred = unsafe { read_u32_format(data, cf_preferred_drop_effect()) };
    let preferred_move = preferred.unwrap_or(0) & DROPEFFECT_MOVE.0 != 0;
    if let Some(files) = read_paths(data, preferred_move) {
        return Some(FilePaste::Paths(files));
    }
    let descriptor = super::clipboard_formats::cf_file_descriptor_w();
    if !offers(descriptor) || !allows_virtual_copy(data, preferred) {
        return None;
    }
    // Probe the descriptor format only. The destination Shell handler owns
    // all stream reads, including delayed rendering and directory entries.
    (unsafe { data.QueryGetData(&fmt_u32(descriptor)) } == windows::Win32::Foundation::S_OK)
        .then_some(FilePaste::VirtualCopy)
}

fn allows_virtual_copy(data: &IDataObject, preferred: Option<u32>) -> bool {
    match preferred {
        Some(effect) => effect & DROPEFFECT_COPY.0 != 0,
        // A missing preference allows a copy. An advertised preference that
        // failed to render could be a cut and must not be silently downgraded.
        None => unsafe {
            data.QueryGetData(&fmt_u32(cf_preferred_drop_effect())) != windows::Win32::Foundation::S_OK
        },
    }
}

#[test]
fn rc2_virtual_paste_routing() {
    let descriptor = super::clipboard_formats::cf_file_descriptor_w();
    assert_ne!(descriptor, 0);
    assert!(use_virtual_files(false, |id| id == descriptor));
    assert!(!use_virtual_files(true, |_| panic!("path paste must take priority")));
    assert!(!use_virtual_files(false, |_| false));
}

#[test]
fn mixed_paste_prefers_rendered_paths_and_preserves_cut() {
    let path = PathBuf::from(r"C:\Clipboard fixture\Žluťoučký (2).txt");
    for effect in [DROPEFFECT_COPY, DROPEFFECT_MOVE] {
        let data = FldrDataObject::new(std::slice::from_ref(&path), effect, Arc::default()).unwrap();
        let Some(FilePaste::Paths(files)) = file_offer(&data, |_| panic!("already have real paths")) else {
            panic!("expected the path transfer pipeline");
        };
        assert_eq!(files.paths, std::slice::from_ref(&path));
        assert_eq!(files.preferred_move, effect == DROPEFFECT_MOVE);
    }
}

#[test]
fn mixed_paste_requires_a_descriptor_and_copy_permission_when_hdrop_is_empty() {
    use windows::Win32::{Foundation::HGLOBAL, System::Com::STGMEDIUM, UI::Shell::FILEDESCRIPTORW};
    let descriptor = super::clipboard_formats::cf_file_descriptor_w();
    let offers = |id| id == descriptor;
    // An empty DROPFILES list and a descriptor for one empty file. Exercise
    // real IDataObject format negotiation without touching the user clipboard.
    let mut bytes = vec![0u8; 4 + std::mem::size_of::<FILEDESCRIPTORW>()];
    bytes[..4].copy_from_slice(&1u32.to_le_bytes());
    let start = 4 + std::mem::offset_of!(FILEDESCRIPTORW, cFileName);
    for (slot, unit) in bytes[start..].chunks_exact_mut(2).zip("virtual.txt".encode_utf16()) {
        slot.copy_from_slice(&unit.to_le_bytes());
    }
    for effect in [DROPEFFECT_COPY, DROPEFFECT_MOVE] {
        let data = FldrDataObject::new(&[PathBuf::new()], effect, Arc::default()).unwrap();
        assert!(file_offer(&data, offers).is_none(), "missing descriptor on the OLE object");
        unsafe {
            let mut medium: STGMEDIUM = std::mem::zeroed();
            medium.tymed = TYMED_HGLOBAL.0 as u32;
            medium.u.hGlobal = HGLOBAL(super::data_object::build_bytes_hglobal(&bytes) as *mut _);
            data.SetData(&fmt_u32(descriptor), &medium, true).unwrap();
        }
        assert!(file_offer(&data, |_| false).is_none(), "offer was withdrawn");
        assert_eq!(matches!(file_offer(&data, offers), Some(FilePaste::VirtualCopy)),
            effect == DROPEFFECT_COPY);
        assert!(!allows_virtual_copy(&data, None), "advertised effect failed to render");
    }
}

pub(crate) fn paste_virtual_files(dest: &Path, expected: u32) -> windows::core::Result<()> {
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    struct Sta;
    impl Drop for Sta {
        fn drop(&mut self) { unsafe { OleUninitialize() } }
    }
    unsafe { OleInitialize(None)?; }
    let _sta = Sta;
    let data = unsafe { OleGetClipboard()? };
    drop_virtual_files(dest, expected, &data)
}

fn drop_virtual_files(dest: &Path, expected: u32, data: &IDataObject) -> windows::core::Result<()> {
    use windows::core::{Error, HSTRING};
    use windows::Win32::{
        Foundation::{DV_E_FORMATETC, POINTL},
        System::{Ole::IDropTarget, SystemServices::{MK_CONTROL, MK_LBUTTON}},
        UI::Shell::{BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName},
    };
    // A mixed offer already failed path extraction before reaching this STA.
    // Recheck its generation and descriptors without requesting CF_HDROP again.
    let current = || expected != 0 && sequence() == expected
        && available(super::clipboard_formats::cf_file_descriptor_w());
    if !current() { return Err(Error::from(DV_E_FORMATETC)); }
    unsafe {
        let preferred = read_u32_format(data, cf_preferred_drop_effect());
        if !allows_virtual_copy(data, preferred) { return Err(Error::from(DV_E_FORMATETC)); }
        let folder: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(dest.as_os_str()), None)?;
        let target: IDropTarget = folder.BindToHandler(None, &BHID_SFUIObject)?;
        let mut effect = DROPEFFECT_COPY;
        let point = POINTL::default();
        target.DragEnter(data, MK_LBUTTON | MK_CONTROL, point, &mut effect)?;
        if !effect.contains(DROPEFFECT_COPY) || !current() {
            let _ = target.DragLeave();
            return Err(Error::from(DV_E_FORMATETC));
        }
        // The Shell owns indexed FileContents streams, names and conflicts.
        // Never retry a Drop or acknowledge a move on the source.
        effect = DROPEFFECT_COPY;
        target.Drop(data, MK_CONTROL, point, &mut effect)?;
        if !effect.contains(DROPEFFECT_COPY) { return Err(Error::from(DV_E_FORMATETC)); }
        Ok(())
    }
}

pub(crate) fn offers_image() -> bool {
    use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_DIBV5};
    [cf_png(), CF_DIBV5.0, CF_DIB.0, CF_BITMAP.0].into_iter().any(available)
}

pub(crate) fn offers_content() -> bool {
    offers_image() || available(windows::Win32::System::Ole::CF_UNICODETEXT.0)
}
