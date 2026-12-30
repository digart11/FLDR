use super::*;
use crate::search::native::query::find;
use std::{fs, time::Instant};

pub(super) fn fixture(path: &Path) -> PathBuf {
    let root = key(&path.join("drive"));
    fs::create_dir_all(root.join("A/deeper")).unwrap();
    fs::create_dir_all(root.join("B")).unwrap();
    fs::write(root.join("A/deeper/Needle.txt"), b"12345").unwrap();
    fs::write(root.join("A/b.txt"), b"123").unwrap();
    root
}
pub(super) fn test_owner(path: &Path) -> (Arc<Shared>, flume::Receiver<Work>) {
    let (tx, rx) = flume::bounded(32);
    (
        Arc::new(Shared {
            roots: RwLock::default(),
            status: Mutex::default(),
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            revision: AtomicU64::default(),
            db: path.join("Cache/names-v1.db"),
            tx,
        }),
        rx,
    )
}
fn verify(state: &Shared, root: &Path, bytes: u64, files: u64, dirs: u64) {
    let r = total(&state.roots()[0], root, false).expect("complete watched total");
    assert_eq!((r.bytes, r.files, r.folders), (bytes, files, dirs));
    let ctrl = crate::fs::folder_size::scan_manual(
        vec![root.to_path_buf()],
        &AtomicBool::new(false),
        |_| {},
        |_| {},
    );
    assert_eq!(
        (ctrl.bytes, ctrl.files, ctrl.folders, ctrl.errors),
        (bytes, files, dirs, 0)
    );
}
pub(super) fn after_bootstrap(worker: &mut Worker) {
    // Directory timestamps can arrive after the initial read. Match the
    // production event loop by draining changes before requiring a live hit.
    std::thread::sleep(Duration::from_millis(100));
    if !worker.shared.roots()[0].watching.as_ref().unwrap().ready() {
        flush(worker);
    }
}
fn flush(worker: &mut Worker) {
    let start = Instant::now();
    loop {
        let scope = worker.shared.roots()[0].clone();
        let pending = scope.watching.as_ref().unwrap();
        if !pending.ready() {
            assert!(!pending.gap.load(Ordering::Acquire));
            std::thread::sleep(Duration::from_millis(80));
            worker.update(&scope, pending).unwrap();
            if pending.ready() {
                return;
            }
        }
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "missing Windows change notification"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn live_rename_resize_move_delete_reopen_and_coverage_loss() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fixture(tmp.path());
    let (s, _rx) = test_owner(tmp.path());
    let (db, lease) = store::open(&s.db).unwrap();
    let mut owner = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    owner.user(Command::Add(root.clone())).unwrap();
    after_bootstrap(&mut owner);
    assert!(owner.user(Command::Add(root.join("A"))).is_err());
    verify(&s, &root, 8, 2, 3);
    let lookup = |q: &str| {
        find(&s, Some(&root), q, false, 50, true, &|| false)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        lookup("needle"),
        vec![(root.join("A/deeper/Needle.txt"), false)]
    );
    assert_eq!(lookup("deeper"), vec![(root.join("A/deeper"), true)]);
    assert!(lookup("absentqq").is_empty());
    fs::write(root.join("A/new.txt"), b"123456").unwrap();
    flush(&mut owner);
    verify(&s, &root, 14, 3, 3);
    fs::write(root.join("A/new.txt"), b"12").unwrap();
    flush(&mut owner);
    verify(&s, &root, 10, 3, 3);
    fs::rename(root.join("A/new.txt"), root.join("B/moved.txt")).unwrap();
    flush(&mut owner);
    assert_eq!(lookup("moved"), vec![(root.join("B/moved.txt"), false)]);
    verify(&s, &root, 10, 3, 3);
    fs::rename(root.join("A/deeper"), root.join("B/renamed")).unwrap();
    flush(&mut owner);
    assert_eq!(
        lookup("needle"),
        vec![(root.join("B/renamed/Needle.txt"), false)]
    );
    fs::remove_file(root.join("B/moved.txt")).unwrap();
    flush(&mut owner);
    verify(&s, &root, 8, 2, 3);
    let scope = s.roots()[0].clone();
    let pending = scope.watching.as_ref().unwrap();
    pending.record(vec![Change::Rescan], s.db.parent().unwrap());
    assert!(total(&scope, &root, false).is_none());
    s.cancel.store(true, Ordering::Release);
    assert!(owner.build(root.clone()).is_err());
    drop(owner);
    drop(lease);
    let (db, _lease) = store::open(&s.db).unwrap();
    s.publish(store::restore(&db).unwrap());
    assert!(total(&s.roots()[0], &root, false).is_none());
    let restored = find(&s, None, "needle", false, 5, false, &|| false)
        .unwrap()
        .unwrap();
    assert_eq!(restored.len(), 1);
    let mut owner = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    owner.user(Command::Resume).unwrap();
    after_bootstrap(&mut owner);
    verify(&s, &root, 8, 2, 3);
    owner.user(Command::Pause).unwrap();
    assert!(find(&s, None, "needle", false, 5, false, &|| false)
        .unwrap()
        .is_none());
    owner.user(Command::Forget(root)).unwrap();
    assert!(store::restore(&owner.db).unwrap().is_empty());
}

#[test]
fn alias_unicode_hidden_names_and_cold_pages() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fixture(tmp.path());
    fs::write(root.join("A/.testhidden"), b"x").unwrap();
    fs::hard_link(root.join("A/b.txt"), root.join("B/different.txt")).unwrap();
    fs::write(root.join("B/été-日本語.txt"), b"new").unwrap();
    let (s, _rx) = test_owner(tmp.path());
    let (db, _lease) = store::open(&s.db).unwrap();
    let mut owner = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    owner.build(root.clone()).unwrap();
    after_bootstrap(&mut owner);
    verify(&s, &root, 15, 5, 3);
    let scope = s.roots()[0].clone();
    let mut tree = scope.tree.clone();
    for item in tree.dirs.values_mut() {
        item.pages = None
    }
    s.publish(vec![Arc::new(Scope {
        root: root.clone(),
        tree,
        watching: scope.watching.clone(),
    })]);
    for (query, hidden, hits) in [
        ("été", false, 1),
        ("testhidden", false, 0),
        ("testhidden", true, 1),
        ("different", false, 1),
    ] {
        assert_eq!(
            find(&s, Some(&root), query, hidden, 10, true, &|| false)
                .unwrap()
                .unwrap()
                .len(),
            hits
        );
    }
    for query in ["B/été", r"B\été", "B 日本語"] {
        let hits = find(&s, Some(&root), query, false, 10, false, &|| false).unwrap().unwrap();
        assert_eq!(hits, vec![(root.join("B/été-日本語.txt"), false)]);
    }
    assert!(find(&s, None, "txt", false, 10, false, &|| true)
        .unwrap()
        .unwrap()
        .is_empty());
    assert!(store::records(&[0; 5], 0, |_, _, _, _| Ok(true)).is_err());
}

#[test]
fn interrupted_sql_transaction_rolls_back_and_version_is_patched() {
    assert!(rusqlite::version_number() >= 3_054_000);
    let tmp = tempfile::tempdir().unwrap();
    let (s, _rx) = test_owner(tmp.path());
    let (mut db, _lease) = store::open(&s.db).unwrap();
    {
        let t = db.transaction().unwrap();
        t.execute("INSERT INTO roots VALUES ('interrupted')", [])
            .unwrap();
    }
    assert!(store::restore(&db).unwrap().is_empty());
    assert!(db
        .execute("UPDATE settings SET paused=?", [u64::MAX])
        .is_err());
}

#[test]
#[ignore = "isolated practical test with an explicitly prepared large D: fixture"]
fn large_catalog_fixture() {
    let root = key(&PathBuf::from(std::env::var_os("FLDR_TEST_TREE").unwrap()));
    let temp = tempfile::tempdir().unwrap();
    let (s, _rx) = test_owner(temp.path());
    let (db, _lease) = store::open(&s.db).unwrap();
    let mut owner = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    let t = Instant::now();
    owner.build(root.clone()).unwrap();
    eprintln!(
        "build {:?} ws projection {}",
        t.elapsed(),
        s.roots()[0].tree.memory
    );
    let t = Instant::now();
    let total = total(&s.roots()[0], &root, false).unwrap();
    eprintln!("indexed total {:?} {:?}", t.elapsed(), total);
    verify(&s, &root, 41722801, 200000, 2100);
    for query in ["needle", "item_199999", "absentzz", "item_"] {
        let mut times = vec![];
        for _ in 0..7 {
            let t = Instant::now();
            let hits = find(&s, Some(&root), query, false, 100, true, &|| false)
                .unwrap()
                .unwrap();
            times.push(t.elapsed());
            let n = hits.iter().filter(|(_, dir)| !*dir).count();
            assert_eq!(
                n,
                match query {
                    "needle" => 20,
                    "item_199999" => 1,
                    "absentzz" => 0,
                    _ => 100,
                }
            );
        }
        times.sort();
        eprintln!("{query} p50 {:?}", times[3]);
    }
    let t = Instant::now();
    let loaded = store::restore(&owner.db).unwrap();
    assert_eq!(loaded[0].tree.dirs.len(), 2101);
    eprintln!("reload {:?}", t.elapsed());
}

#[test]
fn durable_summary_updates_only_changed_ancestors_and_scoped_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fixture(tmp.path());
    let other = key(&tmp.path().join("other"));
    fs::create_dir_all(&other).unwrap();
    let (s, _rx) = test_owner(tmp.path());
    let (db, _lease) = store::open(&s.db).unwrap();
    let mut worker = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    worker.build(root.clone()).unwrap();
    after_bootstrap(&mut worker);
    worker.build(other.clone()).unwrap();
    let read = |db: &Connection| -> (u64, u64, u64) {
        db.query_row("SELECT bytes,subtotal.files,folders FROM subtotal JOIN dir ON dir.id=subtotal.dir WHERE parent=0 AND root=?",[root.to_str().unwrap()],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap()
    };
    assert_eq!(read(&worker.db), (8, 2, 3));
    worker.db.execute_batch("CREATE TEMP TRIGGER untouched BEFORE UPDATE ON dir WHEN old.name='B' BEGIN SELECT RAISE(ABORT,'unexpected sibling scan'); END;").unwrap();
    fs::write(root.join("A/deeper/more.dat"), [2u8; 22]).unwrap();
    flush(&mut worker);
    assert_eq!(read(&worker.db), (30, 3, 3));
    worker.db.execute_batch("DROP TRIGGER untouched;").unwrap();
    worker.watches.clear();
    s.publish(store::restore(&worker.db).unwrap());
    fs::write(root.join("B/offline.txt"), b"12345").unwrap();
    worker.reconcile(Some(&root.join("A"))).unwrap();
    assert!(s
        .roots()
        .iter()
        .any(|r| r.root == other && r.watching.is_none()));
    assert_eq!(read(&worker.db), (35, 4, 3));
    worker.watches.clear();
    worker
        .db
        .execute("UPDATE checkpoint SET usn=-1", [])
        .unwrap();
    s.publish(store::restore(&worker.db).unwrap());
    fs::remove_file(root.join("B/offline.txt")).unwrap();
    worker.reconcile(Some(&root)).unwrap();
    assert_eq!(read(&worker.db), (30, 3, 3));
}

#[test]
#[ignore = "requires a standard-user readable NTFS journal on the test volume"]
fn ntfs_offline_replay_preserves_aliases_and_unmodified_subtrees() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fixture(tmp.path());
    fs::hard_link(root.join("A/b.txt"), root.join("B/alias")).unwrap();
    let (s, _rx) = test_owner(tmp.path());
    let (db, _lease) = store::open(&s.db).unwrap();
    let mut worker = Worker {
        shared: &s,
        db,
        watches: HashMap::new(),
    };
    worker.build(root.clone()).unwrap();
    after_bootstrap(&mut worker);
    worker.watches.clear();
    let old = store::restore(&worker.db).unwrap();
    let id = old[0].tree.dirs[&root.join("A/deeper")].id;
    s.publish(old.clone());
    fs::write(root.join("A/b.txt"), [8u8; 55]).unwrap();
    fs::write(root.join("B/unseen"), [2u8; 10]).unwrap();
    let touched = worker.resume(&old[0]).unwrap();
    eprintln!("Replayed {touched} changed parents");
    after_bootstrap(&mut worker);
    // A fresh enumeration can itself retain stale NTFS filename lengths.
    // Independent handles to both names must agree with the catalog.
    let live = |dir: &str| {
        std::fs::File::open(root.join(dir))
            .unwrap()
            .metadata()
            .unwrap()
            .len()
    };
    let r = total(&s.roots()[0], &root, false).unwrap();
    assert_eq!(
        (r.bytes, r.files, r.folders),
        (15 + live("A/b.txt") + live("B/alias"), 4, 3)
    );
    assert_eq!(r.bytes, 125);
    fs::write(root.join("B/alias"), [9; 12]).unwrap();
    flush(&mut worker);
    assert_eq!(total(&s.roots()[0], &root, false).unwrap().bytes, 39);
    assert_eq!(s.roots()[0].tree.dirs[&root.join("A/deeper")].id, id);
    assert!(touched < 4);
    // Force a full rebuild too. One enumeration entry may still report 55.
    worker.build(root.clone()).unwrap();
    after_bootstrap(&mut worker);
    assert_eq!(total(&s.roots()[0], &root, false).unwrap().bytes, 39);
}

#[test]
fn goto_deep_common_paths_rank_the_exact_name_and_cancel_before_delivery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fixture(tmp.path());
    let nested = root.join("A/01/02/03/04/05/06/07/08/09");
    fs::create_dir_all(&nested).unwrap();
    for i in 0..84 {
        fs::write(root.join(format!("report_{i:02}.txt")), b"x").unwrap();
    }
    fs::write(nested.join("report.txt"), b"deep").unwrap();
    fs::write(nested.join("report.json"), b"deep").unwrap();
    let (state, _rx) = test_owner(tmp.path());
    let (db, _lease) = store::open(&state.db).unwrap();
    let mut owner = Worker { shared: &state, db, watches: HashMap::new() };
    owner.build(root.clone()).unwrap();
    after_bootstrap(&mut owner);
    let search = |base: &Path, q: &str, n: usize| {
        find(&state, Some(base), q, false, n, false, &|| false)
            .unwrap().unwrap()
    };
    assert_eq!(search(&root, "report", 41).len(), 41);
    assert_eq!(search(&root, "report", 100).len(), 86);
    assert_eq!(search(&root, "report.txt", 1), vec![(nested.join("report.txt"), false)]);
    assert_eq!(search(&root, "report.js", 1), vec![(nested.join("report.json"), false)]);
    assert_eq!(search(&root, "07/09/repotr", 5).len(), 2);
    assert!(search(&root.join("B"), "report", 1).is_empty());
    let steps = std::cell::Cell::new(0);
    let result = find(&state, Some(&root), "report", false, 41, false, &|| {
        steps.set(steps.get() + 1);
        steps.get() > 2
    }).unwrap().unwrap();
    assert!(result.is_empty());
}

#[test]
fn ordered_recovery_matches_scoped_reads_and_rejects_missing_pages() {
    let temp = tempfile::tempdir().unwrap();
    let root = fixture(temp.path());
    // Enough files for several pages. Keep an empty sibling and a second
    // directory with data, so a page cannot slide into the wrong parent.
    for n in 0..3200 {
        fs::write(
            root.join("A").join(format!(
                "{n:05}-long-page-name-0123456789-abcdefghijklmnopqrstuvwxyz.dat"
            )),
            b"x",
        )
        .unwrap();
    }
    let (state, _rx) = test_owner(temp.path());
    let (db, _lease) = store::open(&state.db).unwrap();
    let mut worker = Worker {
        shared: &state,
        db,
        watches: HashMap::new(),
    };
    worker.build(root.clone()).unwrap();
    let old = store::restore_mode(&worker.db, false).unwrap();
    let fast = store::restore_mode(&worker.db, true).unwrap();
    assert_eq!(old[0].tree.memory, fast[0].tree.memory);
    assert_eq!(old[0].tree.dirs.len(), fast[0].tree.dirs.len());
    for (path, a) in &old[0].tree.dirs {
        let b = &fast[0].tree.dirs[path];
        assert_eq!(a.identity, b.identity);
        assert_eq!(a.own, b.own);
        assert_eq!(a.pages, b.pages);
        assert_eq!(a.name_mask, b.name_mask);
        assert_eq!(
            (
                a.summary.bytes,
                a.summary.files,
                a.summary.folders,
                a.summary.missing
            ),
            (
                b.summary.bytes,
                b.summary.files,
                b.summary.folders,
                b.summary.missing
            )
        );
    }
    assert!(
        fast[0].tree.dirs[&root.join("A")]
            .pages
            .as_ref()
            .unwrap()
            .len()
            > 1
    );
    worker
        .db
        .execute("DELETE FROM page WHERE seq=0", [])
        .unwrap();
    assert!(store::restore_mode(&worker.db, true).is_err());
}

#[test]
#[ignore = "read-only timing on an isolated FLDR catalog"]
fn measure_restore_order() {
    let path = std::path::PathBuf::from(std::env::var_os("FLDR_BENCHMARK_DIR").unwrap())
        .join("Cache/Catalog/names-v1.db");
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA cache_size=-16384; BEGIN")
        .unwrap();
    for mode in [false, true, true, false] {
        let start = Instant::now();
        let scopes = store::restore_mode(&db, mode).unwrap();
        let t = &scopes[0].tree;
        eprintln!(
            "ordered={mode} ms={} dirs={} payload={}",
            start.elapsed().as_millis(),
            t.dirs.len(),
            t.memory
        );
    }
}

#[test]
fn compact_restore_keeps_only_totals_and_search_reads_checked_pages() {
    let t = tempfile::tempdir().unwrap();
    let root = fixture(t.path());
    let (state, _rx) = test_owner(t.path());
    let (db, _lease) = store::open(&state.db).unwrap();
    let mut owner = Worker {shared:&state,db,watches:HashMap::new()};
    owner.build(root.clone()).unwrap();
    after_bootstrap(&mut owner);
    owner.watches.clear();
    let old = store::restore_mode(&owner.db, true).unwrap();
    let packed = store::restore_inner(&owner.db, true, true).unwrap();
    assert_eq!(packed[0].tree.memory,0);
    for (path,d) in &packed[0].tree.dirs {
        let previous=&old[0].tree.dirs[path];
        assert_eq!(previous.summary,d.summary);
        assert_eq!(previous.name_mask,d.name_mask);
        assert!(d.pages.is_none());
        if path!=root {
            assert_eq!(d.parent,packed[0].tree.dirs[path.parent().unwrap()].id);
        }
    }
    state.publish(packed);
    let lookup=||find(&state,Some(&root),"needle",false,10,false,&||false);
    assert_eq!(lookup().unwrap().unwrap(),vec![(root.join("A/deeper/Needle.txt"),false)]);
    owner.db.execute("DELETE FROM page",[]).unwrap();
    assert!(lookup().is_err());
    assert!(store::restore_inner(&owner.db,true,true).is_err());
}

#[test]
fn disk_alias_replay_walks_stored_pages_without_hydrating_the_tree() {
    let tmp=tempfile::tempdir().unwrap();
    let root=fixture(tmp.path());
    fs::hard_link(root.join("A/b.txt"),root.join("B/alias")).unwrap();
    let (state,_rx)=test_owner(tmp.path());
    let (db,_lease)=store::open(&state.db).unwrap();
    let mut owner=Worker{ shared:&state,db,watches:HashMap::new() };
    owner.build(root.clone()).unwrap();
    after_bootstrap(&mut owner);
    let packed=store::restore_inner(&owner.db,true,true).unwrap();
    let (file,_,_)=fldr_win_space::directory::link_metadata(&root.join("B/alias")).unwrap();
    let ids=std::collections::HashSet::from([file]);
    let mut changed=BTreeSet::new();
    replay::disk_aliases(&owner.db,&state,&packed[0].tree,&ids,&mut changed).unwrap();
    assert_eq!(changed,BTreeSet::from([root.join("A"),root.join("B")]));
    assert_eq!(packed[0].tree.memory,0);
    owner.db.execute("DELETE FROM page",[]).unwrap();
    assert!(replay::disk_aliases(&owner.db,&state,&packed[0].tree,&ids,&mut BTreeSet::new()).is_err());
}

#[test]
fn quick_search_keeps_rolled_back_names_and_recovers_without_restart() {
    let t = tempfile::tempdir().unwrap();
    let root = fixture(t.path());
    let (state, _rx) = test_owner(t.path());
    let (db, _lease) = store::open(&state.db).unwrap();
    let mut owner = Worker { shared: &state, db, watches: HashMap::new() };
    owner.build(root.clone()).unwrap();
    after_bootstrap(&mut owner);
    owner.watches.clear(); // supply the exact watcher batch deterministically
    let scope = state.roots()[0].clone();
    let watch = scope.watching.as_ref().unwrap();
    let original = root.join("A/deeper/Needle.txt");
    let new = root.join("A/deeper/NeedleTwo.txt");
    let lock = Connection::open(&state.db).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    owner.db.busy_timeout(Duration::from_millis(15)).unwrap();
    fs::write(&new, b"pending").unwrap();
    assert!(watch.record(vec![Change::Upsert(original.clone()), Change::Upsert(new.clone())],
        state.db.parent().unwrap()));
    let error = owner.update(&scope, watch).unwrap_err();
    assert!(error.is::<rusqlite::Error>());
    owner.defer_update(watch, &error);
    assert!(total(&scope, &root, false).is_none());
    let check = |base: Option<&Path>, expected| {
        let mut complete = true;
        let rows = query::find_checked(&state, base, "needle", false, 2, false, &|| false,
            &mut complete).unwrap().unwrap();
        assert_eq!(complete, expected);
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&(original.clone(), false)));
        assert!(rows.contains(&(new.clone(), false)));
    };
    check(None, false);
    check(Some(&root), false);
    lock.execute_batch("ROLLBACK").unwrap();
    owner.reconcile(Some(&root)).unwrap();
    check(None, true);
    check(Some(&root), true);
    verify(&state, &root, 15, 3, 3);
}

#[test]
fn quick_search_capacity_failure_is_bounded_and_never_certified() {
    let t = tempfile::tempdir().unwrap();
    let root = fixture(t.path());
    let (state, _rx) = test_owner(t.path());
    let (db, _lease) = store::open(&state.db).unwrap();
    let mut worker = Worker { shared: &state, db, watches: HashMap::new() };
    worker.build(root.clone()).unwrap();
    after_bootstrap(&mut worker);
    worker.watches.clear();
    let scope = state.roots()[0].clone();
    let watch = scope.watching.as_ref().unwrap();
    let incoming = root.join("A/new");
    fs::create_dir_all(&incoming).unwrap();
    let new = incoming.join("NeedleThree.txt");
    fs::write(&new, b"ok").unwrap();
    let private = root.join("$Recycle.Bin/sub");
    fs::create_dir_all(&private).unwrap();
    let excluded = private.join("NeedlePrivate.txt");
    fs::write(&excluded, b"never").unwrap();
    watch.record(vec![Change::Upsert(incoming.clone()), Change::Upsert(excluded)], state.db.parent().unwrap());
    // Simulate a failure *in* an update. Anything still in paths when
    // defer runs is a new event delivered during the transaction.
    let (_, attempted) = watch.begin_batch();
    assert_eq!(attempted.len(), 2);
    worker.defer_update(watch, &anyhow::Error::new(store::DirectoryLimit));
    assert!(!watch.record(vec![Change::Upsert(state.db.clone())], state.db.parent().unwrap()));
    assert!(!scope.needs_recovery());
    worker.reconcile(None).unwrap();
    let mut complete = true;
    let rows = query::find_checked(&state, None, "needle", true, 10, false, &|| false,
        &mut complete).unwrap().unwrap();
    assert!(!complete);
    assert!(rows.contains(&(new.clone(), false)));
    assert_eq!(rows.len(), 2);
    assert!(total(&scope, &root, false).is_none());
    fs::remove_file(new).unwrap();
    fs::remove_dir(&incoming).unwrap();
    watch.record(vec![Change::Remove(incoming)], state.db.parent().unwrap());
    assert!(scope.needs_recovery());
    worker.reconcile(Some(&root)).unwrap();
    assert!(state.roots()[0].watching.as_ref().unwrap().ready());
    let active = state.roots()[0].clone();
    let pending = active.watching.as_ref().unwrap();
    pending.gap.store(true, Ordering::Release);
    *pending.retry.lock().unwrap() = Some(Retry::Manual);
    assert!(!active.needs_recovery());
    worker.user(Command::Refresh).unwrap();
    after_bootstrap(&mut worker);
    assert!(state.roots()[0].watching.as_ref().unwrap().ready());
}
