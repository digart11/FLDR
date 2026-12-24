//! Complete a Windows "show in folder" handoff. The folder verb itself
//! carries no filename. A caller can find this short-lived Shell view by
//! its absolute folder PIDL and send us a relative PIDL via SelectItem.
//! COM, all PIDLs and the invisible windows stay on one dedicated STA.
#![allow(unsafe_code)] // Win32 Shell interfaces and borrowed PIDLs are confined here.

#[cfg(test)]
mod tests;
mod view;

use std::{
    cell::Cell,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
    rc::Rc,
    time::{Duration, Instant},
};
use windows::{
    core::{w, Result, HSTRING, PCWSTR},
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, HWND, WAIT_FAILED, WAIT_TIMEOUT},
        Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK},
        Storage::FileSystem::GetDriveTypeW,
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
                IDispatch, CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            },
            Threading::GetCurrentThreadId,
            Variant::{InitVariantFromBuffer, VARIANT},
        },
        UI::{
            Shell::{
                Common::ITEMIDLIST, ILCombine, ILCreateFromPathW, ILFindLastID, ILGetSize,
                IShellWindows, SHGetDesktopFolder, SHGetNameFromIDList, SHParseDisplayName,
                ShellWindows, SIGDN_FILESYSPATH, SVSI_DESELECTOTHERS, SVSI_EDIT,
                SVSI_ENSUREVISIBLE, SVSI_FOCUSED, SVSI_SELECT, SWC_BROWSER,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, MsgWaitForMultipleObjectsEx,
                PeekMessageW, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
};

const LIFETIME: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_millis(200);

pub(super) struct Pending {
    pub(super) items: flume::Receiver<PathBuf>,
    pub(super) until: Instant,
}

pub(super) fn start(folder: &Path) -> Option<Pending> {
    if cfg!(feature = "conversion-lab")
        || crate::benchmark_root().is_some()
        || !matches!(folder.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || !fldr_win_space::integration::owns_folder_verbs().unwrap_or(false)
    {
        return None;
    }
    let folder = folder.to_owned();
    let (sender, items) = flume::bounded(16);
    let until = Instant::now() + LIFETIME;
    std::thread::Builder::new()
        .name("fldr-shell-selection".into())
        .spawn(move || {
            // Never resolve mapped drives or call a Shell extension on the UI thread.
            if !local_drive(&folder) {
                return;
            }
            let _ = fldr_core::util::guard::contain("shell-selection", || {
                let sta = Apartment::enter()?;
                let state = Rc::new(Selection::new(folder, sender, until));
                let windows = register(&sta, &state)?;
                pump(&state);
                drop(windows);
                Ok::<_, windows::core::Error>(())
            });
        })
        .ok()?;
    // Allow the STA to finish revoking before a forwarding process exits.
    Some(Pending {
        items,
        until: until + Duration::from_millis(500),
    })
}

fn local_drive(folder: &Path) -> bool {
    let Some(Component::Prefix(p)) = folder.components().next() else {
        return false;
    };
    let Prefix::Disk(letter) = p.kind() else {
        return false;
    };
    let drive = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    // DRIVE_REMOVABLE, DRIVE_FIXED and DRIVE_RAMDISK.
    folder.has_root() && matches!(unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) }, 2 | 3 | 6)
}

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).ok()? };
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Pidl(*mut ITEMIDLIST);
impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}
impl Pidl {
    fn new(raw: *mut ITEMIDLIST) -> Result<Self> {
        if raw.is_null() {
            return Err(E_INVALIDARG.into());
        }
        Ok(Self(raw))
    }

    fn bytes(&self) -> &[u8] {
        // All owned PIDLs come from Shell allocation APIs. Include the terminator.
        unsafe { std::slice::from_raw_parts(self.0.cast(), ILGetSize(Some(self.0)) as usize) }
    }

    fn variant(&self) -> Result<VARIANT> {
        let bytes = self.bytes();
        // The 0.61 bindings own and clear the returned byte-array variant.
        unsafe { InitVariantFromBuffer(bytes.as_ptr().cast(), bytes.len() as u32) }
    }

    fn path(&self) -> Result<PathBuf> {
        unsafe {
            let name = SHGetNameFromIDList(self.0, SIGDN_FILESYSPATH)?;
            if name.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let path = OsString::from_wide(name.as_wide());
            CoTaskMemFree(Some(name.0.cast()));
            Ok(path.into())
        }
    }
}

// Firefox uses ILCreateFromPathW. Under Downloads and other Known Folders,
// the desktop and filesystem parsers may produce different namespace roots.
// The Shell's lookup can depend on that representation, even for one path.
fn locations(folder: &Path) -> Vec<Pidl> {
    let name = HSTRING::from(folder.as_os_str());
    let mut locations: Vec<Pidl> = Vec::new();
    let mut remember = |raw| {
        if let Ok(id) = Pidl::new(raw) {
            if !locations.iter().any(|old| old.bytes() == id.bytes()) {
                locations.push(id);
            }
        }
    };
    unsafe {
        remember(ILCreateFromPathW(&name));
        let mut raw = null_mut();
        if SHParseDisplayName(&name, None, &mut raw, 0, None).is_ok() {
            remember(raw);
        }
        if let Ok(desktop) = SHGetDesktopFolder() {
            let mut raw = null_mut();
            if desktop
                .ParseDisplayName(
                    HWND::default(),
                    None::<&IBindCtx>,
                    &name,
                    None,
                    &mut raw,
                    null_mut(),
                )
                .is_ok()
            {
                remember(raw);
            }
        }
    }
    locations
}

struct Selection {
    folder: PathBuf,
    sender: flume::Sender<PathBuf>,
    until: Instant,
    last: Cell<Option<Instant>>,
}

impl Selection {
    fn new(folder: PathBuf, sender: flume::Sender<PathBuf>, until: Instant) -> Self {
        Self {
            folder,
            sender,
            until,
            last: Cell::new(None),
        }
    }

    fn expires(&self) -> Instant {
        self.last
            .get()
            .map_or(self.until, |at| (at + SETTLE).min(self.until))
    }

    // The callback borrows a single child PIDL only until SelectItem returns.
    // Resolve it against this specific registration, then send just a PathBuf.
    unsafe fn select(&self, parent: &Pidl, child: *const ITEMIDLIST, flags: u32) -> Result<()> {
        let intent = (SVSI_SELECT.0 | SVSI_FOCUSED.0 | SVSI_ENSUREVISIBLE.0 | SVSI_EDIT.0) as u32;
        if child.is_null() || flags & intent == 0 {
            return Ok(());
        }
        if Instant::now() >= self.expires() {
            return Err(E_FAIL.into());
        }
        // A single-file reveal takes the first item. A new selection can
        // replace it while the caller is still connected to this same view.
        if self.last.get().is_some() && flags & SVSI_DESELECTOTHERS.0 as u32 == 0 {
            return Ok(());
        }
        if ILFindLastID(child).cast_const() != child || ILGetSize(Some(child)) <= 2 {
            return Err(E_INVALIDARG.into());
        }
        let prior = self.last.get();
        let absolute = Pidl::new(ILCombine(Some(parent.0), Some(child)))?;
        let path = absolute.path()?;
        let Some(name) = path.file_name() else {
            return Err(E_INVALIDARG.into());
        };
        if path.parent() != Some(self.folder.as_path()) || name.as_encoded_bytes().contains(&b':') {
            return Err(E_INVALIDARG.into());
        }
        // Resolving a Shell display name can pump a nested SelectItem.
        // Do not let a suspended outer callback override the newer request.
        if self.last.get() != prior {
            return Ok(());
        }
        if Instant::now() >= self.expires() {
            return Err(E_FAIL.into());
        }
        self.sender
            .try_send(path)
            .map_err(|_| windows::core::Error::from(E_FAIL))?;
        self.last.set(Some(Instant::now()));
        Ok(())
    }
}

struct Registration {
    shell: IShellWindows,
    window: HWND,
    pending: Option<i32>,
    live: Option<i32>,
    dispatch: IDispatch,
}
impl Drop for Registration {
    fn drop(&mut self) {
        unsafe {
            if let Some(id) = self.live {
                let _ = self.shell.Revoke(id);
            }
            if let Some(id) = self.pending.filter(|id| Some(*id) != self.live) {
                let _ = self.shell.Revoke(id);
            }
            let _ = DestroyWindow(self.window);
        }
    }
}

fn register(_apartment: &Apartment, state: &Rc<Selection>) -> Result<Vec<Registration>> {
    let shell: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)? };
    let mut active = Vec::new();
    for pidl in locations(&state.folder) {
        if Instant::now() >= state.until {
            break;
        }
        if let Ok(entry) = attach(shell.clone(), pidl, state) {
            active.push(entry);
        }
    }
    if active.is_empty() {
        return Err(E_FAIL.into());
    }
    Ok(active)
}

fn attach(shell: IShellWindows, pidl: Pidl, state: &Rc<Selection>) -> Result<Registration> {
    let location = pidl.variant()?;
    let root = VARIANT::default();
    unsafe {
        // A real, invisible top-level HWND is required by the Shell window
        // collection. Use a system class and never show or activate it.
        let window = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!("FLDR"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )?;
        let cloak = 1i32;
        let _ = DwmSetWindowAttribute(window, DWMWA_CLOAK, (&raw const cloak).cast(), 4);
        let weak = Rc::downgrade(state);
        let dispatch = view::dispatch(window, move |child, flags| {
            let state = weak
                .upgrade()
                .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            state.select(&pidl, child, flags)
        });
        let mut lease = Registration {
            shell,
            window,
            pending: None,
            live: None,
            dispatch,
        };
        // All failure exits now revoke whichever cookies were issued.
        lease.pending = Some(lease.shell.RegisterPending(
            GetCurrentThreadId() as i32,
            &location,
            &root,
            SWC_BROWSER,
        )?);
        let live = lease
            .shell
            .Register(&lease.dispatch, window.0 as i32, SWC_BROWSER)?;
        lease.live = Some(live);
        lease.shell.OnNavigate(live, &location)?;
        Ok(lease)
    }
}

fn pump(state: &Selection) {
    let mut message = MSG::default();
    loop {
        if Instant::now() >= state.expires() {
            return;
        }
        unsafe {
            if PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    return;
                }
                DispatchMessageW(&message);
                continue;
            }
            // PeekMessage can itself dispatch a sent COM call. Re-read the
            // deadline before sleeping. No timer or permanent polling loop.
            let left = state.expires().saturating_duration_since(Instant::now());
            let ms = left.as_millis() as u32;
            if ms == 0 {
                return;
            }
            match MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) {
                WAIT_TIMEOUT | WAIT_FAILED => return,
                _ => {}
            }
        }
    }
}
