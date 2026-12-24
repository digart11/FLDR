use super::*;
use std::{fs, time::SystemTime};
use windows::core::Interface;
use windows::Win32::{
    System::Com::IServiceProvider,
    UI::{
        Shell::{IShellView, IWebBrowserApp, SWFO_NEEDDISPATCH},
        WindowsAndMessaging::IsWindowVisible,
    },
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let folder = std::env::temp_dir().join(format!(
            "FLDR Łódź {}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }
    fn file(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, b"disposable").unwrap();
        path
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn firefox_id(path: &Path) -> Pidl {
    Pidl::new(unsafe { ILCreateFromPathW(&HSTRING::from(path.as_os_str())) }).unwrap()
}

fn flags() -> u32 {
    (SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_ENSUREVISIBLE.0 | SVSI_FOCUSED.0) as u32
}

#[test]
fn only_local_drive_folders_are_candidates() {
    assert!(!local_drive(Path::new(r"\\server\share\Downloads")));
    assert!(!local_drive(Path::new(r"\\?\UNC\server\share\Downloads")));
    assert!(!local_drive(Path::new(r"D:relative")));
    assert!(!local_drive(Path::new("Downloads")));
}

#[test]
fn shell_child_must_belong_to_the_requested_folder_and_have_selection_intent() -> Result<()> {
    let _sta = Apartment::enter()?;
    let dir = Fixture::new();
    let a = dir.file("zażółć, 50% & 1.css");
    let b = dir.file("nowy dokument 2.txt");
    let first = firefox_id(&a);
    let second = firefox_id(&b);
    let ids = locations(&dir.0);
    assert!(!ids.is_empty());
    assert_eq!(ids[0].bytes(), firefox_id(&dir.0).bytes());
    for parent in &ids {
        assert_eq!(parent.path()?, dir.0);
        let (tx, rx) = flume::bounded(2);
        let state = Selection::new(dir.0.clone(), tx, Instant::now() + LIFETIME);
        unsafe {
            let one = ILFindLastID(first.0);
            let two = ILFindLastID(second.0);
            state.select(parent, one, 0)?;
            state.select(parent, one, SVSI_DESELECTOTHERS.0 as u32)?;
            state.select(parent, std::ptr::null(), flags())?;
            assert!(state.select(parent, first.0, flags()).is_err());
            assert!(rx.is_empty());
            state.select(parent, one, flags())?;
            assert_eq!(rx.try_recv().unwrap(), a);
            state.select(parent, two, SVSI_SELECT.0 as u32)?;
            assert!(rx.is_empty());
            state.select(parent, two, flags())?;
            assert_eq!(rx.try_recv().unwrap(), b);
            assert!(state.expires() < state.until);
            state.last.set(Some(Instant::now() - SETTLE));
            assert!(state.select(parent, one, flags()).is_err());
            assert!(rx.is_empty());
        }
    }
    Ok(())
}

#[test]
fn idle_sta_pump_expires_without_messages() -> Result<()> {
    let _sta = Apartment::enter()?;
    let (tx, _rx) = flume::bounded(1);
    let start = Instant::now();
    let state = Selection::new(PathBuf::new(), tx, start + Duration::from_millis(35));
    pump(&state);
    assert!(start.elapsed() >= Duration::from_millis(25));
    assert!(start.elapsed() < Duration::from_secs(2));
    Ok(())
}

/// Explicit integration check. Do not call SHOpenFolderAndSelectItems here:
/// a missing registration could open a visible Explorer window. Resolve only
/// this private fixture and check the exact HWND before calling the view.
#[test]
#[ignore = "temporary IShellWindows registration for a disposable folder"]
fn shell_collection_round_trip_from_another_apartment_and_revoke() -> Result<()> {
    let _client_sta = Apartment::enter()?;
    let dir = Fixture::new();
    let folder = dir.0.clone();
    let file = dir.file("Zażółć gęślą, 50% & test.txt");
    let item = firefox_id(&file);
    let shell: IShellWindows = unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)? };
    let lookup = |id: &Pidl| -> Result<(i32, IDispatch)> {
        let mut handle = 0;
        let location = id.variant()?;
        let dispatch = unsafe {
            shell.FindWindowSW(
                &location,
                &VARIANT::default(),
                SWC_BROWSER,
                &mut handle,
                SWFO_NEEDDISPATCH,
            )?
        };
        Ok((handle, dispatch))
    };
    let locations = locations(&dir.0);
    assert!(!locations.is_empty());
    assert!(locations.iter().all(|id| lookup(id).is_err()));
    let (tx, rx) = flume::bounded(3);
    let (ready, signal) = flume::bounded(1);
    let worker = std::thread::spawn(move || -> Result<()> {
        let sta = Apartment::enter()?;
        let state = Rc::new(Selection::new(folder, tx, Instant::now() + LIFETIME));
        let leases = register(&sta, &state)?;
        let handles = leases
            .iter()
            .map(|w| {
                assert!(!unsafe { IsWindowVisible(w.window) }.as_bool());
                w.window.0 as i32
            })
            .collect::<Vec<_>>();
        let _ = ready.send(handles);
        pump(&state);
        drop(leases);
        Ok(())
    });
    let result = (|| -> Result<()> {
        let Ok(handles) = signal.recv_timeout(LIFETIME) else {
            return Err(E_FAIL.into());
        };
        eprintln!(
            "{} distinct PIDL(s), {} hidden registration(s)",
            locations.len(),
            handles.len()
        );
        for id in &locations {
            let (hwnd, _) = lookup(id)?;
            if !handles.contains(&hwnd) {
                return Err(E_FAIL.into());
            }
        }
        let (hwnd, dispatch) = lookup(&firefox_id(&dir.0))?;
        if !handles.contains(&hwnd) {
            return Err(E_FAIL.into());
        }
        unsafe {
            let browser: IWebBrowserApp = dispatch.cast()?;
            if browser.HWND()?.0 as i32 != hwnd {
                return Err(E_FAIL.into());
            }
            let provider: IServiceProvider = browser.Document()?.cast()?;
            let selected: IShellView = provider.QueryService(&IShellView::IID)?;
            if selected.GetWindow()?.0 as i32 != hwnd {
                return Err(E_FAIL.into());
            }
            selected.SelectItem(ILFindLastID(item.0), flags())?;
        }
        Ok(())
    })();
    worker.join().unwrap()?;
    result?;
    assert_eq!(rx.try_recv().unwrap(), file);
    assert!(rx.is_disconnected());
    assert!(locations.iter().all(|id| lookup(id).is_err()));
    assert_eq!(fs::read(file).unwrap(), b"disposable");
    Ok(())
}
