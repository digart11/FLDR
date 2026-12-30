//! Windows OLE drag-and-drop — platform implementation.
//!
//! # Entry points
//! - [`setup_dnd`] — called once in `App::new`; revokes gpui's drop target,
//!   registers our own, stores the HWND.
//! - [`start_drag_real`] — called from the gpui `on_drag` closure when the
//!   user drags real filesystem paths; blocks via `DoDragDrop` until the drop
//!   completes or is cancelled.
//!
//! # Crate-level `unsafe_code` note
//! The workspace forbids `unsafe_code` globally. Each file in this module
//! uses `#![allow(unsafe_code)]` at the top because COM, HGLOBAL and raw Win32
//! require it. All callers outside `dnd/windows/` are 100% safe.
#![allow(unsafe_code)]

pub mod clipboard_formats;
pub mod data_object;
pub mod drop_source;
pub mod drop_target;
pub mod ole_clipboard;
mod drop_description;
pub(crate) mod drag_image;
#[cfg(test)]
mod outbound_tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Ole::IDropTarget;
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, RemoveClipboardFormatListener};
use windows::Win32::System::Ole::{
    DoDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, GetCursorPos, PostMessageW, SetWindowLongPtrW, GWLP_WNDPROC, WM_LBUTTONUP,
    WM_USER, WM_CLIPBOARDUPDATE, WM_RBUTTONUP, WM_NCDESTROY,
};

use crate::dnd::DropZones;
use data_object::FldrDataObject;
use drop_source::FldrDropSource;
use drop_target::DropPayload;

/// Events pushed by the OLE layer and drained by `App::drain_dnd_queue`.
pub enum DndEvent {
    DevicesChanged,
    ClipboardChanged { sequence: u32, cut_paths: Arc<Vec<PathBuf>> },
    /// Current drag cursor position over the FLDR window.
    DragOver { x: f32, y: f32 },
    /// The external/native drag left the FLDR window.
    DragLeave,
    /// Something was dropped onto a FLDR window.
    DropIn(DropPayload),
    /// The device target at release. Check it against the live pane before dispatch.
    PortableCopy { path: fldr_model::location::PortablePath, paths: Vec<PathBuf>, x: f32, y: f32 },
    NetworkCopy { id: fldr_model::network::ConnectionId, path: fldr_model::network::RemotePath, paths:Vec<PathBuf> },
    RightDropMenuOpened {
        paths: Vec<PathBuf>,
        dest: PathBuf,
        from_self: bool,
        allowed: DROPEFFECT,
        copy_here: bool,
        move_here: bool,
        shortcut_here: bool,
        x: f32,
        y: f32,
    },
    /// A drag *out of* FLDR ended with the target reporting MOVE: the source
    /// files must now be deleted (to trash, recoverable).
    DragOutMoved { paths: Vec<PathBuf> },
    /// An OLE-layer failure the user should see as a toast.
    Error(String),
}

/// Shared queue type between the COM/WndProc layer and the App.
pub type DndQueue = Arc<Mutex<Vec<DndEvent>>>;

// ─── Deferred drag (avoids RefCell double-borrow) ────────────────────────────
//
// `DoDragDrop` runs a nested Win32 message loop. If called directly from a
// gpui event-handler closure (which holds a `borrow_mut` on gpui's App
// RefCell), that nested loop dispatches paint/mouse events → gpui tries a
// second `borrow_mut` → panic.
//
// Fix: the on_drag closure calls `trigger_drag()` which stores the drag params
// in a thread_local and posts WM_FLDR_START_DRAG.  The message is processed by
// our WndProc hook *after* the on_drag closure returns and the RefCell borrow is
// released.

/// Custom Win32 message: start an OLE drag. Posted by `trigger_drag()`.
const WM_FLDR_START_DRAG: u32 = WM_USER + 0x0D1A;

// Per-window WndProc and queue: multiple FLDR windows must never share a hook.
thread_local! {
    static WINDOW_HOOKS: std::cell::RefCell<std::collections::HashMap<isize, (isize, DndQueue)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

struct PendingDrag {
    hwnd: isize,
    paths: Vec<PathBuf>,
    /// `Some` when dragging from inside an archive (Phase 5).
    archive_items: Option<Vec<(PathBuf, PathBuf)>>,
    /// Where to report move-completion / errors back to the App.
    queue: Option<DndQueue>,
    copy_only: bool,
    right_button: bool,
    tooltip_guard: Option<crate::ui::tooltips::NativeFileDragTooltipGuard>,
}

thread_local! {
    static PENDING_DRAGS: std::cell::RefCell<std::collections::HashMap<isize, PendingDrag>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// WndProc hook. Intercepts `WM_FLDR_START_DRAG` and calls `DoDragDrop` there,
/// outside any gpui entity borrow. All other messages are forwarded to the
/// original WndProc.
unsafe extern "system" fn fldr_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hook = WINDOW_HOOKS.with(|hooks| hooks.borrow().get(&(hwnd.0 as isize)).cloned());
    // GPUI parks frame requests on minimize and omits its resize callback.
    // Wake maintenance even when an already inactive window was minimized.
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_SIZE
        && wparam.0 == windows::Win32::UI::WindowsAndMessaging::SIZE_MINIMIZED as usize
    {
        crate::ui_wake::wake();
    }
    // Device broadcasts reach this top-level HWND. Queue work after WndProc returns.
    if msg == 0x0219 && matches!(wparam.0, 0x0007 | 0x8000 | 0x8004) {
        if let Some((_, queue)) = &hook {
            push_event(Some(queue), DndEvent::DevicesChanged);
        }
    }
    if msg == WM_CLIPBOARDUPDATE {
        if let Some((_, queue)) = &hook {
            let sequence = ole_clipboard::sequence();
            let cut_paths = ole_clipboard::cut_clipboard_paths(sequence);
            push_event(Some(queue), DndEvent::ClipboardChanged { sequence, cut_paths });
        }
    }
    if msg == WM_FLDR_START_DRAG {
        let pending = PENDING_DRAGS.with(|pending| pending.borrow_mut().remove(&(hwnd.0 as isize)));
        if let Some(pd) = pending {
            if pd.right_button {
                use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RBUTTON};
                if GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0 {
                    if let Some(items) = pd.archive_items {
                        start_drag_archive(pd.hwnd, &items, pd.queue.as_ref(), true);
                    } else {
                        start_drag_and_handle(pd.hwnd, pd.paths, pd.queue.as_ref(), true);
                    }
                    inject_mouse_up(hwnd, WM_RBUTTONUP);
                }
                return LRESULT(0);
            }
            if let Some(items) = pd.archive_items {
                if !items.is_empty() {
                    start_drag_archive(pd.hwnd, &items, pd.queue.as_ref(), false);
                }
            } else if pd.copy_only && !pd.paths.is_empty() {
                start_drag_copy_only(pd.hwnd, &pd.paths);
            } else if !pd.paths.is_empty() {
                start_drag_and_handle(pd.hwnd, pd.paths, pd.queue.as_ref(), false);
            }
            // DoDragDrop's nested message loop consumes the real WM_LBUTTONUP that
            // ends the drag, so gpui never sees it and leaves cx.active_drag set,
            // causing the drag preview to stay painted after the drag finishes.
            // Inject a synthetic mouse-up so gpui can clean up its drag state.
            inject_mouse_up(hwnd, WM_LBUTTONUP);
        }
        return LRESULT(0);
    }
    let orig = hook.map(|(original, _)| original).unwrap_or(0);
    let result = if orig != 0 {
        // SAFETY: orig is a valid WNDPROC stored during setup_dnd.
        // SAFETY: orig is the valid WNDPROC isize returned by SetWindowLongPtrW.
        let wndproc: windows::Win32::UI::WindowsAndMessaging::WNDPROC =
            std::mem::transmute::<isize, windows::Win32::UI::WindowsAndMessaging::WNDPROC>(orig);
        CallWindowProcW(wndproc, hwnd, msg, wparam, lparam)
    } else {
        LRESULT(0)
    };
    if msg == WM_NCDESTROY {
        PENDING_DRAGS.with(|pending| { pending.borrow_mut().remove(&(hwnd.0 as isize)); });
        WINDOW_HOOKS.with(|hooks| { hooks.borrow_mut().remove(&(hwnd.0 as isize)); });
    }
    result
}

/// Post the initiating button's synthetic release at the current cursor position.
///
/// After `DoDragDrop` returns, the OS drag loop has consumed the real
/// `WM_LBUTTONUP` that released the mouse button. gpui never sees it and
/// therefore never clears `cx.active_drag`, leaving any drag preview element
/// painted indefinitely. Injecting a synthetic mouse-up lets gpui clean up.
///
/// The message is posted (not sent) so it is processed after this WndProc
/// returns; the `WNDPROC` chain forwards it to gpui's handler.
unsafe fn inject_mouse_up(hwnd: HWND, message: u32) {
    let mut pt = POINT { x: 0, y: 0 };
    let _ = GetCursorPos(&mut pt);
    let _ = ScreenToClient(hwnd, &mut pt);
    // Pack (x, y) into lParam: low word = x, high word = y.
    let lparam = LPARAM(((pt.y as u32) << 16 | (pt.x as u16 as u32)) as isize);
    let _ = PostMessageW(Some(hwnd), message, WPARAM(0), lparam);
}

/// Install the FLDR WndProc hook for `hwnd`. Called once from `setup_dnd`.
fn install_wndproc_hook(hwnd: HWND, queue: DndQueue) {
    unsafe {
        let orig = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, fldr_wndproc as *const () as isize);
        WINDOW_HOOKS.with(|hooks| hooks.borrow_mut().insert(hwnd.0 as isize, (orig, queue)));
        if let Err(error) = AddClipboardFormatListener(hwnd) {
            tracing::warn!(?error, "cannot listen for shell clipboard changes");
        }
    }
}

/// Schedule an OLE drag to start on the next Win32 message, outside any
/// gpui entity borrow. Safe to call from a gpui event-handler closure.
///
/// `archive_items` is `Some` when dragging virtual files from an archive.
pub fn trigger_drag(
    hwnd_raw: isize,
    paths: Vec<PathBuf>,
    archive_items: Option<Vec<(PathBuf, PathBuf)>>,
    queue: Option<DndQueue>,
    right_button: bool,
) {
    post_drag(PendingDrag { hwnd: hwnd_raw, paths, archive_items, queue, copy_only: false, right_button, tooltip_guard: None });
}

pub fn trigger_drag_copy_only(hwnd_raw: isize, paths: Vec<PathBuf>) {
    post_drag(PendingDrag {
        hwnd: hwnd_raw,
        paths,
        archive_items: None,
        queue: None,
        copy_only: true,
        right_button: false,
        tooltip_guard: None,
    });
}

fn post_drag(mut drag: PendingDrag) {
    let hwnd = drag.hwnd;
    if !WINDOW_HOOKS.with(|hooks| hooks.borrow().contains_key(&hwnd)) { return; }
    drag.tooltip_guard = Some(crate::ui::tooltips::NativeFileDragTooltipGuard::begin());
    PENDING_DRAGS.with(|pending| { pending.borrow_mut().insert(hwnd, drag); });
    if let Err(error) = unsafe {
        PostMessageW(Some(HWND(hwnd as *mut _)), WM_FLDR_START_DRAG, WPARAM(0), LPARAM(0))
    } {
        PENDING_DRAGS.with(|pending| { pending.borrow_mut().remove(&hwnd); });
        tracing::warn!(?error, "could not post OLE drag");
    }
}

// ─── setup_dnd ───────────────────────────────────────────────────────────────

/// Per-window drag-and-drop state shared between the COM vtable and the App.
pub struct DndState {
    hwnd: isize,
    /// Drop target COM object — kept alive here (COM refcount).
    #[allow(dead_code)]
    target: IDropTarget,
    /// Drop zones updated every render frame (when a drag is active).
    pub zones: Arc<Mutex<DropZones>>,
    /// Events pushed by the OLE layer; drained by `App` each tick.
    pub action_queue: DndQueue,
}

impl Drop for DndState {
    fn drop(&mut self) {
        unsafe { let _ = RemoveClipboardFormatListener(HWND(self.hwnd as *mut _)); }
        // The original procedure remains installed until GPUI destroys the HWND.
    }
}

/// Register FLDR as the OLE drop target for `hwnd`, replacing gpui's default.
///
/// `scale_factor` converts Win32 screen pixels to logical gpui pixels (HiDPI).
///
/// # Panics
/// Panics in debug builds if `RegisterDragDrop` fails. In release builds the
/// error is logged and `None` is returned.
pub fn setup_dnd(hwnd_raw: isize, scale_factor: f32) -> Option<DndState> {
    let hwnd = HWND(hwnd_raw as *mut _);
    let zones = Arc::new(Mutex::new(DropZones::default()));
    let action_queue = Arc::new(Mutex::new(Vec::new()));

    match drop_target::FldrDropTarget::register(
        hwnd,
        scale_factor,
        zones.clone(),
        action_queue.clone(),
    ) {
        Ok(target) => {
            install_wndproc_hook(hwnd, action_queue.clone());
            let sequence = ole_clipboard::sequence();
            let cut_paths = ole_clipboard::cut_clipboard_paths(sequence);
            push_event(Some(&action_queue), DndEvent::ClipboardChanged { sequence, cut_paths });
            Some(DndState {
                hwnd: hwnd_raw,
                target,
                zones,
                action_queue,
            })
        }
        Err(err) => {
            tracing::error!(?err, "failed to register FLDR drop target");
            debug_assert!(false, "RegisterDragDrop failed: {err}");
            None
        }
    }
}

// ─── start_drag_real ─────────────────────────────────────────────────────────

const EFFECT_NOT_REPORTED: u32 = u32::MAX;

/// Start an OLE drag of real filesystem `paths`.
///
/// Blocks until the drag operation completes (drop or cancel). Returns the
/// `DROPEFFECT` reported by the receiving target — the caller is responsible
/// for deleting source files if the effect is `DROPEFFECT_MOVE`.
///
/// Passing `DROPEFFECT_COPY | DROPEFFECT_MOVE` in `allowed` lets Explorer
/// choose move/copy based on volume + modifier keys.
///
/// # Blocking behaviour
/// `DoDragDrop` runs a nested Win32 message loop. During this loop:
/// - Mouse events go to the OS drag subsystem, not to our WndProc.
/// - WM_PAINT is serviced by DirectX/gpui's existing compositor; no re-entrant
///   `&mut App` access occurs (render is a separate path from event dispatch).
fn start_drag_real(hwnd_raw: isize, paths: Arc<Vec<PathBuf>>, allowed: DROPEFFECT, right_button: bool) -> DROPEFFECT {
    let performed = Arc::new(std::sync::atomic::AtomicU32::new(EFFECT_NOT_REPORTED));
    let count = paths.len();
    let Some(data_obj) = FldrDataObject::from_drag_paths(paths, allowed, performed.clone()) else {
        tracing::error!("drag aborted: CF_HDROP allocation failed");
        return DROPEFFECT_NONE;
    };
    let source: windows::Win32::System::Ole::IDropSource = FldrDropSource { right_button }.into();
    let image_session = match drag_image::begin(&data_obj, HWND(hwnd_raw as *mut _), count) {
        Ok(session) => Some(session),
        Err(error) => {
            tracing::warn!(?error, "OLE drag image initialization failed; native transfer remains available");
            None
        }
    };

    let mut effect = DROPEFFECT_NONE;
    let hr = unsafe { DoDragDrop(&data_obj, &source, allowed, &mut effect) };
    drop(image_session);

    let performed_val = performed.load(std::sync::atomic::Ordering::Relaxed);
    let logical_effect = unsafe {
        ole_clipboard::read_u32_format(&data_obj, clipboard_formats::cf_logical_performed_drop_effect())
    };
    tracing::debug!(
        allowed = allowed.0,
        effect = effect.0,
        performed = performed_val,
        logical_effect = ?logical_effect,
        paths = count,
        "dnd drag-out completed"
    );

    if hr.is_err() && hr != windows::Win32::Foundation::DRAGDROP_S_DROP {
        tracing::warn!("DoDragDrop returned unexpected hr: {:?}", hr);
    }

    completed_drag_effect(hr, effect, performed_val, logical_effect, right_button)
}

fn completed_drag_effect(
    result: windows::core::HRESULT,
    effect: DROPEFFECT,
    performed: u32,
    logical: Option<u32>,
    right_button: bool,
) -> DROPEFFECT {
    if result != windows::Win32::Foundation::DRAGDROP_S_DROP {
        return DROPEFFECT_NONE;
    }
    if effect == DROPEFFECT_MOVE && !source_should_remove(performed, logical, right_button) {
        return DROPEFFECT_NONE;
    }
    effect
}

fn source_should_remove(performed: u32, logical: Option<u32>, right_button: bool) -> bool {
    if logical.is_some_and(|effect| effect != DROPEFFECT_MOVE.0) {
        return false;
    }
    // Shell right-drop removal requires positive confirmation of a physical
    // unoptimized move. A logical move can also describe an optimized move.
    performed == DROPEFFECT_MOVE.0 || (!right_button && performed == EFFECT_NOT_REPORTED)
}

#[cfg(test)]
mod effect_tests {
    use super::*;

    #[test]
    fn cancel_and_non_move_results_cannot_authorize_source_cleanup() {
        use windows::Win32::Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, E_FAIL};

        for result in [DRAGDROP_S_CANCEL, E_FAIL] {
            assert_eq!(completed_drag_effect(result, DROPEFFECT_MOVE, DROPEFFECT_MOVE.0, None, true), DROPEFFECT_NONE);
        }
        for effect in [DROPEFFECT_NONE, DROPEFFECT_COPY, DROPEFFECT_LINK] {
            assert_eq!(completed_drag_effect(DRAGDROP_S_DROP, effect, DROPEFFECT_MOVE.0, None, true), effect);
        }
    }

    #[test]
    fn right_drop_source_cleanup_requires_a_physical_move() {
        assert!(source_should_remove(DROPEFFECT_MOVE.0, Some(DROPEFFECT_MOVE.0), true));
        assert!(source_should_remove(DROPEFFECT_MOVE.0, None, true));
        assert!(!source_should_remove(DROPEFFECT_NONE.0, Some(DROPEFFECT_MOVE.0), true));
        assert!(!source_should_remove(EFFECT_NOT_REPORTED, Some(DROPEFFECT_MOVE.0), true));
        assert!(!source_should_remove(DROPEFFECT_MOVE.0, Some(DROPEFFECT_COPY.0), true));
        assert!(!source_should_remove(DROPEFFECT_MOVE.0, Some(DROPEFFECT_LINK.0), true));
        assert!(source_should_remove(EFFECT_NOT_REPORTED, None, false));
    }
}

fn push_event(queue: Option<&DndQueue>, event: DndEvent) {
    if let Some(q) = queue {
        if let Some(mut q) = q.lock().or_else(fldr_model::sync::recover).ok() {
            q.push(event);
            crate::ui_wake::wake();
        }
    }
}

// Let the destination choose the default from the volumes and modifier keys.
// Right drag uses the same capabilities, with a different initiating button.
fn filesystem_drag_effects() -> DROPEFFECT {
    DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK
}

/// Convenience: start a drag and handle the "delete source on move" logic.
///
/// After `DoDragDrop`, if the target reported a MOVE, a [`DndEvent::DragOutMoved`]
/// is queued so the App trashes the sources (invariant: the intra-FLDR drop
/// target always reports COPY — see `drop_target.rs` — so a FLDR→FLDR move
/// never reaches this path and can't double-delete).
fn start_drag_and_handle(hwnd_raw: isize, paths: Vec<PathBuf>, queue: Option<&DndQueue>, right_button: bool) {
    let paths = Arc::new(paths);
    let effect = start_drag_real(hwnd_raw, paths.clone(), filesystem_drag_effects(), right_button);

    if effect == DROPEFFECT_MOVE {
        push_event(
            queue,
            DndEvent::DragOutMoved {
                paths: Arc::unwrap_or_clone(paths),
            },
        );
    }
}

pub fn start_drag_copy_only(hwnd_raw: isize, paths: &[PathBuf]) {
    let _ = start_drag_real(hwnd_raw, Arc::new(paths.to_vec()), DROPEFFECT_COPY, false);
}

/// Phase 5: Start an OLE drag of virtual files (inside an archive).
///
/// Extracts `items` (archive_path, inner_path pairs) to a session-unique temp
/// directory synchronously, then delegates to `start_drag_and_handle`.
/// The temp directory is left on disk; the OS (or next startup) cleans it up.
fn start_drag_archive(hwnd_raw: isize, items: &[(PathBuf, PathBuf)], queue: Option<&DndQueue>, right_button: bool) {
    if items.is_empty() { return; }
    let session = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_nanos();
    let base = std::env::temp_dir().join("fldr-dnd");
    let temp_dir = base.join(format!("{}-{session}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&base).and_then(|_| std::fs::create_dir(&temp_dir)) {
        push_event(queue, DndEvent::Error(rust_i18n::t!("fs_sync_create_err", path = temp_dir.display(), e = e).to_string()));
        return;
    }
    let mut extracted = Vec::new();
    let mut errors = Vec::new();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut providers = std::collections::HashMap::new();
    for (archive, inner) in items {
        let Some(provider) = providers.entry(archive).or_insert_with(|| fldr_core::fs::archive::open(archive)) else {
            errors.push(rust_i18n::t!("fs_sync_open_err", path = archive.display()).to_string());
            continue;
        };
        let Some(dest) = crate::app::fs_sync::archive_target(&temp_dir, inner, &mut errors) else { continue };
        let before = errors.len();
        crate::app::fs_sync::extract_entry_recursive(provider.as_ref(), inner, &dest, &cancel, &mut errors);
        if errors.len() == before { extracted.push(dest); }
    }
    for error in errors { push_event(queue, DndEvent::Error(error)); }
    if !extracted.is_empty() {
        let _ = start_drag_real(hwnd_raw, Arc::new(extracted), DROPEFFECT_COPY, right_button);
    }
}

pub(crate) fn staged_archive_drag(paths: &[PathBuf], from_self: bool) -> bool {
    if !from_self || paths.is_empty() { return false; }
    // An older running instance may still own the source drag. Classify
    // either staging root as copy-only. Never clean up another session.
    let temp = std::env::temp_dir();
    ["fldr-dnd", "atlas-dnd"].iter().any(|name| {
        let root = temp.join(name);
        paths.iter().all(|p| p.parent().and_then(Path::parent) == Some(root.as_path()))
    })
}

#[test]
fn staged_drag_requires_internal_origin_and_a_single_staging_root() {
    let paths = ["fldr-dnd", "atlas-dnd"].map(|root| std::env::temp_dir().join(root).join("session/file"));
    for path in &paths {
        assert!(staged_archive_drag(std::slice::from_ref(path), true));
        assert!(!staged_archive_drag(std::slice::from_ref(path), false));
    }
    assert!(!staged_archive_drag(&paths, true));
    assert!(!staged_archive_drag(&[], true));
}

/// Keep a minimized window's restore/maximize state intact while persisting geometry.
pub(crate) fn is_window_minimized(hwnd_raw: isize) -> bool {
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(hwnd_raw as *mut _)).as_bool() }
}
