//! A modeless Shell progress window for one accepted WPD copy. The dialog
//! observes the existing worker and can request cancellation. It never owns a
//! device object, starts a copy, or sends events to the inactivity watchdog.
#![allow(unsafe_code)] // Win32 event handles, STA message pump and Shell COM calls are confined here.
use super::{Operation, Request};
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

use windows::{
    core::Result,
    Win32::{
        Foundation::{HANDLE, HWND, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_APARTMENTTHREADED,
            },
            Threading::{CreateEventW, SetEvent, WaitForSingleObject},
        },
        UI::{
            Shell::{
                CLSID_ProgressDialog, IOperationsProgressDialog, PropertiesSystem::PDOPS_CANCELLED,
                OPPROGDLG_DONTDISPLAYLOCATIONS, PDM_INDETERMINATE, PDM_RUN, SPACTION_COPYING,
            },
            WindowsAndMessaging::{
                DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
                MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
            },
        },
    },
};

/// Size is advisory only. Do not follow links, probe remote device paths,
/// or hold up very large uploads just to calculate a percentage.
pub(super) fn totals(request: &Request, stop: &AtomicBool) -> Option<(usize, u64)> {
    use std::os::windows::fs::MetadataExt;
    use std::time::{Duration, Instant};
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let (files, bytes) = match request {
        Request::Upload(paths) => {
            let start = Instant::now();
            let bytes = paths.iter().try_fold(0u64, |sum, path| {
                if stop.load(Ordering::Acquire) || start.elapsed() > Duration::from_millis(300) {
                    return None;
                }
                let meta = path.symlink_metadata().ok()?;
                if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                    return None;
                }
                sum.checked_add(meta.len())
            })?;
            (paths.len(), bytes)
        }
        Request::Download(items, _) => {
            let bytes = items.iter().try_fold(0u64, |sum, item| {
                if item.storage || item.folder {
                    return None;
                }
                sum.checked_add(item.size?)
            })?;
            (items.len(), bytes)
        }
        _ => return None,
    };
    (bytes > 0).then_some((files, bytes))
}

#[derive(Default)]
struct Counts {
    files: AtomicUsize,
    bytes: AtomicU64,
    #[cfg(test)]
    window: std::sync::atomic::AtomicIsize,
}

pub(super) struct Dialog {
    done: Option<Arc<OwnedHandle>>,
    counts: Arc<Counts>,
}

impl Dialog {
    pub(super) fn start(owner: Option<isize>, op: Arc<Operation>) -> Self {
        let counts = Arc::new(Counts::default());
        // A manual-reset event wakes both the startup delay and the STA pump.
        // Dropping the UI guard never waits for Shell or for a blocked driver.
        let done = unsafe { CreateEventW(None, true, false, None) }
            .map(|event| Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) }))
            .map_err(|e| tracing::warn!(?e, "Could not create device progress event"))
            .ok();
        if let Some(event) = done.clone() {
            let counts = counts.clone();
            let task = thread::Builder::new()
                .name("FLDR device progress".into())
                .spawn(move || {
                    let done = HANDLE(event.as_raw_handle());
                    if unsafe { WaitForSingleObject(done, 200) } != WAIT_TIMEOUT
                        || op.stop.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if let Err(e) = run(owner, done, &op, &counts) {
                        tracing::warn!(
                            ?e,
                            "Shell progress unavailable, retaining in-pane progress"
                        );
                    }
                });
            if let Err(e) = task {
                tracing::warn!(?e, "Could not start device progress thread");
            }
        }
        Self { done, counts }
    }

    pub(super) fn update(&self, files: usize, bytes: u64) {
        self.counts.files.store(files, Ordering::Relaxed);
        self.counts.bytes.store(bytes, Ordering::Release);
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        if let Some(event) = &self.done {
            unsafe {
                let _ = SetEvent(HANDLE(event.as_raw_handle()));
            }
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Started(IOperationsProgressDialog);
impl Drop for Started {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.StopProgressDialog();
        }
    }
}

// Byte transfer can finish before device read-back or local publication.
// Switch to a marquee while verifying. Only the worker can report success.
fn percent(files: usize, bytes: u64, total_files: usize, total_bytes: u64) -> Option<u64> {
    (files < total_files && bytes < total_bytes)
        .then(|| (u128::from(bytes) * 100 / u128::from(total_bytes)) as u64)
}

fn run(owner: Option<isize>, done: HANDLE, op: &Operation, counts: &Counts) -> Result<()> {
    // All COM calls, including shutdown and release, stay on this STA.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let dialog: IOperationsProgressDialog =
            CoCreateInstance(&CLSID_ProgressDialog, None, CLSCTX_INPROC_SERVER)?;
        if WaitForSingleObject(done, 0) != WAIT_TIMEOUT || op.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        // Session-scoped WPD IDs are not Shell parsing names. Do not fabricate
        // locations or offer pause/undo, neither of which the worker supports.
        dialog.StartProgressDialog(
            HWND(owner.unwrap_or_default() as *mut _),
            OPPROGDLG_DONTDISPLAYLOCATIONS.0 as u32,
        )?;
        let started = Started(dialog);
        let dialog = &started.0;
        dialog.SetOperation(SPACTION_COPYING)?;
        #[cfg(test)]
        {
            use windows::{core::Interface, Win32::System::Ole::IOleWindow};
            if let Ok(window) = dialog.cast::<IOleWindow>().and_then(|w| w.GetWindow()) {
                counts.window.store(window.0 as isize, Ordering::Release);
            }
        }
        let mut previous = None;
        let mut mode = None;
        while !op.stop.load(Ordering::Acquire) {
            if dialog.GetOperationStatus()? == PDOPS_CANCELLED {
                op.cancel();
                break;
            }
            let bytes = counts.bytes.load(Ordering::Acquire);
            let files = counts.files.load(Ordering::Relaxed);
            let totals = op.totals.get().copied();
            if previous != Some((files, bytes, totals)) {
                previous = Some((files, bytes, totals));
                let progress = totals
                    .and_then(|(n, size)| percent(files, bytes, n, size).map(|p| (p, n, size)));
                let next = if progress.is_some() {
                    PDM_RUN.0
                } else {
                    PDM_RUN.0 | PDM_INDETERMINATE.0
                };
                if mode != Some(next) {
                    dialog.SetMode(next as u32)?;
                    mode = Some(next);
                }
                if let Some((points, n, size)) = progress {
                    dialog.UpdateProgress(points, 100, bytes, size, files as u64, n as u64)?;
                }
            }
            match MsgWaitForMultipleObjectsEx(Some(&[done]), 80, QS_ALLINPUT, MWMO_INPUTAVAILABLE) {
                WAIT_OBJECT_0 => break,
                WAIT_FAILED => return Err(windows::core::Error::from_win32()),
                WAIT_TIMEOUT => continue,
                _ => {}
            }
            // Bound the pump so a busy message queue cannot starve cancellation.
            let mut msg = MSG::default();
            for _ in 0..32 {
                if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::{
            GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
        },
    };

    #[test]
    fn upload_totals_require_known_regular_files_and_respect_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("one"), dir.path().join("two")];
        std::fs::write(&paths[0], [0; 100]).unwrap();
        std::fs::write(&paths[1], [0; 156]).unwrap();
        let stop = AtomicBool::new(false);
        let request = Request::Upload(paths.to_vec());
        assert_eq!(totals(&request, &stop), Some((2, 256)));
        assert_eq!(
            totals(&Request::Upload(vec![dir.path().into()]), &stop),
            None
        );
        assert_eq!(
            totals(&Request::Upload(vec![dir.path().join("missing")]), &stop),
            None
        );
        stop.store(true, Ordering::Release);
        assert_eq!(totals(&request, &stop), None);
    }

    #[test]
    fn byte_totals_never_signal_verified_completion() {
        assert_eq!(percent(0, 1, 1, 4), Some(25));
        assert_eq!(percent(0, u64::MAX - 1, 1, u64::MAX), Some(99));
        assert_eq!(percent(0, 0, 1, 0), None);
        assert_eq!(percent(0, 4, 1, 4), None);
        assert_eq!(percent(0, 5, 1, 4), None);
        assert_eq!(percent(1, 4, 1, 4), None);
    }

    fn wait_for(condition: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(8);
        while !condition() {
            assert!(
                Instant::now() < limit,
                "native progress condition timed out"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    #[ignore = "opens a Windows Shell progress dialog for a simulated copy and verification"]
    fn native_copy_window_progress_and_verification() {
        let op = Operation::new(&Default::default(), false);
        op.totals.set((4, 100_000_000)).unwrap();
        let dialog = Dialog::start(None, op.clone());
        let hwnd = || HWND(dialog.counts.window.load(Ordering::Acquire) as *mut _);
        wait_for(|| !hwnd().0.is_null() && unsafe { IsWindowVisible(hwnd()).as_bool() });
        let window = hwnd();
        // Give an external observer time to sample the real progress control.
        for percent in [0, 25, 50, 75, 99, 100] {
            dialog.update((percent / 25).min(3) as usize, percent * 1_000_000);
            thread::sleep(Duration::from_millis(850));
            assert!(unsafe { IsWindowVisible(window).as_bool() });
            assert!(!op.stop.load(Ordering::Acquire));
        }
        drop(dialog);
        wait_for(|| unsafe { !IsWindowVisible(window).as_bool() });
        assert!(!op.stop.load(Ordering::Acquire));
    }

    #[test]
    #[ignore = "opens Windows Shell progress dialogs for simulated transfers"]
    fn native_copy_window_cancel_and_teardown() {
        for totals in [Some((2, 4096)), None] {
            let op = Operation::new(&Default::default(), false);
            if let Some(t) = totals {
                op.totals.set(t).unwrap();
            }
            let dialog = Dialog::start(None, op.clone());
            dialog.update(1, 2048);
            let hwnd = || HWND(dialog.counts.window.load(Ordering::Acquire) as *mut _);
            wait_for(|| !hwnd().0.is_null() && unsafe { IsWindowVisible(hwnd()).as_bool() });
            let window = hwnd();
            if totals.is_some() {
                // A stalled operation emits no further worker events.
                unsafe {
                    let mut pid = 0;
                    GetWindowThreadProcessId(window, Some(&mut pid));
                    assert_eq!(pid, std::process::id());
                    PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)).unwrap();
                }
                wait_for(|| op.stop.load(Ordering::Acquire));
            }
            drop(dialog);
            wait_for(|| unsafe { !IsWindowVisible(window).as_bool() });
            assert_eq!(op.stop.load(Ordering::Acquire), totals.is_some());
        }
    }
}
