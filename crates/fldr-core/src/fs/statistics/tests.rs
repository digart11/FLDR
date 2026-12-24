use super::*;
use fldr_model::folder_stats::{Cache, Inbox, SizeCell};
use std::{fs, sync::mpsc};

struct Fixture {
    root: tempfile::TempDir,
    // Manual work preempts active automatic batches on a shared coordinator.
    // Share one worker per fixture so independent tests cannot cancel each other.
    worker: Mutex<Weak<Owner>>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempfile::Builder::new()
                .prefix("fldr-stats-")
                .tempdir()
                .unwrap(),
            worker: Mutex::default(),
        }
    }

    fn connect(&self, notify: impl Fn(Vec<Mutation>) + Send + Sync + 'static) -> Coordinator {
        Coordinator::connect_to(&self.worker, notify)
    }
}

fn run(c: &Coordinator, cache: &mut Cache, paths: &[PathBuf], auto: bool) -> SizeReport {
    let now = Instant::now();
    let ticket = if auto {
        cache.begin_automatic(paths, now)
    } else {
        cache.calculate(paths, now)
    }
    .unwrap();
    let (tx, rx) = mpsc::channel();
    let inbox = Arc::new(Mutex::new(Inbox::new(paths)));
    let output = inbox.clone();
    c.submit(Request {
        paths: paths.to_vec(),
        directories: paths.to_vec(),
        automatic: auto,
        concurrency: 2,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Box::new(move |r| tx.send(r).unwrap()),
        result: Box::new(move |s| output.lock().unwrap().push(s)),
    });
    loop {
        let r = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        for s in inbox.lock().unwrap().drain() {
            cache.publish(ticket, s, Instant::now());
        }
        if r.done {
            cache.finish_missing(ticket, r.cancelled, Instant::now());
            return r;
        }
    }
}

#[test]
fn paired_workers_and_cloud_save_preserve_all_siblings() {
    let f = Fixture::new();
    let a = f.root.path().join("A");
    let b = f.root.path().join("B");
    let cloud = a.join("Cloud");
    fs::create_dir_all(&cloud).unwrap();
    let paths: Vec<_> = (0..12)
        .map(|i| {
            let path = if i < 8 { &a } else { &b }.join(i.to_string());
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("one"), b"a").unwrap();
            path
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let c = f.connect(move |changes| {
        let _ = tx.send(changes);
    });
    let mut cache = Cache::default();
    c.visible(&paths);
    cache.set_visible(paths.clone());
    let start = Instant::now();
    for batch in paths.chunks(2) {
        assert!(!run(&c, &mut cache, batch, true).cancelled);
    }
    println!("12 automatically delivered {:?}", start.elapsed());
    run(&c, &mut cache, std::slice::from_ref(&a), false);
    let assert_siblings = |cache: &Cache| {
        for p in &paths {
            assert_eq!(cache.cell(p, Instant::now()), SizeCell::Exact(1));
        }
    };
    assert_siblings(&cache);
    let start = Instant::now();
    fs::write(cloud.join("saved"), b"1234").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !matches!(cache.cell(&a, Instant::now()), SizeCell::Stale) {
        for change in rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        {
            cache.mutation(&change);
        }
    }
    assert_siblings(&cache);
    assert_eq!(
        cache.display_cell(&a, Instant::now()),
        SizeCell::Previous(8)
    );
    println!("save to stale {:?}", start.elapsed());
    let r = run(&c, &mut cache, std::slice::from_ref(&a), false);
    assert_eq!((r.bytes, r.files, r.folders), (12, 9, 9));
    assert_siblings(&cache);
    println!("save to reconciled {:?}", start.elapsed());
}

#[test]
fn guarded_subtrees_reuse_only_unchanged_complete_results() {
    let f = Fixture::new();
    let nested = f.root.path().join("child/nested");
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("data");
    fs::write(&file, b"abc").unwrap();
    let (tx, rx) = mpsc::channel();
    let c = f.connect(move |v| {
        let _ = tx.send(v);
    });
    let mut cache = Cache::default();
    let calc = |cache: &mut Cache| run(&c, cache, &[f.root.path().to_owned()], false);
    assert_eq!(calc(&mut cache).bytes, 3);
    // Simulate a child evicted from presentation while its parent is indexed.
    let mut cache = Cache::default();
    let r = run(
        &c,
        &mut cache,
        &[f.root.path().to_owned(), nested.clone()],
        false,
    );
    assert_eq!((r.bytes, r.files, r.folders), (3, 1, 2));
    assert_eq!(cache.cell(&nested, Instant::now()), SizeCell::Exact(3));
    let link = nested.join("alias");
    for step in 0..4 {
        match step {
            0 => fs::write(&file, b"abcdef").unwrap(),
            1 => fs::hard_link(&file, &link).unwrap(),
            2 => fs::rename(&link, f.root.path().join("moved")).unwrap(),
            _ => fs::remove_file(&file).unwrap(),
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let expected = match step {
            0 | 3 => &file,
            1 => &link,
            _ => &f.root.path().join("moved"),
        };
        loop {
            let changes = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if changes.iter().any(|m| m.path == key(expected)) {
                break;
            }
        }
        assert_eq!(calc(&mut cache).bytes, [6, 12, 12, 6][step]);
    }
}

#[test]
fn unc_paths_never_qualify_for_local_statistics_watches() {
    // Both eligibility checks reject these prefixes before any filesystem I/O.
    for path in [
        r"\\server\share\folder",
        r"\\?\UNC\server\share\folder",
        r"\\wsl.localhost\distro\folder",
    ] {
        let path = Path::new(path);
        assert!(is_unc_path(path));
        assert!(!fldr_win_space::storage::local_statistics_ntfs(path));
    }
    for path in [r"C:\folder", r"\\?\C:\folder"] {
        assert!(!is_unc_path(Path::new(path)));
    }
}

#[test]
fn scoped_overflow_and_disabled_watcher_invalidate_only_covered_index() {
    let f = Fixture::new();
    let dirs = [f.root.path().join("a"), f.root.path().join("b")];
    let (tx, _rx) = flume::unbounded();
    let shared = Arc::new(Shared {
        tx,
        listeners: Mutex::default(),
        running: Mutex::default(),
        stop: AtomicBool::new(false),
    });
    let mut w = Worker::new(shared);
    for p in &dirs {
        fs::create_dir(p).unwrap();
        w.cover(p);
        let cursor = StatisticsCursor::open(p).unwrap();
        w.index
            .lock()
            .unwrap()
            .record(p, &cursor, &SizeReport::default(), false);
    }
    assert_eq!(w.scopes.len(), 2);
    let start = Instant::now();
    w.scopes[0].pending.lock().unwrap().push(
        (0..2048)
            .map(|i| Change::Upsert(dirs[0].join(i.to_string())))
            .collect(),
    );
    w.drain();
    println!(
        "2048 events to overflow reconciliation {:?}",
        start.elapsed()
    );
    assert!(w.index.lock().unwrap().lookup(&dirs[0], false).is_none());
    assert!(w.index.lock().unwrap().lookup(&dirs[1], false).is_some());
    w.scopes[1]
        .pending
        .lock()
        .unwrap()
        .push(vec![Change::Disabled]);
    w.drain();
    assert_eq!(w.scopes.len(), 1);
    assert!(w.index.lock().unwrap().entries.is_empty());
    w.cover(&dirs[1]);
    assert_eq!(w.scopes.len(), 2);
}

#[test]
fn pressure_respects_charged_bytes_and_protected_keys() {
    let mut index = Index::new(BUDGET);
    let pinned = PathBuf::from("visible");
    index.protected.insert(pinned.clone());
    let value = Aggregate {
        identity: (0, [0; 16]),
        bytes: 1,
        files: 1,
        folders: 0,
        automatic: false,
        used: 0,
    };
    index.insert(pinned.clone(), value);
    for i in 0..100_000 {
        index.insert(format!("parent/long-directory-name-{i:06}").into(), value);
        assert!(index.bytes + 4096 <= BUDGET);
    }
    println!(
        "index count={} charged={}",
        index.entries.len(),
        index.bytes
    );
    assert_eq!(
        index.bytes,
        index.entries.keys().map(Index::charge).sum::<usize>()
    );
    assert!(index.entries.len() < 100_000);
    assert!(index.entries.contains_key(&pinned));
}

#[test]
fn manual_work_in_another_window_preempts_the_shared_automatic_scan() {
    let f = Fixture::new();
    let automatic = f.connect(|_| {});
    let manual = f.connect(|_| {});
    let root = f.root.path().to_owned();
    let (ready, started) = mpsc::channel();
    let (resume, wait) = flume::bounded(1);
    let (done, report) = mpsc::channel();
    automatic.submit(Request {
        paths: vec![root.clone()],
        directories: vec![root.clone()],
        automatic: true,
        concurrency: 1,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Box::new(move |r| {
            if r.done {
                done.send(r).unwrap();
            }
        }),
        result: Box::new(move |_| {
            ready.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }),
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let (done, manual_report) = mpsc::channel();
    manual.submit(Request {
        paths: vec![root.clone()],
        directories: vec![root],
        automatic: false,
        concurrency: 1,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Box::new(move |r| {
            if r.done {
                done.send(r).unwrap();
            }
        }),
        result: Box::new(|_| {}),
    });
    resume.send(()).unwrap();
    assert!(
        report
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .cancelled
    );
    let result = manual_report.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!result.cancelled);
    assert_eq!(result.errors, 0);
}

#[test]
fn navigation_cancel_and_shutdown() {
    let f = Fixture::new();
    for i in 0..100 {
        fs::create_dir(f.root.path().join(i.to_string())).unwrap();
    }
    let c = f.connect(|_| {});
    let flag = Arc::new(AtomicBool::new(false));
    let cancel = flag.clone();
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    c.submit(Request {
        paths: vec![f.root.path().to_owned()],
        directories: vec![f.root.path().to_owned()],
        automatic: true,
        concurrency: 1,
        cancel: flag,
        progress: Box::new(move |r| {
            if r.done {
                tx.send(r).unwrap()
            }
        }),
        result: Box::new(move |_| {
            cancel.store(true, Ordering::Relaxed);
        }),
    });
    assert!(rx.recv_timeout(Duration::from_secs(3)).unwrap().cancelled);
    println!(
        "navigation cancellation including initial setup {:?}",
        start.elapsed()
    );
    let mut cache = Cache::default();
    assert_eq!(
        run(&c, &mut cache, &[f.root.path().to_owned()], false).folders,
        100
    );
    let missing = f.root.path().join("missing");
    run(&c, &mut cache, std::slice::from_ref(&missing), false);
    assert_eq!(cache.cell(&missing, Instant::now()), SizeCell::Failed);
}

#[test]
fn requested_rows_survive_unrelated_burst_while_worker_delivers() {
    let fixture = Fixture::new();
    let dirs: Vec<_> = (0..12)
        .map(|i| {
            let p = fixture.root.path().join(i.to_string());
            fs::create_dir(&p).unwrap();
            fs::write(p.join("data"), b"x").unwrap();
            p
        })
        .collect();
    let c = fixture.connect(|_| {});
    let mut cache = Cache::default();
    let t = cache.calculate(&dirs, Instant::now()).unwrap();
    let inbox = Arc::new(Mutex::new(Inbox::new(&dirs)));
    let out = inbox.clone();
    let (tx, rx) = mpsc::channel();
    c.submit(Request {
        paths: dirs.clone(),
        directories: dirs.clone(),
        automatic: false,
        concurrency: 1,
        cancel: Arc::new(AtomicBool::new(false)),
        progress: Box::new(move |r| {
            if r.done {
                tx.send(r).unwrap()
            }
        }),
        result: Box::new(move |s| out.lock().unwrap().push(s)),
    });
    for i in 0..129 {
        cache.invalidate(Some(&fixture.root.path().join(format!("unrelated-{i}"))));
    }
    let report = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(report.files, 12);
    for s in inbox.lock().unwrap().drain() {
        cache.publish(t, s, Instant::now());
    }
    cache.finish_missing(t, false, Instant::now());
    assert!(dirs
        .iter()
        .all(|p| cache.cell(p, Instant::now()) == SizeCell::Exact(1)));
}

#[test]
fn visible_lookup_reuses_descendants_and_skips_missing_or_private_paths() {
    let fixture = Fixture::new();
    let child = fixture.root.path().join("child");
    fs::create_dir(&child).unwrap();
    fs::write(child.join("data"), b"123").unwrap();
    let c = fixture.connect(|_| {});
    let mut cache = Cache::default();
    run(&c, &mut cache, &[fixture.root.path().to_owned()], false);
    let (tx, rx) = mpsc::channel();
    c.lookup(
        vec![
            child.clone(),
            fixture.root.path().join("unknown"),
            fixture.root.path().join(".atlas-vault-hidden"),
        ],
        move |hits| tx.send(hits).unwrap(),
    );
    let results = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].path, child);
    assert_eq!(results[0].report.bytes, 3);
}
