//! `IDropTarget` implementation — FLDR drop target.
//!
//! Replaces gpui's built-in `WindowsDragDropHandler` (which only reads `CF_HDROP`
//! and hardcodes `DROPEFFECT_COPY`). This implementation:
//!
//! - Reads `CF_HDROP` (Explorer / real files)
//! - Reads `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS` (WinRAR / virtual)
//! - Detects intra-FLDR drags via the `AtlasInternalSource` private format
//! - Sets `*pdwEffect` correctly (move vs copy via `DropZones` + key modifiers)
//! - Dispatches `Action` items through the shared queue back to the gpui `App`
//!
//! # Registration
//! `setup_dnd()` in the parent module calls `RevokeDragDrop` (removes gpui's
//! original target) and `RegisterDragDrop` with one `FldrDropTarget` per window.
#![allow(unsafe_code)]
// reason: COM vtable, IDropTargetHelper and raw Win32 calls are inherently unsafe.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use windows::core::{implement, Result};
use windows::Win32::Foundation::{HWND, POINT, POINTL};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop, DROPEFFECT,
    DROPEFFECT_COPY, DROPEFFECT_NONE, MK_ALT,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{CLSID_DragDropHelper, IDropTargetHelper};

use super::clipboard_formats::{cf_fldr_source, cf_file_contents, cf_file_descriptor_w};
use crate::dnd::DropZones;
use crate::ui::drag_hover::DragHoverDropCommand;

fn portable_drop_effect(
    path: &fldr_model::location::PortablePath,
    paths: &[PathBuf],
    allowed: DROPEFFECT,
    keys: MODIFIERKEYS_FLAGS,
) -> DROPEFFECT {
    if allowed.contains(DROPEFFECT_COPY) && keys.0 & MK_ALT == 0
        && crate::ui::drag_hover::portable_upload_allowed(path, paths, keys.contains(MK_SHIFT))
    {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}

// ─── Payload sent to the App ─────────────────────────────────────────────────

/// Resolved drop payload. Built inside the COM vtable, dispatched to App.
/// The move-vs-copy decision is made later in `drain_dnd_queue` (by volume),
/// including the modifier keys at the moment of release.
#[derive(Debug)]
pub struct DropPayload {
    pub paths: Vec<PathBuf>,
    /// True when the drag originated from FLDR itself (intra-FLDR move).
    pub from_self: bool,
    pub ctrl: bool,
    pub shift: bool,
    /// Window-space drop position (scaled, logical pixels).
    pub x: f32,
    pub y: f32,
}

// ─── Free helper functions (accessible from both impl blocks) ────────────────

/// Extract real filesystem paths from `CF_HDROP` data.
pub(super) unsafe fn read_cf_hdrop(data_obj: &IDataObject) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};
    let fmt = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let Ok(mut medium) = data_obj.GetData(&fmt) else {
        return Vec::new();
    };
    if medium.tymed != TYMED_HGLOBAL.0 as u32 || medium.u.hGlobal.is_invalid() {
        ReleaseStgMedium(&mut medium);
        return Vec::new();
    }
    let handle = medium.u.hGlobal;
    let size = GlobalSize(handle);
    let raw = GlobalLock(handle).cast::<u8>();
    if raw.is_null() || size < std::mem::size_of::<DROPFILES>() || size > isize::MAX as usize {
        if !raw.is_null() { let _ = GlobalUnlock(handle); }
        ReleaseStgMedium(&mut medium);
        return Vec::new();
    }
    let header = raw.cast::<DROPFILES>().read_unaligned();
    if header.fWide.as_bool() {
        // CF_HDROP is a NUL-delimited list. Asking DragQueryFileW for
        // every index repeatedly seeks through this same list.
        let bytes = std::slice::from_raw_parts(raw, size);
        let paths = decode_wide_drop_paths(bytes, header.pFiles as usize);
        let _ = GlobalUnlock(handle);
        ReleaseStgMedium(&mut medium);
        return paths;
    }
    let _ = GlobalUnlock(handle);
    let hdrop = HDROP(handle.0);
    let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        let length = DragQueryFileW(hdrop, i, None);
        if length == 0 {
            paths.clear();
            break;
        }
        let mut buf = vec![0u16; length as usize + 1];
        if DragQueryFileW(hdrop, i, Some(&mut buf)) != length {
            paths.clear();
            break;
        }
        paths.push(fldr_core::fs::paths::normalize_wsl_unc_path(
            PathBuf::from(std::ffi::OsString::from_wide(&buf[..length as usize])),
        ));
    }
    ReleaseStgMedium(&mut medium);
    paths
}

fn decode_wide_drop_paths(bytes: &[u8], offset: usize) -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::UI::Shell::DROPFILES;
    if offset < std::mem::size_of::<DROPFILES>() || offset % 2 != 0 { return Vec::new(); }
    let Some(payload) = bytes.get(offset..) else { return Vec::new(); };
    let mut paths = Vec::new();
    let mut path = Vec::new();
    for unit in payload.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])) {
        if unit != 0 {
            path.push(unit);
        } else if path.is_empty() {
            return paths;
        } else {
            paths.push(fldr_core::fs::paths::normalize_wsl_unc_path(
                PathBuf::from(std::ffi::OsString::from_wide(&path)),
            ));
            path.clear();
        }
    }
    Vec::new()
}

#[cfg(test)]
#[test]
fn wide_hdrop_keeps_the_full_selection_and_rejects_truncation() {
    use windows::Win32::UI::Shell::DROPFILES;
    let offset = std::mem::size_of::<DROPFILES>();
    let mut frame = vec![0; offset];
    let paths: Vec<_> = (0..20_000).map(|i| format!(r"C:\fixture\élément-{i}.txt")).collect();
    for path in &paths {
        frame.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    frame.extend([0, 0]);
    let result = decode_wide_drop_paths(&frame, offset);
    assert_eq!(result.len(), paths.len());
    assert_eq!(result.last(), paths.last().map(|path| PathBuf::from(path.as_str())).as_ref());
    frame.truncate(frame.len() - 2);
    assert!(decode_wide_drop_paths(&frame, offset).is_empty());
}

/// Check if the data object carries the FLDR-internal private format
/// (signalling an intra-FLDR drag).
pub(super) unsafe fn is_fldr_source(data_obj: &IDataObject) -> bool {
    let fmt = FORMATETC {
        cfFormat: cf_fldr_source(),
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    // Some Shell implementations answer S_FALSE or advertise data they
    // cannot supply. Verify the actual DWORD published by FldrDataObject.
    fmt.cfFormat != 0 && data_obj.QueryGetData(&fmt) == windows::Win32::Foundation::S_OK
        && super::ole_clipboard::read_u32_format(data_obj, fmt.cfFormat) == Some(0)
}

/// Extract virtual-file paths from `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS`.
///
/// Keep descriptor hierarchy and original stream indices in a fresh staging directory.
/// Returns real paths to the extracted temporaries.
pub(super) unsafe fn read_virtual_files(data_obj: &IDataObject) -> Vec<PathBuf> {
    use windows::Win32::System::Com::{STGMEDIUM, TYMED_ISTREAM};
    use windows::Win32::UI::Shell::FILEDESCRIPTORW;
    struct Medium(STGMEDIUM);
    impl Drop for Medium {
        fn drop(&mut self) {
            unsafe {
                ReleaseStgMedium(&mut self.0);
            }
        }
    }
    let request = |cf, index, tymed| {
        data_obj
            .GetData(&FORMATETC {
                cfFormat: cf,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: index,
                tymed,
            })
            .ok()
            .map(Medium)
    };
    let Some(descriptors) = request(cf_file_descriptor_w(), -1, TYMED_HGLOBAL.0 as u32) else {
        return vec![];
    };
    if descriptors.0.tymed != TYMED_HGLOBAL.0 as u32 {
        return vec![];
    }
    let handle = descriptors.0.u.hGlobal;
    let bytes = GlobalSize(handle);
    if bytes < 4 {
        return vec![];
    }
    let ptr = GlobalLock(handle).cast::<u8>();
    if ptr.is_null() {
        return vec![];
    }
    let count = ptr.cast::<u32>().read_unaligned() as usize;
    let mut items = vec![];
    if count <= (bytes - 4) / std::mem::size_of::<FILEDESCRIPTORW>() && count <= 65536 {
        for i in 0..count {
            let d = ptr.add(4).cast::<FILEDESCRIPTORW>().add(i).read_unaligned();
            let chars = d.cFileName;
            let Some(end) = chars.iter().position(|&c| c == 0) else {
                break;
            };
            let Ok(name) = String::from_utf16(&chars[..end]) else {
                break;
            };
            if !valid_relative_name(&name) {
                break;
            }
            let folder = d.dwFlags & 4 != 0 && d.dwFileAttributes & 16 != 0;
            let len = (d.dwFlags & 64 != 0)
                .then_some((u64::from(d.nFileSizeHigh) << 32) | u64::from(d.nFileSizeLow));
            items.push((PathBuf::from(name), folder, len));
        }
    }
    let _ = GlobalUnlock(handle);
    drop(descriptors);
    if items.len() != count || count == 0 {
        return vec![];
    }
    // Build the hierarchy before returning any roots. A failed child cancels
    // the entire drop, and the outer transfer never sees a partial selection.
    let Ok(staging) = tempfile::Builder::new().prefix("fldr-dnd-").tempdir() else {
        return vec![];
    };
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, (name, folder, len)) in items.into_iter().enumerate() {
        let dst = staging.path().join(&name);
        let Some(root) = name.components().next() else {
            return vec![];
        };
        if seen.insert(root.as_os_str().to_string_lossy().to_lowercase()) {
            roots.push(staging.path().join(root));
        }
        if std::fs::create_dir_all(if folder { &dst } else { dst.parent().unwrap() }).is_err() {
            return vec![];
        }
        if folder {
            continue;
        }
        let mut file = match std::fs::File::create_new(&dst) {
            Ok(f) => f,
            Err(_) => return vec![],
        };
        if len == Some(0) {
            continue;
        }
        let Some(content) = request(
            cf_file_contents(),
            i as i32,
            TYMED_HGLOBAL.0 as u32 | TYMED_ISTREAM.0 as u32,
        ) else {
            return vec![];
        };
        if content.0.tymed == TYMED_ISTREAM.0 as u32 {
            let Some(stream) = &*content.0.u.pstm else {
                return vec![];
            };
            if write_stream_to_file(stream, &mut file).is_err() {
                return vec![];
            }
        } else if content.0.tymed == TYMED_HGLOBAL.0 as u32 {
            use std::io::Write;
            let hg = content.0.u.hGlobal;
            let cap = GlobalSize(hg);
            let n = len.unwrap_or(cap as u64);
            if n > cap as u64 || n > isize::MAX as u64 {
                return vec![];
            }
            let raw = GlobalLock(hg).cast::<u8>();
            if raw.is_null() {
                return vec![];
            }
            let written = file.write_all(std::slice::from_raw_parts(raw, n as usize));
            let _ = GlobalUnlock(hg);
            if written.is_err() {
                return vec![];
            }
        } else {
            return vec![];
        }
        if len.is_some_and(|size| file.metadata().map(|m| m.len()).ok() != Some(size)) {
            return vec![];
        }
    }
    let _ = staging.keep();
    roots
}

fn valid_relative_name(name: &str) -> bool {
    name.split(['\\', '/']).all(|part| {
        let stem = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_ascii_uppercase();
        !part.is_empty()
            && !part.ends_with([' ', '.'])
            && !part
                .chars()
                .any(|c| c.is_control() || r#":*?"<>|"#.contains(c))
            && !matches!(
                stem.as_str(),
                "AUX" | "CON" | "PRN" | "NUL" | "CONOUT$" | "CONIN$"
            )
            && !((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem[3..].chars().count() == 1
                && stem.ends_with(['1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³']))
    })
}

// ─── FldrDropTarget ─────────────────────────────────────────────────────────

/// FLDR `IDropTarget` registered over the gpui window HWND.
///
/// `zones` and `action_queue` are `Arc`-shared with the `App` entity:
/// - `zones` is updated every frame by the render path (when a drag is active).
/// - Completed drops are pushed to `action_queue`; `App` drains it on the next
///   `notify` cycle.
#[implement(IDropTarget, Agile = false)]
pub struct FldrDropTarget {
    hwnd: HWND,
    scale_factor: f32,
    zones: Arc<Mutex<DropZones>>,
    /// Event queue: the COM vtable pushes; `App::drain_dnd_queue` pops.
    action_queue: super::DndQueue,
    /// Shell helper for translating drag images.
    helper: Option<IDropTargetHelper>,
    /// Last computed effect (used in DragOver to remember decision).
    last_effect: std::cell::Cell<DROPEFFECT>,
    right_button: std::cell::Cell<bool>,
    source_allowed: std::cell::Cell<DROPEFFECT>,
    // Clone the Rust owner, never call COM AddRef with the slot borrowed.
    active_data: std::cell::RefCell<Option<std::rc::Rc<IDataObject>>>,
    tooltip_guard: std::cell::RefCell<Option<crate::ui::tooltips::NativeFileDragTooltipGuard>>,
    description_target: std::cell::RefCell<Option<(crate::dnd::DropEffect, PathBuf)>>,
}

impl FldrDropTarget {
    /// Construct and immediately call `RegisterDragDrop` for `hwnd`.
    ///
    /// `scale_factor` converts Win32 screen points to logical gpui pixels.
    /// Returns the `IDropTarget` COM object (keeps itself alive via refcount).
    pub fn register(
        hwnd: HWND,
        scale_factor: f32,
        zones: Arc<Mutex<DropZones>>,
        action_queue: super::DndQueue,
    ) -> Result<IDropTarget> {
        // Remove gpui's target first.
        unsafe {
            let _ = RevokeDragDrop(hwnd); // ignore error (may not be registered)
        }

        let helper: Option<IDropTargetHelper> = unsafe {
            windows::Win32::System::Com::CoCreateInstance(
                &CLSID_DragDropHelper,
                None,
                windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
            )
            .ok()
        };

        let target: IDropTarget = FldrDropTarget {
            hwnd,
            scale_factor,
            zones,
            action_queue,
            helper,
            last_effect: std::cell::Cell::new(DROPEFFECT_NONE),
            right_button: std::cell::Cell::new(false),
            source_allowed: std::cell::Cell::new(DROPEFFECT_NONE),
            active_data: Default::default(),
            tooltip_guard: Default::default(),
            description_target: Default::default(),
        }
        .into();

        unsafe { RegisterDragDrop(hwnd, &target) }?;
        Ok(target)
    }

    /// Current scale-corrected logical position from a Win32 screen `POINTL`.
    fn to_logical(&self, pt: &POINTL) -> (f32, f32) {
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut p);
        }
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(self.hwnd) };
        let scale = if dpi == 0 { self.scale_factor } else { dpi as f32 / 96.0 };
        (p.x as f32 / scale, p.y as f32 / scale)
    }

    // The Shell helper displays the first effect. OLE receives the second.
    // A visual local move must never instruct the source to remove files.
    fn update_description(&self, x: f32, y: f32, keys: MODIFIERKEYS_FLAGS) -> (DROPEFFECT, DROPEFFECT) {
        let ctrl = keys.0 & 0x0008 != 0;
        let shift = keys.contains(MK_SHIFT);
        let copy_only = self.zones.lock()
            .or_else(fldr_model::sync::recover).ok()
            .and_then(|zones| {
                let command = zones.hover_snapshot.as_ref()?.command_at(x, y)?;
                if let DragHoverDropCommand::PortableUpload(path) = &command {
                    return Some(portable_drop_effect(path, &zones.paths, self.source_allowed.get(), keys));
                }
                if self.right_button.get() {
                    return zones.right_drop_selection.as_ref()?.choices(&command).any().then_some(DROPEFFECT_COPY);
                }
                (matches!(&command, DragHoverDropCommand::UploadTo(..))
                    && !zones.paths.is_empty()
                    && !crate::ui::drag_hover::drop_is_structurally_blocked(
                        &command, &zones.paths, ctrl, shift)).then_some(DROPEFFECT_COPY)
            });

        if self.right_button.get() {
            let effect = copy_only.unwrap_or(DROPEFFECT_NONE);
            return (effect, effect);
        }
        if let Some(effect) = copy_only {
            if self.description_target.take().is_some() {
                let object = self.active_data.borrow().clone();
                if let Some(object) = object {
                    super::drop_description::publish(&object, None, None);
                }
            }
            return (effect, effect);
        }

        let target = self.zones.lock().or_else(fldr_model::sync::recover).ok().and_then(|zones| {
            let dest = zones.hover_snapshot.as_ref()?.transfer_at(x, y, &zones.paths, ctrl, shift)?;
            let default = if zones.paths.is_empty() { crate::dnd::DropEffect::Copy }
                else { crate::dnd::default_effect_for_paths(&zones.paths, &dest) };
            Some((crate::dnd::effect_with_modifiers(default, ctrl, shift), dest))
        });
        // Publish may reenter DragLeave or DragEnter. Commit state before
        // calling out so the outer invocation cannot restore stale state.
        if self.description_target.replace(target.clone()) != target {
            let object = self.active_data.borrow().clone();
            if let Some(object) = object.as_ref() {
                super::drop_description::publish(object, target.as_ref().map(|t| t.0), target.as_ref().map(|t| t.1.as_path()));
            }
        }
        let visual = match target.map(|(effect, _)| effect) {
            Some(crate::dnd::DropEffect::Move) => windows::Win32::System::Ole::DROPEFFECT_MOVE,
            Some(crate::dnd::DropEffect::Copy) => DROPEFFECT_COPY,
            None => DROPEFFECT_NONE,
        };
        (visual, self.last_effect.get())
    }

    fn queue_motion(&self, x: f32, y: f32) {
        if let Some(mut q) = self.action_queue.lock().or_else(fldr_model::sync::recover).ok() {
            let motion = super::DndEvent::DragOver { x, y };
            if let Some(last @ super::DndEvent::DragOver { .. }) = q.last_mut() {
                *last = motion;
            } else {
                q.push(motion);
            }
            crate::ui_wake::wake();
        }
    }

    fn queue_leave(&self) {
        if let Some(mut q) = self.action_queue.lock().or_else(fldr_model::sync::recover).ok() {
            q.push(super::DndEvent::DragLeave);
            crate::ui_wake::wake();
        }
    }

    fn clear_drag_state(&self) -> Option<crate::ui::drag_hover::NativeDropSnapshot> {
        drop(self.tooltip_guard.take());
        self.last_effect.set(DROPEFFECT_NONE);
        self.right_button.set(false);
        self.source_allowed.set(DROPEFFECT_NONE);
        let snapshot = self.zones.lock().or_else(fldr_model::sync::recover).ok().and_then(|mut zones| {
            zones.drag_active = false;
            zones.cursor = None;
            zones.paths.clear();
            zones.right_drop_selection = None;
            zones.hover_snapshot.take()
        });
        self.clear_description();
        snapshot
    }

    fn clear_description(&self) {
        self.description_target.take();
        let object = self.active_data.take();
        if let Some(object) = object {
            super::drop_description::publish(&object, None, None);
        }
    }
}

impl IDropTarget_Impl for FldrDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: windows::core::Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        let right_button = grfkeystate.contains(MK_RBUTTON) && !grfkeystate.contains(MK_LBUTTON);
        let allowed = unsafe { *pdweffect };
        let Some(data_obj) = pdataobj.as_ref() else {
            self.clear_drag_state();
            self.queue_leave();
            unsafe { *pdweffect = DROPEFFECT_NONE };
            return Ok(());
        };
        self.clear_description();

        // Accept if the source offers real files (CF_HDROP) or virtual files
        // (CFSTR_FILEDESCRIPTORW — WinRAR, 7-Zip, Outlook attachments, etc.).
        use windows::Win32::System::Ole::CF_HDROP;
        let hdrop_fmt = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let virt_fmt = FORMATETC {
            cfFormat: cf_file_descriptor_w(),
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let effect = unsafe {
            let accepts = if right_button {
                allowed.0 & DROPEFFECT_COPY.0 != 0 && data_obj.QueryGetData(&hdrop_fmt).is_ok()
            } else {
                data_obj.QueryGetData(&hdrop_fmt).is_ok() || data_obj.QueryGetData(&virt_fmt).is_ok()
            };
            if accepts {
                DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            }
        };
        unsafe { *pdweffect = DROPEFFECT_NONE };
        if effect == DROPEFFECT_NONE {
            self.clear_drag_state();
            self.queue_leave();
            return Ok(());
        }

        let (x, y) = self.to_logical(pt);
        let paths = unsafe { read_cf_hdrop(data_obj) };
        let right_selection = right_button.then(|| crate::ui::drag_hover::RightDropSelection::new(&paths, allowed)).flatten();
        if right_button && right_selection.is_none() {
            self.clear_drag_state();
            self.queue_leave();
            return Ok(());
        }
        self.tooltip_guard.replace(Some(crate::ui::tooltips::NativeFileDragTooltipGuard::begin()));
        self.last_effect.set(effect);
        self.right_button.set(right_button);
        self.source_allowed.set(allowed);
        drop(self.active_data.replace(Some(std::rc::Rc::new(data_obj.clone()))));
        if right_button {
            super::drop_description::hide_right_drop_description(data_obj);
        } else {
            super::drop_description::publish(data_obj, None, None);
        }
        if let Some(mut zones) = self.zones.lock().or_else(fldr_model::sync::recover).ok() {
            zones.drag_active = true;
            zones.cursor = Some((x, y));
            zones.paths = paths;
            zones.right_drop_selection = right_selection;
            zones.ctrl = grfkeystate.0 & 0x0008 != 0;
            zones.shift = grfkeystate.0 & 0x0004 != 0;
        }
        self.queue_motion(x, y);

        let (visual_effect, reported) = self.update_description(x, y, grfkeystate);
        unsafe { *pdweffect = reported };
        if let Some(helper) = &self.helper {
            unsafe {
                match helper.DragEnter(self.hwnd, data_obj, &POINT { x: pt.x, y: pt.y }, visual_effect) {
                    Ok(()) => { if let Err(error) = helper.Show(true) {
                        tracing::debug!(?error, "Shell drag image Show failed");
                    } },
                    Err(error) => tracing::debug!(?error, "Shell drag image DragEnter failed"),
                }
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        // Echo back what DragEnter decided — same as Zed's approach.
        // Move vs copy is resolved in drain_dnd_queue using volume comparison.
        let effect = self.last_effect.get();
        unsafe { *pdweffect = effect };
        if effect == DROPEFFECT_NONE { return Ok(()); }

        let (x, y) = self.to_logical(pt);
        let (visual_effect, reported) = self.update_description(x, y, grfkeystate);
        unsafe { *pdweffect = reported };
        if let Some(helper) = &self.helper {
            unsafe {
                let _ = helper.DragOver(&POINT { x: pt.x, y: pt.y }, visual_effect);
            }
        }
        if let Some(mut zones) = self.zones.lock().or_else(fldr_model::sync::recover).ok() {
            zones.cursor = Some((x, y));
            zones.ctrl = grfkeystate.0 & 0x0008 != 0;
            zones.shift = grfkeystate.0 & 0x0004 != 0;
        }
        self.queue_motion(x, y);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.clear_drag_state();
        self.queue_leave();
        if let Some(helper) = &self.helper {
            unsafe {
                let _ = helper.DragLeave();
            }
        }
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: windows::core::Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> Result<()> {
        let accepted = self.last_effect.get() != DROPEFFECT_NONE;
        let right_button = self.right_button.get();
        let allowed = self.source_allowed.get();
        let snapshot = self.clear_drag_state();
        if !accepted {
            unsafe { *pdweffect = DROPEFFECT_NONE };
            self.queue_leave();
            return Ok(());
        }

        let Some(data_obj) = pdataobj.as_ref() else {
            self.queue_leave();
            unsafe { *pdweffect = DROPEFFECT_NONE };
            return Ok(());
        };
        let (lx, ly) = self.to_logical(pt);

        let ctrl = grfkeystate.0 & 0x0008 != 0;
        let shift = grfkeystate.0 & 0x0004 != 0;
        let from_self = unsafe { is_fldr_source(data_obj) };

        let command = snapshot.and_then(|snapshot| snapshot.command_at(lx, ly));
        if let Some(DragHoverDropCommand::PortableUpload(path)) = command {
            // Never extract virtual descriptors into temporary files for WPD.
            // Both buttons are copy-only, including drags from another FLDR window.
            let paths = unsafe { read_cf_hdrop(data_obj) };
            let mut effect = portable_drop_effect(&path, &paths, allowed & unsafe { *pdweffect }, grfkeystate);
            if effect == DROPEFFECT_COPY {
                if let Some(mut q) = self.action_queue.lock().or_else(fldr_model::sync::recover).ok() {
                    q.push(super::DndEvent::PortableCopy { path, paths, x: lx, y: ly });
                    crate::ui_wake::wake();
                } else {
                    effect = DROPEFFECT_NONE;
                }
            }
            if effect == DROPEFFECT_NONE { self.queue_leave(); }
            unsafe { *pdweffect = effect };
            if let Some(helper) = &self.helper {
                let _ = unsafe { helper.Drop(data_obj, &POINT { x: pt.x, y: pt.y }, effect) };
            }
            return Ok(());
        }

        if right_button {
            use crate::ui::drag_hover::right_drop_choices;
            unsafe { *pdweffect = DROPEFFECT_NONE };
            if let Some(helper) = &self.helper { let _ = unsafe { helper.DragLeave() }; }
            let event = (|| {
                // FLDR performs the chosen operation asynchronously. Acknowledge
                // accepted files as COPY so the OLE source never also deletes them.
                let command = command?;
                let paths = unsafe { read_cf_hdrop(data_obj) };
                let choices = right_drop_choices(&command, &paths, allowed);
                if !choices.any() { return None; }
                if let DragHoverDropCommand::UploadTo(id,path)=command {
                    return Some(super::DndEvent::NetworkCopy{id,path,paths});
                }
                let DragHoverDropCommand::TransferTo(dest) = &command else { return None; };
                Some(super::DndEvent::RightDropMenuOpened {
                    paths, dest: dest.clone(), from_self, allowed,
                    copy_here: choices.copy, move_here: choices.move_files, shortcut_here: choices.shortcut,
                    x: lx, y: ly,
                })
            })();
            if let Some(event) = event {
                if let Some(mut q) = self.action_queue.lock().or_else(fldr_model::sync::recover).ok() {
                    q.push(event);
                    unsafe { *pdweffect = DROPEFFECT_COPY };
                    crate::ui_wake::wake();
                }
            } else {
                self.queue_leave();
            }
            return Ok(());
        }

        // Prefer real Shell paths (including mixed selections). Only
        // materialize descriptors when there is no filesystem selection.
        let paths = unsafe {
            let real = read_cf_hdrop(data_obj);
            if real.is_empty() { read_virtual_files(data_obj) } else { real }
        };

        let blocked = paths.is_empty() || command
            .is_some_and(|command| crate::ui::drag_hover::drop_is_structurally_blocked(
                &command, &paths, ctrl, shift,
            ));
        // Report COPY for a submitted drop so the source never removes the
        // files itself. The transfer dispatcher owns the copy or move.
        let effect = if blocked { DROPEFFECT_NONE } else { DROPEFFECT_COPY };
        if let Some(helper) = &self.helper {
            unsafe {
                let _ = helper.Drop(data_obj, &POINT { x: pt.x, y: pt.y }, effect);
            }
        }
        unsafe { *pdweffect = effect };
        if blocked {
            self.queue_leave();
            return Ok(());
        }
        let payload = DropPayload {
            paths,
            from_self,
            ctrl,
            shift,
            x: lx,
            y: ly,
        };
        if let Some(mut q) = self.action_queue.lock().or_else(fldr_model::sync::recover).ok() {
            q.push(super::DndEvent::DropIn(payload));
            crate::ui_wake::wake();
        }
        Ok(())
    }
}

// ─── Utility ─────────────────────────────────────────────────────────────────

/// Copy an `IStream` to a file path on disk.
unsafe fn write_stream_to_file(
    stream: &windows::Win32::System::Com::IStream,
    file: &mut std::fs::File,
) -> std::io::Result<()> {
    use windows::Win32::System::Com::STREAM_SEEK_SET;
    // Rewind.
    let _ = stream.Seek(0, STREAM_SEEK_SET, None);

    let mut buf = vec![0u8; 64 * 1024]; // 64 KiB chunks
    loop {
        let mut read: u32 = 0;
        let hr = stream.Read(
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            Some(&mut read),
        );
        hr.ok().map_err(std::io::Error::other)?;
        if read == 0 {
            break;
        }
        use std::io::Write;
        file.write_all(
            buf.get(..read as usize)
                .ok_or(std::io::ErrorKind::InvalidData)?,
        )?;
        if hr.0 == 1 {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod virtual_drop_tests {
    use super::super::data_object::{build_bytes_hglobal, FldrDataObject};
    use super::*;
    use windows::Win32::{Foundation::HGLOBAL, System::Com::STGMEDIUM, UI::Shell::FILEDESCRIPTORW};

    #[test]
    fn portable_drop_only_accepts_copyable_local_paths_below_storage() {
        use windows::Win32::System::{Ole::{DROPEFFECT_LINK, DROPEFFECT_MOVE}, SystemServices::MK_CONTROL};
        let path = fldr_model::location::PortablePath {
            device: "device".into(), name: "Phone".into(), folders: vec!["Internal storage".into()],
        };
        let files = [PathBuf::from(r"C:\Photos\Степь 1.jpg"), PathBuf::from(r"D:\Audio")];
        let allowed = DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK;
        for keys in [MK_LBUTTON, MK_LBUTTON | MK_CONTROL, MK_RBUTTON] {
            assert_eq!(portable_drop_effect(&path, &files, allowed, keys), DROPEFFECT_COPY);
            assert_eq!(portable_drop_effect(&path, &files, DROPEFFECT_MOVE, keys), DROPEFFECT_NONE);
            assert_eq!(portable_drop_effect(&path, &files, DROPEFFECT_LINK, keys), DROPEFFECT_NONE);
            assert_eq!(portable_drop_effect(&path, &files, allowed, keys | MK_SHIFT), DROPEFFECT_NONE);
            assert_eq!(portable_drop_effect(&path, &files, allowed, keys | MODIFIERKEYS_FLAGS(MK_ALT)), DROPEFFECT_NONE);
            assert_eq!(portable_drop_effect(&path.at_depth(0), &files, allowed, keys), DROPEFFECT_NONE);
            assert_eq!(portable_drop_effect(&path, &[], allowed, keys), DROPEFFECT_NONE);
        }
        let private = format!(r"C:\{}opaque\file", fldr_core::vault::PREFIX);
        for unsupported in [r"relative", r"remote:drive/test", r"\\server\share\file", r"C:\",
            r"C:\$Recycle.Bin\test", &private, r"C:\file\..\item"] {
            let mixed = [files[0].clone(), unsupported.into()];
            assert_eq!(portable_drop_effect(&path, &mixed, allowed, MK_LBUTTON), DROPEFFECT_NONE);
        }
    }

    unsafe fn offer(obj: &IDataObject, id: u16, index: i32, bytes: &[u8]) {
        let fmt = FORMATETC {
            cfFormat: id,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: index,
            tymed: TYMED_HGLOBAL.0 as u32,
            ..Default::default()
        };
        let mut medium: STGMEDIUM = std::mem::zeroed();
        medium.tymed = fmt.tymed;
        medium.u.hGlobal = HGLOBAL(build_bytes_hglobal(bytes) as *mut _);
        obj.SetData(&fmt, &medium, true).unwrap();
    }

    #[test]
    fn virtual_names_stay_under_staging() {
        for bad in [r"..\a", r"C:\a", r"\a", "a/../b", "a:stream", "CON", "a//b"] {
            assert!(!valid_relative_name(bad));
        }
    }
    #[test]
    fn virtual_folder_preserves_empty_children_and_stream_indices() {
        unsafe {
            let obj =
                FldrDataObject::new(&[PathBuf::from("unused")], DROPEFFECT_COPY, Arc::default())
                    .unwrap();
            let mut group = 3u32.to_le_bytes().to_vec();
            for (index, name) in ["album", r"album\empty", r"album\file.txt"]
                .iter()
                .enumerate()
            {
                let mut d = FILEDESCRIPTORW::default();
                d.dwFlags = 4 | 64;
                d.dwFileAttributes = if index < 2 { 16 } else { 128 };
                d.nFileSizeLow = if index < 2 { 0 } else { 3 };
                let mut chars = [0u16; 260];
                for (dst, ch) in chars.iter_mut().zip(name.encode_utf16()) {
                    *dst = ch;
                }
                d.cFileName = chars;
                group.extend_from_slice(std::slice::from_raw_parts(
                    std::ptr::addr_of!(d).cast::<u8>(),
                    std::mem::size_of_val(&d),
                ));
            }
            offer(&obj, cf_file_descriptor_w(), -1, &group);
            offer(&obj, cf_file_contents(), 2, b"abc");
            let roots = read_virtual_files(&obj);
            assert_eq!(roots.len(), 1);
            assert!(roots[0].join("empty").is_dir());
            assert_eq!(std::fs::read(roots[0].join("file.txt")).unwrap(), b"abc");
            std::fs::remove_dir_all(&roots[0]).unwrap();
            let _ = std::fs::remove_dir(roots[0].parent().unwrap());
        }
    }

    #[test]
    fn shell_and_fldr_drop_targets_accept_real_folder_and_multi_file_objects() {
        use windows::core::HSTRING;
        use windows::Win32::{
            System::{
                Ole::{OleInitialize, OleUninitialize},
                SystemServices::MK_CONTROL,
            },
            UI::Shell::{
                BHID_DataObject, BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName,
            },
        };
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { OleUninitialize() }
            }
        }
        unsafe {
            OleInitialize(None).unwrap();
            let _com = Apartment;
            let temp = tempfile::tempdir().unwrap();
            let album = temp.path().join("Album");
            let file = temp.path().join("notes.txt");
            let dest = temp.path().join("Drop");
            std::fs::create_dir_all(album.join("empty")).unwrap();
            std::fs::create_dir(&dest).unwrap();
            std::fs::write(album.join("page.txt"), b"hello").unwrap();
            std::fs::write(&file, b"world").unwrap();
            let item: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(album.as_os_str()), None).unwrap();
            let shell: IDataObject = item.BindToHandler(None, &BHID_DataObject).unwrap();
            let paths = vec![album.clone(), file.clone()];
            let fldr = FldrDataObject::new(&paths, DROPEFFECT_COPY, Arc::default()).unwrap();
            let queue: super::super::DndQueue = Default::default();
            let receiver: IDropTarget = FldrDropTarget {
                hwnd: Default::default(),
                scale_factor: 1.,
                zones: Default::default(),
                action_queue: queue.clone(),
                helper: None,
                last_effect: std::cell::Cell::new(DROPEFFECT_NONE),
                right_button: Default::default(),
                source_allowed: std::cell::Cell::new(DROPEFFECT_NONE),
                active_data: Default::default(),
                tooltip_guard: Default::default(),
                description_target: Default::default(),
            }
            .into();
            let drop_copy = |target: &IDropTarget, data: &IDataObject| {
                let mut effect = DROPEFFECT_COPY;
                target
                    .DragEnter(
                        data,
                        MK_LBUTTON | MK_CONTROL,
                        POINTL::default(),
                        &mut effect,
                    )
                    .unwrap();
                assert!(effect.contains(DROPEFFECT_COPY));
                target
                    .Drop(data, MK_CONTROL, POINTL::default(), &mut effect)
                    .unwrap();
                effect
            };
            assert_eq!(drop_copy(&receiver, &shell), DROPEFFECT_COPY);
            assert_eq!(drop_copy(&receiver, &fldr), DROPEFFECT_COPY);
            let events = queue.lock().unwrap();
            let drops: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    super::super::DndEvent::DropIn(p) => Some((&p.paths, p.ctrl, p.from_self)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                drops,
                vec![(&vec![album], true, false), (&paths, true, true)]
            );
            drop(events);
            let target: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(dest.as_os_str()), None).unwrap();
            let target: IDropTarget = target.BindToHandler(None, &BHID_SFUIObject).unwrap();
            // A Shell-owned transfer may return NONE. Check all bytes,
            // empty children and retained sources, independent of its hint.
            let effect = drop_copy(&target, &fldr);
            assert!(effect == DROPEFFECT_NONE || effect == DROPEFFECT_COPY);
            for _ in 0..100 {
                if dest.join("notes.txt").exists() && dest.join("Album/empty").is_dir() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(
                std::fs::read(dest.join("Album/page.txt")).unwrap(),
                b"hello"
            );
            assert_eq!(std::fs::read(dest.join("notes.txt")).unwrap(), b"world");
            assert!(dest.join("Album/empty").is_dir());
            assert_eq!(std::fs::read(file).unwrap(), b"world");
            assert_eq!(std::fs::read(temp.path().join("Album/page.txt")).unwrap(), b"hello");
        }
    }
}
