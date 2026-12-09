//! Private fixtures by default. Explicit live-bin tests restore their own items.
use super::*;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("fldr-recycle-unit-{}-{}", std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&root).unwrap(); Self(root)
    }
    fn path(&self, name: &str) -> PathBuf { self.0.join(name) }
    fn metadata(&self) -> File {
        OpenOptions::new().read(true).write(true).create_new(true)
            .access_mode(0x80000000 | 0x40000000 | DELETE_ACCESS).share_mode(1)
            .open(self.path("private-metadata")).unwrap()
    }
}
impl Drop for Fixture { fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); } }

fn private_batch(fixture: &Fixture, capacity: u64) -> RecycleBatch {
    let path = fixture.path("private-bin");
    fs::create_dir(&path).unwrap();
    let (letter, _) = ordinary_path(&path).unwrap();
    let mut batch = RecycleBatch::new(true, &AtomicBool::new(false));
    assert!(batch._lock.is_some());
    batch.bins.insert(letter, Some(Bin {
        path, _pins: Vec::new(), remaining: AtomicU64::new(capacity), usable: AtomicBool::new(true),
    }));
    batch
}

fn restore_receipts(items: Vec<atlas_model::undo::RecycledItem>) {
    let mut originals = DirectoryPins::default();
    let mut bins = DirectoryPins::default();
    for item in items {
        assert!(restore_recycled(&item, &mut originals, &mut bins).unwrap().is_none());
    }
}

#[test]
fn recycle_lock_serializes_processes() {
    const CHILD: &str = "FLDR_TEST_RECYCLE_LOCK_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        let key = root.file_name().unwrap().to_str().unwrap();
        let name = HSTRING::from(format!(r"Global\FLDRNativeRecycle-{key}"));
        let probe = unsafe { CreateMutexW(None, false, &name) }.unwrap();
        let result = unsafe { WaitForSingleObject(probe, 0) };
        if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
            unsafe { let _ = ReleaseMutex(probe); }
        }
        unsafe { let _ = CloseHandle(probe); }
        assert_eq!(result, WAIT_TIMEOUT, "the other process must own the mutex");
        fs::write(root.join("waiting"), b"").unwrap();
        let _lock = RecycleLock::acquire(key, &AtomicBool::new(false)).unwrap();
        fs::write(root.join("entered"), b"").unwrap();
        return;
    }

    let fixture = Fixture::new();
    let key = fixture.0.file_name().unwrap().to_str().unwrap();
    let lock = RecycleLock::acquire(key, &AtomicBool::new(false)).unwrap();
    let (_, test_module) = module_path!().split_once("::").unwrap();
    let test_name = format!("{test_module}::recycle_lock_serializes_processes");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test_name])
        .env(CHILD, &fixture.0).spawn().unwrap();
    let start = Instant::now();
    while !fixture.path("waiting").exists() && child.try_wait().unwrap().is_none()
        && start.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::yield_now();
    }
    let was_waiting = fixture.path("waiting").exists() && !fixture.path("entered").exists();
    drop(lock);
    assert!(child.wait().unwrap().success());
    assert!(was_waiting && fixture.path("entered").exists());
}

#[test]
fn recycle_cancel_interrupts_wait_for_existing_owner() {
    let fixture = Fixture::new();
    let key = fixture.0.file_name().unwrap().to_str().unwrap();
    let owner = RecycleLock::acquire(key, &AtomicBool::new(false)).unwrap();
    let cancel = AtomicBool::new(false);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let result = RecycleLock::acquire(key, &cancel);
            tx.send(result.err().map(|error| error.kind())).unwrap();
        });
        let blocked = rx.recv_timeout(std::time::Duration::from_millis(150));
        cancel.store(true, Ordering::Relaxed);
        let result = rx.recv_timeout(std::time::Duration::from_secs(3));
        drop(owner);
        assert!(matches!(blocked, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
        assert_eq!(result.unwrap(), Some(io::ErrorKind::Interrupted));
    });
}

#[test]
fn serial_batch_cancellation_keeps_completed_undo_and_leaves_other_roots() {
    let fixture = Fixture::new();
    let paths = [fixture.path("first"), fixture.path("cancelled"), fixture.path("unstarted")];
    for path in &paths { fs::write(path, b"fixture").unwrap(); }
    let cancel = AtomicBool::new(false);
    let mut batch = private_batch(&fixture, 1024);
    let result = batch.run(&paths, &cancel, |_, index| {
        if index == 1 { cancel.store(true, Ordering::Relaxed); }
    });
    assert!(matches!(result.as_slice(), [Outcome::Moved, Outcome::Cancelled, Outcome::Cancelled]));
    assert!(!paths[0].exists() && paths[1].exists() && paths[2].exists());
    let undo = batch.undo.take().unwrap();
    assert_eq!(undo.len(), 1);
    drop(batch);
    restore_receipts(undo);
    assert!(paths.iter().all(|path| fs::read(path).unwrap() == b"fixture"));
}

#[test]
fn serial_batch_preserves_readonly_hardlinks_and_streams() {
    let fixture = Fixture::new();
    let source = fixture.path("fixture.txt");
    let selected_alias = fixture.path("selected-link");
    let alias = fixture.path("surviving-link");
    fs::write(&source, b"payload").unwrap();
    let stream = |path: &Path| {
        let mut result = path.as_os_str().to_os_string();
        result.push(":fixture");
        PathBuf::from(result)
    };
    fs::write(stream(&source), b"stream").unwrap();
    fs::hard_link(&source, &selected_alias).unwrap();
    fs::hard_link(&source, &alias).unwrap();
    let mut original_permissions = fs::metadata(&alias).unwrap().permissions();
    original_permissions.set_readonly(true);
    fs::set_permissions(&alias, original_permissions).unwrap();
    let mut batch = private_batch(&fixture, 1024);
    let paths = [source.clone(), selected_alias.clone()];
    let outcomes = batch.run(&paths, &AtomicBool::new(false), |_, _| {});
    let receipts = batch.undo.take().unwrap();
    drop(batch);
    let was_readonly = fs::metadata(&alias).unwrap().permissions().readonly();
    let bin_stream = receipts.first().map(|item| fs::read(stream(&item.payload)).unwrap());
    restore_receipts(receipts);
    let mut cleanup = fs::metadata(&alias).unwrap().permissions();
    cleanup.set_readonly(false);
    fs::set_permissions(&alias, cleanup).unwrap();
    assert!(matches!(outcomes.as_slice(), [Outcome::Moved, Outcome::Moved]));
    assert!(was_readonly);
    assert_eq!(bin_stream.as_deref(), Some(b"stream".as_slice()));
    assert_eq!(fs::read(stream(&source)).unwrap(), b"stream");
    fs::write(&alias, b"same object").unwrap();
    assert_eq!(fs::read(&source).unwrap(), b"same object");
    assert_eq!(fs::read(&selected_alias).unwrap(), b"same object");
}

#[test]
#[ignore = "isolated reproduction for Undo to a DOS path longer than MAX_PATH"]
fn serial_long_path_restore_contract() {
    let fixture = Fixture::new();
    let parent = (0..5).fold(fixture.0.clone(), |path, _| path.join("x".repeat(42)));
    fs::create_dir_all(&parent).unwrap();
    let source = parent.join("a-long-path-fixture.txt");
    assert!(source.as_os_str().encode_wide().count() > 260);
    fs::write(&source, b"fixture").unwrap();
    let mut batch = private_batch(&fixture, 1024);
    let outcomes = batch.run(std::slice::from_ref(&source), &AtomicBool::new(false), |_, _| {});
    let mut receipts = batch.undo.take().unwrap();
    drop(batch);
    assert!(matches!(outcomes.as_slice(), [Outcome::Moved]));
    let receipt = receipts.pop().unwrap();
    let result = restore_recycled(&receipt, &mut DirectoryPins::default(), &mut DirectoryPins::default());
    if result.is_err() {
        assert!(!source.exists());
        assert_eq!(fs::read(&receipt.payload).unwrap(), b"fixture");
        assert!(receipt.metadata.is_file());
        // Clean up only the exact private payload after preserving the defect
        // assertion. This bypass is confined to the test fixture.
        fs::rename(&receipt.payload, &source).unwrap();
        fs::remove_file(&receipt.metadata).unwrap();
    }
    assert_eq!(fs::read(source).unwrap(), b"fixture");
    assert!(result.unwrap().is_none());
}

#[test]
fn serial_batch_leaves_items_unmodified_at_full_capacity() {
    let fixture = Fixture::new();
    let paths = [fixture.path("fits"), fixture.path("needs-space")];
    for path in &paths { fs::write(path, b"1234").unwrap(); }
    let mut batch = private_batch(&fixture, 4);
    let outcomes = batch.run(&paths, &AtomicBool::new(false), |_, _| {});
    let receipts = batch.undo.take().unwrap();
    drop(batch);
    assert!(matches!(outcomes.as_slice(), [Outcome::Moved, Outcome::Fallback]));
    assert_eq!(fs::read(&paths[1]).unwrap(), b"1234");
    assert_eq!(fs::read_dir(fixture.path("private-bin")).unwrap().count(), 2);
    assert_eq!(receipts.len(), 1);
    restore_receipts(receipts);
    assert_eq!(fs::read(&paths[0]).unwrap(), b"1234");
}

fn fixture_acl(path: &Path, action: &str, rights: &str) -> bool {
    let sid = format!("*{}{}", current_sid().unwrap(), rights);
    std::process::Command::new("icacls.exe")
        .arg(path).arg(action).arg(sid).output().unwrap().status.success()
}

#[test]
fn recycle_and_undo_file_with_read_data_denied() {
    let fixture = Fixture::new();
    let source = fixture.path("read-denied.dat");
    fs::write(&source, b"fixture").unwrap();
    let original_id = path_identity(&source).unwrap();
    let mut batch = private_batch(&fixture, 1024);
    assert!(fixture_acl(&source, "/deny", ":(RD)"));
    let read_denied = fs::read(&source).is_err_and(|error| error.raw_os_error() == Some(5));
    let outcomes = batch.run(std::slice::from_ref(&source), &AtomicBool::new(false), |_, _| {});
    let receipts = batch.undo.take().unwrap();
    drop(batch);
    let while_recycled = !source.exists() && receipts.first()
        .is_some_and(|item| path_identity(&item.payload).ok() == Some(original_id));
    let mut originals = DirectoryPins::default();
    let mut bins = DirectoryPins::default();
    let restored = receipts.first()
        .map(|item| restore_recycled(item, &mut originals, &mut bins));
    drop((originals, bins));
    let still_read_denied = fs::read(&source).is_err_and(|error| error.raw_os_error() == Some(5));
    // Remove the fixture's deny ACE wherever the exact test object ended up,
    // even if native Undo failed; never remove an ACE from a replacement.
    let acl_path = if path_identity(&source).ok() == Some(original_id) {
        Some(source.as_path())
    } else {
        receipts.first().filter(|item| path_identity(&item.payload).ok() == Some(original_id))
            .map(|item| item.payload.as_path())
    };
    assert!(acl_path.is_some_and(|path| fixture_acl(path, "/remove:d", "")));
    assert!(read_denied);
    assert!(matches!(outcomes.as_slice(), [Outcome::Moved]));
    assert_eq!(receipts.len(), 1);
    assert!(while_recycled);
    assert!(matches!(restored, Some(Ok(None))), "{restored:?}");
    assert!(still_read_denied, "Undo must preserve the original deny ACE");
    assert_eq!(path_identity(&source).unwrap(), original_id);
    assert_eq!(fs::read(source).unwrap(), b"fixture");
}

#[test]
fn serial_batch_denial_keeps_other_completed_receipts() {
    let fixture = Fixture::new();
    let allowed = fixture.path("allowed");
    let parent = fixture.path("protected-parent");
    fs::create_dir(&parent).unwrap();
    let denied = parent.join("denied");
    for path in [&allowed, &denied] { fs::write(path, b"fixture").unwrap(); }
    let original_id = path_identity(&denied).unwrap();
    let mut batch = private_batch(&fixture, 1024);
    // Deletion can be authorized by either the file or its parent.
    assert!(fixture_acl(&denied, "/deny", ":(DE)"));
    assert!(fixture_acl(&parent, "/deny", ":(DC)"));
    let delete_denied = open_recycle_entry(&denied)
        .is_err_and(|error| error.raw_os_error() == Some(5));
    // If this fixture did not actually establish a denial, don't treat the
    // ensuing behavior as evidence of native handling of an ACL denial.
    let outcomes = delete_denied.then(|| batch.run(
        &[denied.clone(), allowed.clone()], &AtomicBool::new(false), |_, _| {}));
    let receipts = batch.undo.take().unwrap();
    drop(batch);
    let acl_path = if path_identity(&denied).ok() == Some(original_id) {
        Some(denied.as_path())
    } else {
        receipts.iter().find(|item| item.original == denied
            && path_identity(&item.payload).ok() == Some(original_id))
            .map(|item| item.payload.as_path())
    };
    let parent_clean = fixture_acl(&parent, "/remove:d", "");
    let file_clean = acl_path.is_some_and(|path| fixture_acl(path, "/remove:d", ""));
    assert!(parent_clean && file_clean);
    assert!(delete_denied, "fixture must deny DELETE at the object and on the parent");
    assert_eq!(fs::read(&denied).unwrap(), b"fixture");
    assert!(matches!(outcomes.as_deref(), Some([Outcome::Fallback, Outcome::Moved])));
    assert!(!allowed.exists());
    assert_eq!(receipts.len(), 1);
    restore_receipts(receipts);
    assert_eq!(fs::read(allowed).unwrap(), b"fixture");
}

#[test]
#[ignore = "explicit overlapping operations in the live bin, with restore"]
fn live_serial_batches_wait_for_the_existing_bin_owner() {
    use std::{sync::{Barrier, mpsc}, time::Duration};
    let first = Fixture::new();
    let second = Fixture::new();
    let first_paths = [first.path("first")];
    let second_paths = [second.path("second")];
    for path in first_paths.iter().chain(&second_paths) { fs::write(path, b"fixture").unwrap(); }

    let first_ready = Barrier::new(2);
    let release_first = Barrier::new(2);
    let (started_tx, started_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let cancel = AtomicBool::new(false);
    let (was_waiting, first, second) = std::thread::scope(|scope| {
        let first_worker = scope.spawn(|| {
            let mut batch = RecycleBatch::new(true, &cancel);
            // Publish readiness even if the environment unexpectedly rejects
            // the native route, so the test can fail without stranding a worker.
            let ready = batch.prepare(&first_paths[0]).is_some();
            first_ready.wait();
            release_first.wait();
            let outcomes = batch.run(&first_paths, &cancel, |_, _| {});
            (ready, outcomes, batch.undo.take().unwrap())
        });
        first_ready.wait();
        let second_cancel = &cancel;
        let second_paths = &second_paths;
        let second_worker = scope.spawn(move || {
            started_tx.send(()).unwrap();
            let mut batch = RecycleBatch::new(true, second_cancel);
            let ready = batch.prepare(&second_paths[0]).is_some();
            entered_tx.send(()).unwrap();
            let outcomes = batch.run(second_paths, second_cancel, |_, _| {});
            (ready, outcomes, batch.undo.take().unwrap())
        });
        let started = started_rx.recv_timeout(Duration::from_secs(10)).is_ok();
        let waited = matches!(entered_rx.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout));
        release_first.wait();
        (started && waited, first_worker.join().unwrap(), second_worker.join().unwrap())
    });
    assert!(was_waiting, "the second batch entered while the first held the bin lock");
    assert!(first.0 && second.0);
    assert!(matches!(first.1.as_slice(), [Outcome::Moved]));
    assert!(matches!(second.1.as_slice(), [Outcome::Moved]));
    assert_eq!(first.2.len() + second.2.len(), 2);
    restore_receipts(first.2.into_iter().chain(second.2).collect());
    for path in first_paths.iter().chain(&second_paths) { assert_eq!(fs::read(path).unwrap(), b"fixture"); }
}

#[test]
#[ignore = "explicit live-bin test on the Temp volume and FLDR_RECYCLE_SECOND_TEST_ROOT"]
fn live_serial_batch_preserves_multiple_volume_receipts() {
    let first = Fixture::new();
    let second_root = PathBuf::from(std::env::var_os("FLDR_RECYCLE_SECOND_TEST_ROOT")
        .expect("set a dedicated writable root on a second fixed NTFS volume"));
    let second = Fixture(second_root.join(format!("fldr-recycle-unit-{}", std::process::id())));
    fs::create_dir(&second.0).unwrap();
    let paths = [first.path("first"), second.path("second")];
    for path in &paths { fs::write(path, b"fixture").unwrap(); }
    assert_ne!(drive_root(&paths[0]), drive_root(&paths[1]));
    let cancel = AtomicBool::new(false);
    let mut batch = RecycleBatch::new(true, &cancel);
    let outcomes = batch.run(&paths, &cancel, |_, _| {});
    let receipts = batch.undo.take().unwrap();
    drop(batch);
    let same_volume = receipts.iter().all(|item|
        identity(&open_entry(&item.payload, false).unwrap()).unwrap().0 == item.payload_id.0
        && item.original.components().next() == item.payload.components().next());
    let count = receipts.len();
    restore_receipts(receipts);
    assert!(matches!(outcomes.as_slice(), [Outcome::Moved, Outcome::Moved]));
    assert!(same_volume && count == 2);
    for path in &paths { assert_eq!(fs::read(path).unwrap(), b"fixture"); }
}

#[test]
fn permanent_delete_does_not_change_a_surviving_readonly_hardlink() {
    let f = Fixture::new();
    let first = f.path("selected");
    let alias = f.path("unselected");
    fs::write(&first, b"keep alternate name").unwrap();
    fs::hard_link(&first, &alias).unwrap();
    let mut permissions = fs::metadata(&first).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&first, permissions).unwrap();
    let outcome = PermanentDelete::default().try_path(&first, &AtomicBool::new(false));
    let retained = fs::metadata(&alias).unwrap().permissions();
    let mut cleanup = retained.clone();
    cleanup.set_readonly(false);
    fs::set_permissions(&alias, cleanup).unwrap();
    assert!(outcome.unwrap());
    assert!(!first.exists() && retained.readonly());
    assert_eq!(fs::read(alias).unwrap(), b"keep alternate name");
}

#[test]
fn permanent_delete_does_not_offer_a_cancelled_root_to_shell() {
    let f = Fixture::new();
    let path = f.path("selected");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("payload"), b"keep").unwrap();
    let result = PermanentDelete::default().try_path(&path, &AtomicBool::new(true));
    assert_eq!(result.unwrap_err().1.kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read(path.join("payload")).unwrap(), b"keep");
}

#[test]
fn loose_files_share_capacity_and_restore_exact_payload_without_clobber() {
    let fixture = Fixture::new();
    let first = fixture.path("one.txt");
    let second = fixture.path("two.txt");
    let bin_path = fixture.path("private-bin");
    fs::create_dir(&bin_path).unwrap();
    fs::write(&first, b"1234").unwrap();
    fs::write(&second, b"5678").unwrap();
    let bin = Bin { path: bin_path, _pins: Vec::new(), remaining: AtomicU64::new(7), usable: AtomicBool::new(true) };
    let cancel = AtomicBool::new(false);
    let mut undo = None;
    let mut record = Vec::new();
    assert!(matches!(recycle_entry(&first, &bin, &cancel, &mut record, Some(&mut undo)), Outcome::Moved));
    assert!(!first.exists());
    assert_eq!(bin.remaining.load(Ordering::Relaxed), 3);
    assert!(matches!(recycle_entry(&second, &bin, &cancel, &mut record, Some(&mut undo)), Outcome::Fallback));
    assert_eq!(fs::read(&second).unwrap(), b"5678");
    let item = undo.as_ref().unwrap();
    assert_eq!(fs::read(&item.payload).unwrap(), b"1234");
    assert!(item.metadata.is_file());

    fs::write(&first, b"unrelated").unwrap();
    let mut originals = DirectoryPins::default();
    let mut bins = DirectoryPins::default();
    assert!(restore_recycled(item, &mut originals, &mut bins).is_err());
    assert_eq!(fs::read(&first).unwrap(), b"unrelated");
    assert!(item.payload.is_file() && item.metadata.is_file());
    fs::remove_file(&first).unwrap();
    assert!(restore_recycled(item, &mut originals, &mut bins).unwrap().is_none());
    assert_eq!(fs::read(&first).unwrap(), b"1234");
    assert!(!item.payload.exists() && !item.metadata.exists());
}

#[test]
fn parallel_recycle_reservations_cannot_exceed_the_volume_budget() {
    let bin = Bin { path: PathBuf::new(), _pins: Vec::new(), remaining: AtomicU64::new(48), usable: AtomicBool::new(true) };
    let committed = AtomicU64::new(0);
    tree::parallel(128, tree::workers(), |_| {
        if let Some(mut reservation) = bin.reserve(3) {
            reservation.keep = true;
            committed.fetch_add(3, Ordering::Relaxed);
        }
    });
    assert_eq!(committed.load(Ordering::Relaxed), 48);
    assert_eq!(bin.remaining.load(Ordering::Relaxed), 0);
}

#[test]
fn parallel_permanent_delete_finishes_leaves_before_directories() {
    let fixture = Fixture::new();
    let root = fixture.path("delete-tree");
    for index in 0..64 {
        let child = root.join(index.to_string()).join("nested");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("payload"), b"fixture").unwrap();
    }
    let outside = fixture.path("keep");
    fs::write(&outside, b"keep").unwrap();
    let cancel = AtomicBool::new(false);
    assert!(PermanentDelete::default().try_parallel(&root, &cancel, 4).unwrap());
    assert!(!root.exists());
    assert_eq!(fs::read(outside).unwrap(), b"keep");
}

#[test]
#[ignore = "controlled permanent-delete worker comparison on fresh Temp fixtures"]
fn permanent_delete_worker_cost() {
    let available = tree::workers();
    let mut worker_counts = vec![1, 2, 4, 8, available];
    worker_counts.sort_unstable();
    worker_counts.dedup();
    worker_counts.retain(|workers| *workers <= available);
    let bytes: Vec<_> = (0..4096).map(|index| index as u8).collect();
    for repetition in 0..3 {
        for workers in worker_counts.iter().cycle().skip(repetition).take(worker_counts.len()) {
            let fixture = Fixture::new();
            let root = fixture.path("payload");
            fs::create_dir(&root).unwrap();
            for index in 0..4600 {
                fs::write(root.join(format!("fixture-{index:05}.dat")), &bytes).unwrap();
            }
            let cancel = AtomicBool::new(false);
            let start = Instant::now();
            let done = PermanentDelete::default().try_parallel(&root, &cancel, *workers).unwrap();
            let elapsed = start.elapsed();
            assert!(done && !root.exists(), "native delete must finish the entire fixture");
            eprintln!("workers={workers} repetition={} files=4600 wall_ms={:.3}",
                repetition + 1, elapsed.as_secs_f64() * 1000.0);
        }
    }
}

#[test]
#[ignore = "controlled open-only comparison, without deleting through the tested handles"]
fn permanent_delete_open_access_cost() {
    for repetition in 0..3 {
        for read_data in [repetition % 2 == 0, repetition % 2 != 0] {
            let fixture = Fixture::new();
            let mut paths = Vec::new();
            let bytes: Vec<_> = (0..4096).map(|index| index as u8).collect();
            for index in 0..4600 {
                let path = fixture.0.join(format!("fixture-{index:05}.dat"));
                fs::write(&path, &bytes).unwrap();
                paths.push(path);
            }
            let failed = AtomicU64::new(0);
            let elapsed = AtomicU64::new(0);
            let start = Instant::now();
            tree::parallel(paths.len(), tree::workers(), |index| {
                let before = Instant::now();
                let result = OpenOptions::new()
                    .access_mode(DELETE_ACCESS | READ_ATTRIBUTES | SYNCHRONIZE_ACCESS | u32::from(read_data))
                    .share_mode(1).custom_flags(DIRECTORY_FLAGS).open(&paths[index]);
                elapsed.fetch_add(before.elapsed().as_nanos() as u64, Ordering::Relaxed);
                if result.is_err() { failed.fetch_add(1, Ordering::Relaxed); }
            });
            let wall = start.elapsed();
            assert_eq!(failed.load(Ordering::Relaxed), 0);
            assert!(paths.iter().all(|path| path.is_file()));
            eprintln!("read_data={read_data} repetition={} files=4600 wall_ms={:.3} aggregate_open_ms={:.3}",
                repetition + 1, wall.as_secs_f64() * 1000.0, elapsed.load(Ordering::Relaxed) as f64 / 1e6);
        }
    }
}

#[test]
#[ignore = "explicit live-bin diagnostic; only newly generated files, restored after each trial"]
fn recycle_live_bin_worker_cost() {
    let available = tree::workers().min(8);
    let data: Vec<_> = (0..4096).map(|index| index as u8).collect();
    let cancel = AtomicBool::new(false);
    for workers in [1, 2, 4, 8].into_iter().filter(|workers| *workers <= available) {
        let fixture = Fixture::new();
        let mut paths = Vec::new();
        for index in 0..4600 {
            let path = fixture.0.join(format!("fixture-{index:05}.dat"));
            fs::write(&path, &data).unwrap();
            paths.push(path);
        }
        // Exercise the existing per-item implementation, sharing the one
        // approved bin, just as RecycleBatch::run does. Worker count is the
        // only runtime setting varied within this diagnostic.
        let mut batch = RecycleBatch::new(true, &cancel);
        let drive = batch.prepare(&paths[0]).expect("fixture volume must qualify for direct recycle");
        let bin = batch.bins.get(&drive).and_then(Option::as_ref).unwrap();
        let results: Vec<_> = paths.iter().map(|_| Mutex::new(None)).collect();
        let start = Instant::now();
        tree::parallel_with(paths.len(), workers, Vec::new, |record, index| {
            let mut undo = None;
            let result = recycle_entry(&paths[index], bin, &cancel, record, Some(&mut undo));
            *results[index].lock().unwrap() = Some((result, undo));
        });
        let elapsed = start.elapsed();
        drop(batch);
        let mut originals = DirectoryPins::default();
        let mut bins = DirectoryPins::default();
        let mut restored = 0;
        let mut failures = Vec::new();
        for (original, result) in paths.iter().zip(results) {
            let (outcome, entry) = result.into_inner().unwrap().unwrap();
            if let Some(entry) = entry {
                match restore_recycled(&entry, &mut originals, &mut bins) {
                    Ok(None) => restored += 1,
                    Ok(Some(error)) | Err(error) => failures.push(format!("{error}")),
                }
            } else {
                let error = match outcome {
                    Outcome::Error(error) => error,
                    _ => "no completed recycle record".to_owned(),
                };
                failures.push(format!("{}: {error}", original.display()));
            }
        }
        drop((originals, bins));
        eprintln!("recycle_workers={workers} files=4600 restored={restored} wall_ms={:.3}",
            elapsed.as_secs_f64() * 1000.0);
        assert!(failures.is_empty(), "{} failures, first: {:?}", failures.len(), failures.first());
        assert!(paths.iter().all(|path| fs::read(path).is_ok_and(|bytes| bytes == data)));
    }
}

#[test]
fn local_volume_proof_accepts_a_disposable_ntfs_directory() {
    let fixture = Fixture::new();
    let root = drive_root(&fixture.0).unwrap();
    assert!(is_fixed_ntfs(&root));
    let handle = open_directory(&fixture.0, false).unwrap();
    assert!(has_local_volume_guid(&handle));
}

#[test]
fn shell_stream_reader_is_blocked_by_writer_but_works_after_handoff() {
    use windows::Win32::{UI::Shell::SHCreateStreamOnFileEx,
        System::Com::{STGM_READ, STGM_SHARE_DENY_WRITE}};
    let f = Fixture::new(); let path = f.path("private-metadata"); let mut metadata = f.metadata();
    metadata.write_all(b"exact metadata bytes").unwrap(); metadata.sync_all().unwrap();
    let id = identity(&metadata).unwrap();
    let open_shell_reader = || unsafe { SHCreateStreamOnFileEx(&HSTRING::from(path.as_os_str()),
        (STGM_READ | STGM_SHARE_DENY_WRITE).0, 0, false, None) };
    let error = open_shell_reader().err().expect("old retained writer must reproduce the sharing conflict");
    assert_eq!(error.code().0 as u32, 0x80070020); // ERROR_SHARING_VIOLATION
    let guard = metadata_read_guard(&mut metadata, &path).unwrap();
    assert_eq!(identity(&metadata).unwrap(), id);
    let stream = open_shell_reader().expect("read-only handoff must allow the Shell stream reader");
    let mut bytes = [0u8; 20]; let mut read = 0;
    unsafe { stream.Read(bytes.as_mut_ptr().cast(), bytes.len() as u32, Some(&mut read)).ok().unwrap(); }
    assert_eq!(&bytes[..read as usize], b"exact metadata bytes");
    drop(stream); guard.cleanup(&metadata).unwrap(); drop(metadata); assert!(!path.exists());
}

#[test]
fn published_metadata_allows_readers_but_blocks_write_delete_and_rename() {
    let f = Fixture::new(); let path = f.path("private-metadata"); let mut metadata = f.metadata();
    metadata.write_all(b"record").unwrap();
    let guard = metadata_read_guard(&mut metadata, &path).unwrap();
    let mut reader = OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
    let mut bytes = Vec::new(); reader.read_to_end(&mut bytes).unwrap(); assert_eq!(bytes, b"record"); drop(reader);
    assert!(metadata.write_all(b"cannot write through anchor").is_err());
    assert!(OpenOptions::new().write(true).share_mode(1|2|4).open(&path).is_err());
    assert!(fs::remove_file(&path).is_err()); assert!(fs::rename(&path,f.path("other")).is_err());
    guard.cleanup(&metadata).unwrap(); drop(metadata); assert!(!path.exists());
}

#[test]
fn cleanup_after_handoff_uses_object_identity_even_if_path_is_replaced() {
    let f=Fixture::new(); let path=f.path("private-metadata"); let moved=f.path("renamed-owned-record");
    let mut metadata=f.metadata(); metadata.write_all(b"owned").unwrap();
    let guard=metadata_read_guard(&mut metadata,&path).unwrap();
    // Deliberately release the guard to exercise the cleanup transition race.
    drop(guard.0.borrow_mut().take()); fs::rename(&path,&moved).unwrap(); fs::write(&path,b"unrelated").unwrap();
    guard.cleanup(&metadata).unwrap(); drop(metadata);
    assert!(!moved.exists()); assert_eq!(fs::read(&path).unwrap(),b"unrelated");
}

#[test]
fn handoff_rejects_a_different_file_at_reserved_path_without_deleting_it() {
    let f=Fixture::new(); let path=f.path("private-metadata"); let unrelated=f.path("unrelated");
    let mut metadata=f.metadata(); fs::write(&unrelated,b"keep").unwrap();
    assert!(metadata_read_guard(&mut metadata,&unrelated).is_err());
    delete_metadata(&metadata).unwrap(); drop(metadata);
    assert!(!path.exists()); assert_eq!(fs::read(unrelated).unwrap(),b"keep");
}

#[test]
fn published_metadata_verification_failure_rolls_back_and_cleans_owned_record() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload"); let info=f.path("private-metadata");
    fs::create_dir(&original).unwrap(); fs::write(original.join("test"),b"unchanged").unwrap();
    let source=open_directory(&original,true).unwrap(); let source_id=identity(&source).unwrap();
    let mut metadata=f.metadata(); let record=metadata_record(&original,9,1).unwrap(); metadata.write_all(&record).unwrap();
    let guard=metadata_read_guard(&mut metadata,&info).unwrap();
    let result=transact(&mut metadata,&info,&dest,&original,&AtomicBool::new(false),Some(source_id),
        |target|rename_handle(&source,target), |file|{
            verify_pair(file,&record,&source,source_id,&original,&dest)?;
            Err(io::Error::other("injected namespace rejection"))
        }, |file|guard.cleanup(file));
    assert!(matches!(result,Outcome::Error(_))); drop(metadata); drop(source);
    assert_eq!(fs::read(original.join("test")).unwrap(),b"unchanged"); assert!(!dest.exists()); assert!(!info.exists());
}

#[test]
fn published_metadata_rollback_collision_retains_recovery_pair() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload"); let info=f.path("private-metadata");
    fs::create_dir(&original).unwrap(); fs::write(original.join("original"),b"original").unwrap();
    let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap(); let mut metadata=f.metadata();
    let guard=metadata_read_guard(&mut metadata,&info).unwrap();
    let result=transact(&mut metadata,&info,&dest,&original,&AtomicBool::new(false),Some(id),
        |target|rename_handle(&source,target), |_|{
            fs::create_dir(&original)?; fs::write(original.join("unrelated"),b"keep")?;
            Err(io::Error::other("injected namespace rejection"))
        }, |file|guard.cleanup(file));
    assert!(matches!(result,Outcome::Error(_))); drop(guard); drop(metadata); drop(source);
    assert!(info.exists()); assert_eq!(fs::read(dest.join("original")).unwrap(),b"original");
    assert_eq!(fs::read(original.join("unrelated")).unwrap(),b"keep");
}

#[test]
fn retained_payload_handle_allows_shell_filesystem_binding_and_rollback() {
    use windows::Win32::{System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED},
        UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH}};
    struct Apartment;
    impl Drop for Apartment { fn drop(&mut self) { unsafe { CoUninitialize(); } } }
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap(); }
    let _apartment = Apartment;
    let f=Fixture::new(); let original=f.path("original"); let dest=f.path("payload"); fs::create_dir(&original).unwrap();
    let source=open_directory(&original,true).unwrap(); rename_handle(&source,&dest).unwrap();
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(dest.as_os_str()),None).unwrap() };
    let name=unsafe { item.GetDisplayName(SIGDN_FILESYSPATH).unwrap() };
    let physical=unsafe { name.to_string().unwrap() }; unsafe { CoTaskMemFree(Some(name.0.cast())); }
    assert!(physical.eq_ignore_ascii_case(&dest.to_string_lossy()));
    drop(item); rename_handle(&source,&original).unwrap();
}

#[test]
fn published_metadata_cancellation_cleans_before_move_and_after_rollback() {
    for initially_cancelled in [true,false] {
        let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload"); let info=f.path("private-metadata");
        fs::create_dir(&original).unwrap(); fs::write(original.join("test"),b"keep").unwrap();
        let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap(); let mut metadata=f.metadata();
        let guard=metadata_read_guard(&mut metadata,&info).unwrap(); let cancel=AtomicBool::new(initially_cancelled); let mut moves=0;
        let result=transact(&mut metadata,&info,&dest,&original,&cancel,Some(id),
            |target|{moves+=1;rename_handle(&source,target)}, |_|{cancel.store(true,Ordering::Relaxed);Ok(())},
            |file|guard.cleanup(file));
        assert!(matches!(result,Outcome::Cancelled)); assert_eq!(moves,if initially_cancelled {0}else{2});
        drop(metadata); drop(source); assert_eq!(fs::read(original.join("test")).unwrap(),b"keep");
        assert!(!dest.exists()); assert!(!info.exists());
    }
}

#[test]
fn published_metadata_cleanup_failure_remains_explicit_and_retryable() {
    let f=Fixture::new(); let info=f.path("private-metadata"); let mut metadata=f.metadata();
    let guard=metadata_read_guard(&mut metadata,&info).unwrap();
    let blocking_reader=OpenOptions::new().read(true).share_mode(1).open(&info).unwrap();
    let result=transact(&mut metadata,&info,&f.path("payload"),&f.path("source"),&AtomicBool::new(true),None,
        |_|panic!("pre-cancelled"), |_|panic!("pre-cancelled"),|file|guard.cleanup(file));
    let Outcome::Error(message)=result else{panic!("cleanup failure must be explicit")};
    assert!(message.contains("cleanup failed")); assert!(info.exists());
    drop(blocking_reader); guard.cleanup(&metadata).unwrap(); drop(metadata); assert!(!info.exists());
}

#[test]
fn metadata_v2_unicode_roundtrip() {
    let path = Path::new("C:\\Photos\\été-📷");
    let bytes = metadata_record(path, 241, 123456789).unwrap();
    assert_eq!(&bytes[..8], &2u64.to_le_bytes());
    assert_eq!(&bytes[8..16], &241u64.to_le_bytes());
    assert_eq!(&bytes[16..24], &123456789u64.to_le_bytes());
    let units: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as usize, units.len());
    let decoded: Vec<_> = bytes[28..].chunks_exact(2).map(|p| u16::from_le_bytes([p[0],p[1]])).collect();
    assert_eq!(decoded, units); assert_eq!(bytes.len(), 28 + 2 * units.len());
}
#[test]
fn metadata_preserves_unpaired_utf16() {
    use std::os::windows::ffi::OsStringExt;
    let mut units: Vec<_> = "C:\\test-".encode_utf16().collect(); units.push(0xd800);
    let path = PathBuf::from(std::ffi::OsString::from_wide(&units));
    let record = metadata_record(&path, 0, 0).unwrap();
    assert_eq!(&record[record.len()-4..], &[0, 0xd8, 0, 0]);
}
#[test]
fn metadata_rejects_embedded_nul() { assert!(metadata_record(Path::new("C:\\a\0b"),0,0).is_err()); }
#[test]
fn eligibility_rejects_ambiguous_and_protected_paths() {
    for path in ["C:relative", "C:", "C:\\", "relative", "\\\\server\\share\\folder",
        "\\\\?\\C:\\folder", "C:\\a\\..\\b", "C:\\a\\.\\b", "C:\\a:stream", "C:\\a.",
        "C:\\a ", "C:\\$recycle.bin\\item", "C:\\SYSTEM VOLUME INFORMATION\\item"] {
        assert!(drive_root(Path::new(path)).is_none(), "{path}");
    }
    assert_eq!(drive_root(Path::new("C:\\ordinary\\folder")), Some(PathBuf::from("C:\\")));
}
#[test]
fn suffix_is_six_hex_digits_and_mixes_pid() {
    let a = suffix(123456789, 1, 0); let b = suffix(123456789, 2, 0);
    assert_ne!(a,b); assert_eq!(a.len(),6); assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
    let names: std::collections::HashSet<_> = (0..128).map(|n| suffix(1,2,n)).collect();
    assert_eq!(names.len(),128); // Reservation is still required for arbitrary collisions.
}
#[test]
fn nested_size_and_cancellation() {
    let f = Fixture::new(); fs::create_dir_all(f.path("nested/empty")).unwrap();
    fs::write(f.path("one"), b"abc").unwrap(); fs::write(f.path("nested/two"), b"12345").unwrap();
    assert_eq!(folder_size(&f.0, &AtomicBool::new(false)).unwrap(), 8);
    assert!(folder_size(&f.0, &AtomicBool::new(true)).is_err());
}
#[test]
fn ancestor_pin_blocks_directory_replacement() {
    let f = Fixture::new(); fs::create_dir(f.path("original")).unwrap();
    let pin = open_directory(&f.path("original"), false).unwrap();
    assert!(fs::rename(f.path("original"),f.path("replacement")).is_err()); drop(pin);
    fs::rename(f.path("original"), f.path("replacement")).unwrap();
}
#[test]
fn retained_handle_move_and_specific_verification() {
    let f=Fixture::new(); let original=f.path("original"); let dest=f.path("private-payload");
    fs::create_dir(&original).unwrap(); fs::write(original.join("test"),b"protected contents").unwrap();
    let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap();
    let expected=metadata_record(&original,18,1).unwrap(); let mut meta=f.metadata(); meta.write_all(&expected).unwrap();
    rename_handle(&source,&dest).unwrap();
    verify_pair(&mut meta,&expected,&source,id,&original,&dest).unwrap();
    assert_eq!(fs::read(dest.join("test")).unwrap(),b"protected contents");
    rename_handle(&source,&original).unwrap();
}
#[test]
fn handle_rename_never_replaces_existing_directory() {
    let f=Fixture::new(); fs::create_dir(f.path("source")).unwrap(); fs::create_dir(f.path("existing")).unwrap();
    fs::write(f.path("existing/unrelated"),b"keep").unwrap(); let source=open_directory(&f.path("source"),true).unwrap();
    assert!(rename_handle(&source,&f.path("existing")).is_err());
    assert_eq!(fs::read(f.path("existing/unrelated")).unwrap(),b"keep");
    assert!(f.path("source").exists());
}
#[test]
fn corrupt_metadata_is_not_success() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("dest"); fs::create_dir(&original).unwrap();
    let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap();
    let mut meta=f.metadata(); meta.write_all(b"bad").unwrap(); rename_handle(&source,&dest).unwrap();
    assert!(verify_pair(&mut meta,b"expected",&source,id,&original,&dest).is_err());
    rename_handle(&source,&original).unwrap();
}
#[test]
fn destination_identity_mismatch_is_rejected() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("other");
    fs::create_dir(&original).unwrap(); fs::create_dir(&dest).unwrap();
    let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap();
    let mut meta=f.metadata(); meta.write_all(b"record").unwrap();
    assert!(verify_pair(&mut meta,b"record",&source,id,&original,&dest).is_err());
}
#[test]
fn exclusive_metadata_reservation_blocks_collision_and_cleanup_is_by_handle() {
    let f=Fixture::new(); let meta=f.metadata();
    assert!(OpenOptions::new().write(true).create_new(true).open(f.path("private-metadata")).is_err());
    assert!(fs::remove_file(f.path("private-metadata")).is_err());
    delete_metadata(&meta).unwrap(); drop(meta); assert!(!f.path("private-metadata").exists());
}

// Injected failures exercise the same transaction used in production. Fake rename
// closures never touch the filesystem; assertions verify the exact transition sequence.
#[test]
fn pre_cancel_never_moves_and_cleans_metadata() {
    let f=Fixture::new(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(true),None,
        |_| panic!("move on cancellation"), |_| panic!("verify before move"),delete_metadata);
    assert!(matches!(result,Outcome::Cancelled)); drop(meta); assert!(!f.path("private-metadata").exists());
}
#[test]
fn move_error_retains_recovery_metadata_without_fallback() {
    let f=Fixture::new(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(false),None,
        |_| Err(io::Error::other("injected move")), |_| panic!("verify failed move"), |_| panic!("erase ambiguous metadata"));
    assert!(matches!(result,Outcome::Error(_))); assert!(f.path("private-metadata").exists());
}
#[test]
fn failed_verification_rolls_back_then_cleans() {
    let f=Fixture::new(); let mut meta=f.metadata(); let mut targets=Vec::new();
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(false),None,
        |path|{targets.push(path.to_path_buf());Ok(())}, |_|Err(io::Error::other("not recognized")),delete_metadata);
    assert!(matches!(result,Outcome::Error(_))); assert_eq!(targets,vec![f.path("dest"),f.path("source")]);
    drop(meta); assert!(!f.path("private-metadata").exists());
}
#[test]
fn rollback_failure_retains_both_recovery_paths() {
    let f=Fixture::new(); let mut meta=f.metadata(); let mut calls=0;
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(false),None,
        |_|{calls+=1;if calls==1{Ok(())}else{Err(io::Error::other("destination occupied"))}},
        |_|Err(io::Error::other("verification")), |_|panic!("cleanup after failed rollback"));
    let Outcome::Error(message)=result else{panic!("expected hard error")};
    assert!(message.contains("private-metadata") && message.contains("dest") && message.contains("source"));
    assert!(f.path("private-metadata").exists());
}
#[test]
fn cleanup_failure_is_reported() {
    let f=Fixture::new(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(true),None,
        |_|panic!("cancel"), |_|panic!("cancel"), |_|Err(io::Error::other("injected cleanup")));
    let Outcome::Error(message)=result else{panic!("silent cleanup failure")}; assert!(message.contains("cleanup failed"));
}
#[test]
fn cancellation_after_move_rolls_back() {
    let f=Fixture::new(); let mut meta=f.metadata(); let cancel=AtomicBool::new(false); let mut targets=Vec::new();
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&cancel,None,
        |path|{targets.push(path.to_path_buf());Ok(())}, |_|{cancel.store(true,Ordering::Relaxed);Ok(())},delete_metadata);
    assert!(matches!(result,Outcome::Cancelled)); assert_eq!(targets.len(),2);
}
#[test]
fn verified_success_never_rolls_back_or_cleans() {
    let f=Fixture::new(); let mut meta=f.metadata(); let mut moves=0;
    let result=transact(&mut meta,&f.path("private-metadata"),&f.path("dest"),&f.path("source"),&AtomicBool::new(false),None,
        |_|{moves+=1;Ok(())}, |_|Ok(()), |_|panic!("cleanup successful metadata"));
    assert!(matches!(result,Outcome::Moved)); assert_eq!(moves,1);
}

#[test]
fn actual_failed_verification_restores_data_and_removes_metadata() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload");
    fs::create_dir(&original).unwrap(); fs::write(original.join("test"),b"unchanged").unwrap();
    let source=open_directory(&original,true).unwrap(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&dest,&original,&AtomicBool::new(false),Some(identity(&source).unwrap()),
        |target|rename_handle(&source,target), |_|Err(io::Error::other("injected verification")),delete_metadata);
    assert!(matches!(result,Outcome::Error(_))); drop(meta); drop(source);
    assert_eq!(fs::read(original.join("test")).unwrap(),b"unchanged");
    assert!(!dest.exists()); assert!(!f.path("private-metadata").exists());
}
#[test]
fn known_failed_move_cleans_metadata_and_preserves_collision() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("collision");
    fs::create_dir(&original).unwrap(); fs::create_dir(&dest).unwrap();
    fs::write(original.join("original"),b"original").unwrap(); fs::write(dest.join("unrelated"),b"keep").unwrap();
    let source=open_directory(&original,true).unwrap(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&dest,&original,&AtomicBool::new(false),Some(identity(&source).unwrap()),
        |target|rename_handle(&source,target), |_|panic!("verify failed move"),delete_metadata);
    assert!(matches!(result,Outcome::Error(_))); drop(meta); drop(source);
    assert!(!f.path("private-metadata").exists());
    assert_eq!(fs::read(original.join("original")).unwrap(),b"original"); assert_eq!(fs::read(dest.join("unrelated")).unwrap(),b"keep");
}
#[test]
fn actual_rollback_collision_preserves_original_and_unrelated_data() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload");
    fs::create_dir(&original).unwrap(); fs::write(original.join("original"),b"original").unwrap();
    let source=open_directory(&original,true).unwrap(); let mut meta=f.metadata();
    let result=transact(&mut meta,&f.path("private-metadata"),&dest,&original,&AtomicBool::new(false),None,
        |target|rename_handle(&source,target), |_|{
            fs::create_dir(&original)?; fs::write(original.join("unrelated"),b"unrelated")?;
            Err(io::Error::other("injected verification"))
        },delete_metadata);
    assert!(matches!(result,Outcome::Error(_))); drop(meta); drop(source);
    assert_eq!(fs::read(dest.join("original")).unwrap(),b"original");
    assert_eq!(fs::read(original.join("unrelated")).unwrap(),b"unrelated");
    assert!(f.path("private-metadata").exists());
}
#[test]
fn metadata_write_failure_cleans_only_owned_file() {
    let f=Fixture::new(); fs::write(f.path("owned"),b"").unwrap(); fs::write(f.path("unrelated"),b"keep").unwrap();
    let mut file=OpenOptions::new().access_mode(1 | DELETE_ACCESS).share_mode(1).open(f.path("owned")).unwrap();
    assert!(file.write_all(b"no write access").is_err());
    let result=cleanup_outcome(&file,&f.path("owned"),Outcome::Error("write failure".into()));
    assert!(matches!(result,Outcome::Error(_))); drop(file);
    assert!(!f.path("owned").exists()); assert_eq!(fs::read(f.path("unrelated")).unwrap(),b"keep");
}
#[test]
fn junction_and_redirected_ancestor_require_shell() {
    let f=Fixture::new(); fs::create_dir(f.path("scan")).unwrap(); fs::create_dir_all(f.path("target/child")).unwrap();
    fs::write(f.path("target/precious"),b"keep").unwrap(); let junction=f.path("scan").join("junction");
    let output=std::process::Command::new("cmd.exe").args(["/d","/c","mklink","/J"])
        .arg(&junction).arg(f.path("target")).output().unwrap();
    assert!(output.status.success(),"could not create disposable junction: {} {}",
        String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
    let scan=folder_size(&f.path("scan"),&AtomicBool::new(false));
    let ancestor=pin_chain(&junction.join("child"));
    assert!(scan.is_err()); assert!(ancestor.is_err());
    assert!(PermanentDelete::default().try_path(&f.path("scan"),&AtomicBool::new(false)).unwrap());
    assert!(!junction.exists() && !f.path("scan").exists());
    assert_eq!(fs::read(f.path("target/precious")).unwrap(),b"keep");
}
#[test]
fn offline_file_requires_shell_without_opening_contents() {
    use windows::Win32::Storage::FileSystem::{SetFileAttributesW,FILE_FLAGS_AND_ATTRIBUTES};
    let f=Fixture::new(); let file=f.path("offline"); fs::write(&file,b"keep").unwrap();
    unsafe{SetFileAttributesW(&HSTRING::from(file.as_os_str()),FILE_FLAGS_AND_ATTRIBUTES(0x1000)).unwrap();}
    let result=folder_size(&f.0,&AtomicBool::new(false));
    unsafe{SetFileAttributesW(&HSTRING::from(file.as_os_str()),FILE_FLAGS_AND_ATTRIBUTES(0x80)).unwrap();}
    assert!(result.is_err()); assert_eq!(fs::read(file).unwrap(),b"keep");
}

// Explicit component benchmark: private fixtures only, no Shell mutation or quota query.
// It cannot measure end-to-end recycle latency or establish a benefit over Shell.
#[test]
#[ignore = "explicit private-fixture component benchmark"]
fn benchmark_removed_bin_walk_and_target_verification() {
    let f=Fixture::new(); let original=f.path("source"); let dest=f.path("payload"); fs::create_dir(&original).unwrap();
    let source=open_directory(&original,true).unwrap(); let id=identity(&source).unwrap();
    let record=metadata_record(&original,0,1).unwrap(); let mut meta=f.metadata(); meta.write_all(&record).unwrap();
    let private_bin=f.path("simulated-bin"); fs::create_dir(&private_bin).unwrap();
    for i in 0..536 {fs::write(private_bin.join(format!("$I{i:06X}")),&record).unwrap();}
    rename_handle(&source,&dest).unwrap();
    let mut old=Vec::new();let mut new=Vec::new();
    for _ in 0..31 {
        let start=Instant::now();
        for entry in fs::read_dir(&private_bin).unwrap(){let bytes=fs::read(entry.unwrap().path()).unwrap();assert_eq!(&bytes[..8],&2u64.to_le_bytes());}
        old.push(start.elapsed().as_micros());
        let start=Instant::now();verify_pair(&mut meta,&record,&source,id,&original,&dest).unwrap();new.push(start.elapsed().as_micros());
    }
    old.sort();new.sort();
    println!("COMPONENT_ONLY records=536 runs=31 old_format_walk_median_us={} new_specific_pair_median_us={} old_reads=536 new_reads=1 excludes_shell_recognition=true",old[15],new[15]);
    rename_handle(&source,&original).unwrap();
}
