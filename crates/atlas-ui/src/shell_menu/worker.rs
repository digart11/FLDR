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
    IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, SHBindToObject, SHParseDisplayName,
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

use super::enumerate::{walk_menu, ID_FIRST, ID_LAST};
use super::{NativeMenuItem, ShellMenuEvent, ShellMenuRequest, WorkerQueues, WM_ATLAS_SHELLMENU};

/// The live shell context menu and its backing COM objects. `Drop` frees the
/// HMENU; the `IContextMenu*` are released by their own refcounts.
pub(crate) struct ActiveMenu {
    pub id: u64,
    pub icm: IContextMenu,
    pub icm2: Option<IContextMenu2>,
    pub icm3: Option<IContextMenu3>,
    pub hmenu: HMENU,
    pub id_first: u32,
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
        let class_name = w!("AtlasShellMenuWorker");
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
            w!("atlas-shell-menu"),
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

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_ATLAS_SHELLMENU => {
            drain_requests(hwnd);
            return LRESULT(0);
        }
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR => {
            // Forward to dynamic-menu handlers (Open with, Send to, …). Read-only
            // borrow: safe even during a nested invoke loop.
            let handled = WORKER.with(|w| {
                let ws = w.borrow();
                let am = ws.as_ref().and_then(|s| s.active.as_ref())?;
                if let Some(icm3) = &am.icm3 {
                    let mut res = LRESULT(0);
                    if icm3
                        .HandleMenuMsg2(msg, wparam, lparam, Some(&mut res))
                        .is_ok()
                    {
                        return Some(res);
                    }
                }
                if let Some(icm2) = &am.icm2 {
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
                    // Real requests jump ahead of background prewarming.
                    let pos = queues.requests.iter()
                        .position(|r| !matches!(r, ShellMenuRequest::Prewarm { .. }))
                        .unwrap_or(0);
                    queues.requests.remove(pos)
                })
        });
        let Some(req) = req else { break };
        // Runs inside the wndproc, where an escaping panic always aborts. A
        // misbehaving shell extension costs one menu, not the process.
        let build_id = match &req {
            ShellMenuRequest::Build { id, .. } => Some(*id),
            _ => None,
        };
        let outcome = atlas_core::util::guard::contain("shell-menu", || unsafe { process(hwnd, req) });
        if let (Err(_), Some(id)) = (outcome, build_id) {
            push_event(ShellMenuEvent::Built { id, items: vec![] });
        }
    }
}

unsafe fn process(hwnd: HWND, req: ShellMenuRequest) {
    match req {
        ShellMenuRequest::Build { id, paths } => match build_menu(hwnd, id, &paths) {
            Some((am, items)) => {
                set_active(am);
                push_event(ShellMenuEvent::Built { id, items });
            }
            None => push_event(ShellMenuEvent::Built { id, items: vec![] }),
        },
        ShellMenuRequest::ExpandSubmenu { id, item_id } => {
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
        ShellMenuRequest::Prewarm { path } => {
            let _ = build_menu(hwnd, 0, &[path]);
        }
        ShellMenuRequest::Dismiss { id } => {
            WORKER.with(|w| {
                let mut ws = w.borrow_mut();
                if let Some(s) = ws.as_mut() {
                    if s.active.as_ref().is_some_and(|a| a.id == id) {
                        s.active = None; // Drop → DestroyMenu
                    }
                }
            });
        }
    }
}

/// Replace the live menu, dropping (and destroying) any previous one.
fn set_active(am: ActiveMenu) {
    WORKER.with(|w| {
        if let Some(s) = w.borrow_mut().as_mut() {
            s.active = Some(am);
        }
    });
}

/// Acquire the `IContextMenu` for `paths`, query it into a fresh popup HMENU,
/// and enumerate the result. Returns `None` for cross-parent or virtual paths.
unsafe fn build_menu(
    hwnd: HWND,
    id: u64,
    paths: &[PathBuf],
) -> Option<(ActiveMenu, Vec<NativeMenuItem>)> {
    if paths.is_empty() {
        return None;
    }
    let start = std::time::Instant::now();
    let icm = if paths.len() == 1 && atlas_core::cleanup::is_drive_root(&paths[0]) {
        acquire_drive_menu(hwnd, &paths[0]).ok()?
    } else {
        let parent = paths[0].parent()?;
        if paths.iter().any(|p| p.parent() != Some(parent)) {
            return None;
        }
        acquire_context_menu(hwnd, parent, paths).ok()?
    };
    let icm2 = icm.cast::<IContextMenu2>().ok();
    let icm3 = icm.cast::<IContextMenu3>().ok();

    use windows::Win32::UI::WindowsAndMessaging::CreatePopupMenu;
    let hmenu = CreatePopupMenu().ok()?;
    let acquired = start.elapsed();
    let hr = icm.QueryContextMenu(hmenu, 0, ID_FIRST, ID_LAST, CMF_NORMAL);
    if hr.is_err() {
        let _ = DestroyMenu(hmenu);
        return None;
    }

    let queried = start.elapsed();
    // ID zero is reserved for throwaway handler warmup.
    let items = if id == 0 { Vec::new() } else { walk_menu(hmenu, &icm, ID_FIRST) };
    tracing::debug!(id, ?acquired, query = ?(queried - acquired),
        enumerate = ?(start.elapsed() - queried), count = items.len(), "shell menu timing");

    Some((
        ActiveMenu {
            id,
            icm,
            icm2,
            icm3,
            hmenu,
            id_first: ID_FIRST,
        },
        items,
    ))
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
) -> windows::core::Result<IContextMenu> {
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
        let Some(name) = p.file_name() else { continue };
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
        if r.is_ok() && !child.is_null() {
            child_pidls.push(child);
        }
    }
    if child_pidls.is_empty() {
        return Err(windows::core::Error::from_win32());
    }

    let apidl: Vec<*const ITEMIDLIST> = child_pidls
        .iter()
        .map(|p| *p as *const ITEMIDLIST)
        .collect();
    let icm: windows::core::Result<IContextMenu> = folder.GetUIObjectOf(hwnd, &apidl, None);
    for c in child_pidls {
        CoTaskMemFree(Some(c as *const c_void));
    }
    icm
}

/// Lazily enumerate a submenu's children (depth ≥ 2). Returns empty if the menu
/// id is stale or the item has no submenu.
unsafe fn expand_submenu(id: u64, item_id: u32) -> Vec<NativeMenuItem> {
    WORKER.with(|w| {
        let ws = w.borrow();
        let Some(am) = ws.as_ref().and_then(|s| s.active.as_ref()) else {
            return vec![];
        };
        if am.id != id {
            return vec![];
        }
        // Find the submenu HMENU for `item_id` by walking the tree.
        let Some(hsub) = find_submenu(am.hmenu, am.id_first + item_id) else {
            return vec![];
        };
        super::enumerate::walk_submenu(
            hsub,
            &am.icm,
            am.icm2.as_ref(),
            am.icm3.as_ref(),
            am.id_first,
        )
    })
}

/// Depth-first search for the submenu HMENU owned by command `id`.
unsafe fn find_submenu(hmenu: HMENU, target_id: u32) -> Option<HMENU> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemInfoW, MENUITEMINFOW, MIIM_ID, MIIM_SUBMENU,
    };
    let count = GetMenuItemCount(Some(hmenu));
    for i in 0..count {
        let mut info = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_ID | MIIM_SUBMENU,
            ..Default::default()
        };
        if GetMenuItemInfoW(hmenu, i as u32, true, &mut info).is_err() {
            continue;
        }
        if !info.hSubMenu.is_invalid() {
            if info.wID == target_id {
                return Some(info.hSubMenu);
            }
            if let Some(found) = find_submenu(info.hSubMenu, target_id) {
                return Some(found);
            }
        }
    }
    None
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
        Some((am.icm.clone(), am.id_first))
    });
    let Some((icm, id_first)) = cloned else {
        return Err("menú expirado".into());
    };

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
    let _ = id_first; // item_id is already the 0-based offset into id_first..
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
