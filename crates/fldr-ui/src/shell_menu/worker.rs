//! The STA worker thread: owns every COM object for the lifetime of a menu.
//!
//! Reentrancy note: invoking a verb runs a nested message loop that can deliver
//! `WM_INITMENUPOPUP`/`WM_DRAWITEM` back to [`wndproc`], which reads the active
//! menu. We therefore never hold a `RefCell` borrow across an invoke — the COM
//! interface is cloned (refcount bump) out under a short borrow first.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use windows::core::{w, BOOL, Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, IShellItemArray, SHBindToObject,
    SHCreateShellItemArray, SHParseDisplayName,
    CMF_NORMAL, CMINVOKECOMMANDINFOEX,
};
use windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    EnumThreadWindows, GetMessageW, IsWindowVisible, RegisterClassW, SetTimer,
    TranslateMessage, CW_USEDEFAULT, HMENU, MSG, SW_SHOWNORMAL, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WNDCLASSW,
};

// CMIC_MASK_* are plain bit flags; declared locally to avoid version-skewed
// constant paths in the `windows` crate.
const CMIC_MASK_UNICODE: u32 = 0x0000_4000;
const CMIC_MASK_PTINVOKE: u32 = 0x2000_0000;

use super::enumerate::{walk_menu, ID_FIRST, ID_LAST, POPUP_BASE};
use super::primary::{self, ExtraAction};
use super::{NativeMenuItem, ShellMenuEvent, ShellMenuRequest, WorkerQueues, WM_FLDR_SHELLMENU};

/// The live shell context menu and its backing COM objects. `Drop` frees the
/// HMENU; the `IContextMenu*` are released by their own refcounts.
pub(crate) struct ActiveMenu {
    pub id: u64,
    pub icm: Option<IContextMenu>,
    pub icm2: Option<IContextMenu2>,
    pub icm3: Option<IContextMenu3>,
    pub hmenu: HMENU,
    pub id_first: u32,
    popups: Vec<HMENU>,
    expanded: std::collections::HashSet<u32>,
    extra: Vec<ExtraAction>,
}

impl Drop for ActiveMenu {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyMenu(self.hmenu);
        }
    }
}

struct WorkerState {
    queues: Arc<Mutex<WorkerQueues>>,
    active: Option<ActiveMenu>,
}

thread_local! {
    static WORKER: RefCell<Option<WorkerState>> = const { RefCell::new(None) };
}

fn push_event(ev: ShellMenuEvent) {
    WORKER.with(|w| {
        if let Some(ws) = w.borrow().as_ref() {
            let mut queues = ws.queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !queues.stopping {
                queues.events.push(ev);
                crate::ui_wake::wake();
            }
        }
    });
}

/// Entry point for the worker thread.
pub(super) fn run(queues: Arc<Mutex<WorkerQueues>>) {
    unsafe {
        // STA: IContextMenu and any property sheet it spawns require it.
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() {
            tracing::error!(?hr, "shell-menu COM initialization failed");
            close_queues(&queues);
            return;
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { CoUninitialize(); }
            }
        }
        let _apartment = Apartment;

        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("FldrShellMenuWorker");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("fldr-shell-menu"),
            WINDOW_STYLE(0),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            None,
        );
        let hwnd = match hwnd {
            Ok(h) => h,
            Err(e) => {
                tracing::error!(?e, "shell-menu worker window creation failed");
                close_queues(&queues);
                return;
            }
        };

        WORKER.with(|w| {
            *w.borrow_mut() = Some(WorkerState {
                queues: queues.clone(),
                active: None,
            });
        });
        queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner).hwnd = hwnd.0 as isize;
        drain_requests(hwnd);

        let mut msg = MSG::default();
        let mut dialog_timer = false;
        loop {
            let stopping = queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner).stopping;
            if stopping {
                // Drop the menu only after any nested invocation has unwound.
                let menu = WORKER.with(|w| w.borrow_mut().as_mut().and_then(|ws| ws.active.take()));
                drop(menu);
                // Modeless property sheets can outlive the FLDR window.
                if !has_open_shell_dialog() {
                    break;
                }
                // A sent message can destroy a dialog inside GetMessageW
                // without returning a message to this pump.
                if !dialog_timer {
                    dialog_timer = SetTimer(Some(hwnd), 1, 250, None) != 0;
                }
            }
            if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        close_queues(&queues);
        let state = WORKER.with(|w| w.borrow_mut().take());
        drop(state);
        let _ = DestroyWindow(hwnd);
    }
}

fn close_queues(queues: &Mutex<WorkerQueues>) {
    let mut queues = queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    queues.stopping = true;
    queues.hwnd = 0;
    queues.requests = Default::default();
    queues.events = Default::default();
}

fn has_open_shell_dialog() -> bool {
    unsafe extern "system" fn find_visible(hwnd: HWND, found: LPARAM) -> BOOL {
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            unsafe { *(found.0 as *mut bool) = true; }
            BOOL(0)
        } else {
            BOOL(1)
        }
    }

    // EnumThreadWindows excludes the worker's message-only HWND.
    let mut found = false;
    let _ = unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(find_visible), LPARAM((&mut found as *mut bool) as isize))
    };
    found
}

// COM can pump messages even while acquiring a submenu interface. Defer
// to Windows during a mutable borrow. Release any read borrow before
// invoking a handler that may itself dispatch another request.
fn menu_handlers() -> Option<(Option<IContextMenu3>, Option<IContextMenu2>)> {
    WORKER.with(|w| {
        let state = w.try_borrow().ok()?;
        let am = state.as_ref()?.active.as_ref()?;
        Some((am.icm3.clone(), am.icm2.clone()))
    })
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_FLDR_SHELLMENU => {
            drain_requests(hwnd);
            return LRESULT(0);
        }
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
            let handled = menu_handlers().and_then(|(icm3, icm2)| {
                if let Some(icm3) = icm3 {
                    let mut res = LRESULT(0);
                    if icm3
                        .HandleMenuMsg2(msg, wparam, lparam, Some(&mut res))
                        .is_ok()
                    {
                        return Some(res);
                    }
                }
                if let Some(icm2) = icm2 {
                    if icm2.HandleMenuMsg(msg, wparam, lparam).is_ok() {
                        return Some(LRESULT(0));
                    }
                }
                None
            });
            if let Some(res) = handled {
                return res;
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Pull every queued request and process it. Requests are copied out under a
/// short lock so the worker state is free during processing.
unsafe fn drain_requests(hwnd: HWND) {
    // Extensions can pump messages inside QueryContextMenu. Finish the current
    // request before replacing its HMENU or processing a queued dismissal.
    thread_local! {
        static DRAINING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DRAINING.with(|busy| busy.replace(true)) { return; }
    struct DrainGuard;
    impl Drop for DrainGuard {
        fn drop(&mut self) { DRAINING.with(|busy| busy.set(false)); }
    }
    let _guard = DrainGuard;
    loop {
        let req = WORKER.with(|w| {
            w.borrow()
                .as_ref()
                .and_then(|ws| {
                    let mut queues = ws.queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if queues.stopping {
                        queues.requests = Default::default();
                        queues.events = Default::default();
                        return None;
                    }
                    queues.requests.pop_front()
                })
        });
        let Some(req) = req else { break };
        // Runs inside the wndproc, where an escaping panic always aborts. A
        // misbehaving shell extension costs one menu, not the process.
        let build_id = match &req {
            ShellMenuRequest::Build { id, .. } => Some(*id),
            _ => None,
        };
        let outcome = fldr_core::util::guard::contain("shell-menu", || unsafe { process(hwnd, req) });
        if let (Err(_), Some(id)) = (outcome, build_id) {
            push_event(ShellMenuEvent::Built { id, items: vec![], primary: vec![] });
        }
    }
}

fn defer_remote(paths: &[PathBuf]) -> bool {
    use std::path::{Component, Prefix};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let Some(Component::Prefix(p)) = paths.first().and_then(|p| p.components().next()) else { return true };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = p.kind() else { return true };
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 0 | 1 | 4)
}

unsafe fn process(hwnd: HWND, req: ShellMenuRequest) {
    match req {
        ShellMenuRequest::Build { id, paths, primary: true } if defer_remote(&paths) => {
            push_event(ShellMenuEvent::Deferred { id });
        }
        ShellMenuRequest::Build { id, paths, primary } => match build_menu(hwnd, id, &paths, primary) {
            Some((am, items, primary)) => {
                set_active(am);
                push_event(ShellMenuEvent::Built { id, items, primary });
            }
            None => push_event(ShellMenuEvent::Built { id, items: vec![], primary: vec![] }),
        },
        ShellMenuRequest::ExpandSubmenu { id, item_id } => {
            // Repeated Right key events must not reinitialize a popup, invalidating
            // the command IDs already displayed by the first expansion.
            let first = WORKER.with(|w| w.borrow_mut().as_mut().and_then(|s| s.active.as_mut())
                .is_some_and(|am| am.id == id && am.expanded.insert(item_id)));
            if !first { return; }
            let items = expand_submenu(id, item_id);
            push_event(ShellMenuEvent::SubmenuExpanded { id, item_id, items });
        }
        ShellMenuRequest::Invoke {
            id,
            item_id,
            screen_pt,
        } => {
            let result = invoke(hwnd, id, item_id, screen_pt);
            push_event(ShellMenuEvent::InvokeDone { id, result });
        }
        ShellMenuRequest::Dismiss { id } => {
            let retired = WORKER.with(|w| {
                let mut ws = w.borrow_mut();
                ws.as_mut()?.active.take_if(|a| a.id == id)
            });
            drop(retired); // Release shell objects outside the worker borrow.
        }
    }
}

/// Replace the live menu, dropping (and destroying) any previous one.
fn set_active(mut am: ActiveMenu) {
    let retired = WORKER.with(|w| {
        let mut state = w.borrow_mut();
        let state = state.as_mut()?;
        // More upgrades this selection to a classic Shell menu. Preserve
        // the already displayed action IDs and their exact COM selections.
        if let Some(previous) = state.active.as_mut().filter(|old| old.id == am.id && old.icm.is_none()) {
            am.extra = std::mem::take(&mut previous.extra);
        }
        state.active.replace(am)
    });
    drop(retired);
}

/// The primary pass needs only an item array. Creating IContextMenu itself
/// can load every registered provider, so defer that until More is requested.
unsafe fn build_menu(
    hwnd: HWND,
    id: u64,
    paths: &[PathBuf],
    primary: bool,
) -> Option<(ActiveMenu, Vec<NativeMenuItem>, Vec<u32>)> {
    if paths.is_empty() {
        return None;
    }
    let start = std::time::Instant::now();
    let (icm, selection) = if paths.len() == 1 && fldr_core::cleanup::is_drive_root(&paths[0]) {
        (Some(acquire_drive_menu(hwnd, &paths[0]).ok()?), None)
    } else {
        let parent = paths[0].parent()?;
        if paths.iter().any(|p| p.parent() != Some(parent)) {
            return None;
        }
        acquire_context_menu(hwnd, parent, paths, primary).ok()?
    };
    let icm2 = icm.as_ref().and_then(|m| m.cast::<IContextMenu2>().ok());
    let icm3 = icm.as_ref().and_then(|m| m.cast::<IContextMenu3>().ok());

    use windows::Win32::UI::WindowsAndMessaging::CreatePopupMenu;
    let hmenu = CreatePopupMenu().ok()?;
    let acquired = start.elapsed();
    if icm.as_ref().is_some_and(|m| m.QueryContextMenu(hmenu, 0, ID_FIRST, ID_LAST, CMF_NORMAL).is_err()) {
        let _ = DestroyMenu(hmenu);
        return None;
    }

    let queried = start.elapsed();
    let mut active = ActiveMenu {
        id, icm, icm2, icm3, hmenu, id_first: ID_FIRST, popups: vec![], extra: vec![],
        expanded: std::collections::HashSet::new(),
    };
    let mut items = if primary { Vec::new() } else {
        walk_menu(hmenu, active.icm.as_ref()?, ID_FIRST, &mut active.popups)
    };
    let primary = if primary {
        primary::prepare(paths, selection.as_ref(), &mut items, &mut active.extra)
    } else { vec![] };
    tracing::debug!(id, ?acquired, query = ?(queried - acquired),
        enumerate = ?(start.elapsed() - queried), count = items.len(), "shell menu timing");

    Some((active, items, primary))
}

/// A drive's Shell parent is This PC. The child pointer borrows the
/// parsed absolute PIDL and must stay alive through GetUIObjectOf.
unsafe fn acquire_drive_menu(hwnd: HWND, root: &Path) -> windows::core::Result<IContextMenu> {
    use windows::Win32::UI::Shell::SHBindToParent;
    let wide = to_wide(root.as_os_str());
    let mut absolute = std::ptr::null_mut();
    SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut absolute, 0, None)?;
    let mut child = std::ptr::null_mut();
    let result = SHBindToParent::<IShellFolder>(absolute, Some(&mut child))
        .and_then(|folder| folder.GetUIObjectOf(hwnd, &[child.cast_const()], None));
    CoTaskMemFree(Some(absolute.cast()));
    result
}

/// `SHParseDisplayName(parent)` → `IShellFolder`, parse each child name relative
/// to it, then `GetUIObjectOf(IContextMenu)` over the child PIDL array.
unsafe fn acquire_context_menu(
    hwnd: HWND,
    parent: &Path,
    paths: &[PathBuf],
    primary: bool,
) -> windows::core::Result<(Option<IContextMenu>, Option<IShellItemArray>)> {
    let parent_wide = to_wide(parent.as_os_str());
    let mut parent_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    SHParseDisplayName(
        PCWSTR(parent_wide.as_ptr()),
        None,
        &mut parent_pidl,
        0,
        None,
    )?;

    let folder_res: windows::core::Result<IShellFolder> =
        SHBindToObject(None, parent_pidl, None::<&IBindCtx>);
    CoTaskMemFree(Some(parent_pidl as *const c_void));
    let folder = folder_res?;

    // Parse each file name into a child PIDL relative to the parent folder.
    let mut child_pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(paths.len());
    for p in paths {
        let Some(name) = p.file_name() else { break };
        let name_wide = to_wide(name);
        let mut child: *mut ITEMIDLIST = std::ptr::null_mut();
        let r = folder.ParseDisplayName(
            hwnd,
            None,
            PCWSTR(name_wide.as_ptr()),
            None,
            &mut child,
            std::ptr::null_mut(),
        );
        if r.is_err() || child.is_null() {
            break;
        }
        child_pidls.push(child);
    }

    let apidl: Vec<*const ITEMIDLIST> = child_pidls
        .iter()
        .map(|p| *p as *const ITEMIDLIST)
        .collect();
    // Never offer a command for only the subset that happened to parse.
    let result = if apidl.len() == paths.len() {
        if primary {
            SHCreateShellItemArray(None, &folder, Some(&apidl)).map(|selection| {
                let complete = selection.GetCount().ok() == Some(paths.len() as u32);
                (None, complete.then_some(selection))
            })
        } else {
            folder.GetUIObjectOf(hwnd, &apidl, None).map(|icm| (Some(icm), None))
        }
    } else {
        Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))
    };
    for c in child_pidls {
        CoTaskMemFree(Some(c as *const c_void));
    }
    result
}

/// Lazily enumerate a submenu's children (depth ≥ 2). Returns empty if the menu
/// id is stale or the item has no submenu.
unsafe fn expand_submenu(id: u64, item_id: u32) -> Vec<NativeMenuItem> {
    if (primary::EXTRA_BASE..0x1_0000).contains(&item_id) {
        let menu = WORKER.with(|w| {
            let mut ws = w.borrow_mut();
            let am = ws.as_mut()?.active.as_mut().filter(|am| am.id == id)?;
            let action = am.extra.get((item_id - primary::EXTRA_BASE) as usize)?.clone();
            Some((action, std::mem::take(&mut am.extra)))
        });
        let Some((action, mut extra)) = menu else { return vec![] };
        let children = primary::expand(&action, &mut extra);
        WORKER.with(|w| {
            if let Some(active) = w.borrow_mut().as_mut().and_then(|ws| ws.active.as_mut()) {
                active.extra = extra;
            }
        });
        return children;
    }
    // The drain guard prevents another request from replacing this menu while
    // a dynamic handler pumps messages. Never borrow WORKER during a callback.
    let menu = WORKER.with(|w| {
        let mut ws = w.borrow_mut();
        let am = ws.as_mut()?.active.as_mut().filter(|am| am.id == id)?;
        let index = item_id.checked_sub(POPUP_BASE)? as usize;
        let hsub = *am.popups.get(index)?;
        Some((hsub, am.icm.clone()?, am.icm2.clone(), am.icm3.clone(),
            am.id_first, std::mem::take(&mut am.popups)))
    });
    let Some((hsub, icm, icm2, icm3, first, mut popups)) = menu else { return vec![] };
    let children = super::enumerate::walk_submenu(
        hsub, &icm, icm2.as_ref(), icm3.as_ref(), first, &mut popups,
    );
    WORKER.with(|w| {
        if let Some(active) = w.borrow_mut().as_mut().and_then(|ws| ws.active.as_mut()) {
            active.popups = popups;
        }
    });
    children
}

/// Invoke command `item_id` (offset by `id_first`) at `screen_pt`.
unsafe fn invoke(_hwnd: HWND, id: u64, item_id: u32, screen_pt: (i32, i32)) -> Result<(), String> {
    // Clone the COM handle out under a short borrow; do NOT hold it across the
    // invoke (which re-enters wndproc via the nested loop).
    let cloned = WORKER.with(|w| {
        let ws = w.borrow();
        let am = ws.as_ref().and_then(|s| s.active.as_ref())?;
        if am.id != id {
            return None;
        }
        let extra = item_id.checked_sub(primary::EXTRA_BASE)
            .and_then(|i| am.extra.get(i as usize)).cloned();
        Some((am.icm.clone(), extra))
    });
    let Some((icm, extra)) = cloned else {
        return Err("Menu expired".into());
    };
    if let Some(action) = extra {
        return action.invoke();
    }
    let icm = icm.ok_or_else(|| "Menu expired".to_owned())?;

    // A wrapped/truncated offset would run a *different* command, and an
    // offset > 0xFFFF is read by handlers as a string-verb pointer (AV).
    if item_id > ID_LAST - ID_FIRST {
        return Err("comando fuera de rango".into());
    }
    let verb = make_int_resource(item_id); // command id, not a string verb
    let pt = POINT {
        x: screen_pt.0,
        y: screen_pt.1,
    };
    let mut info = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
        lpVerb: windows::core::PCSTR(verb as *const u8),
        lpVerbW: windows::core::PCWSTR(verb as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: pt,
        ..Default::default()
    };
    icm.InvokeCommand(&mut info as *mut _ as *const _)
        .map_err(|e| e.message().to_string())
}

/// `MAKEINTRESOURCE(id)`: the low word of a pointer is the command offset.
/// Callers must range-check `id` first (see `invoke`).
fn make_int_resource(id: u32) -> usize {
    id as usize
}

/// UTF-16, NUL-terminated, for Win32 wide-string args.
fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_menu_message_defers_to_windows_during_submenu_update() {
        WORKER.with(|worker| {
            let _updating = worker.borrow_mut();
            assert!(menu_handlers().is_none());
        });
        assert!(menu_handlers().is_none());
    }

    /// Explicit opt-in. The installed desktop extensions are queried but no
    /// command, browser, editor or file manager is launched.
    #[test]
    #[ignore = "queries locally installed Windows shell extensions"]
    fn inspect_local_shell_without_invocation() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("fldr-menu-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let files = ["próba ą.css", "new.json", "style.js", "notes.txt", "photo.jpg",
            "sample.zip", "sample.rar", "sample.7z"].map(|s| dir.join(s));
        for path in &files { std::fs::write(path, b"fixture").unwrap(); }
        let folder = dir.join("folder.css");
        std::fs::create_dir(&folder).unwrap();
        let mut selections: Vec<_> = files.iter().map(|f| vec![f.clone()]).collect();
        selections.extend([
            vec![folder.clone()],
            vec![files[0].clone(), files[4].clone()],
            vec![files[0].clone(), files[1].clone()],
            vec![files[5].clone(), files[7].clone()],
        ]);
        let worker = crate::shell_menu::spawn();
        for (i, paths) in selections.into_iter().enumerate() {
            let id = i as u64 + 1;
            let names: Vec<_> = paths.iter().map(|p| p.file_name().unwrap().to_owned()).collect();
            let start = Instant::now();
            worker.send(ShellMenuRequest::Build { id, paths, primary: true });
            let (items, primary) = loop {
                if let Some(ShellMenuEvent::Built { id: seen, items, primary }) = worker.drain_events().pop() {
                    assert_eq!(seen, id);
                    break (items, primary);
                }
                assert!(start.elapsed() < Duration::from_secs(10), "timed out on {names:?}");
                std::thread::sleep(Duration::from_millis(5));
            };
            let promoted: Vec<_> = primary.iter().map(|id| {
                let item = items.iter().find(|it| !matches!(it.kind, super::super::NativeItemKind::Separator)
                    && it.id == *id).expect("missing command");
                assert!(!item.disabled);
                &item.title
            }).collect();
            println!("{names:?} -> {promoted:?} ({:?})", start.elapsed());
            assert!(!items.is_empty());
            assert!(primary.len() <= crate::shell_menu::MAX_PRIMARY);
            if i >= files.len() {
                assert!(!items.iter().any(|it| matches!(it.verb.as_deref(), Some("FLDR.Editor" | "FLDR.Notepad"))));
            }
            worker.send(ShellMenuRequest::Dismiss { id });
        }
        worker.shutdown();
        for path in &files { std::fs::remove_file(path).unwrap(); }
        std::fs::remove_dir(folder).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
