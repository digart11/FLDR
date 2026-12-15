//! Disposable, deterministic scanner benchmark. No release build is required.
//! --tree <root> measures coordinator delivery. FLDR_STATS_CASE selects siblings or auto.
//! --create <new-root> creates fixtures; <root> scans the same fixtures seven times.
#![allow(unsafe_code)]
use std::{alloc::{GlobalAlloc, Layout, System}, path::Path, sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}, time::Instant};

struct CountingAllocator;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOCS.fetch_add(1, Relaxed);
            let live = LIVE.fetch_add(layout.size() as u64, Relaxed) + layout.size() as u64;
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        unsafe { System.dealloc(ptr, layout); }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[cfg(windows)]
fn cpu_ns() -> u64 {
    #[link(name = "kernel32")]
    extern "system" { fn GetProcessTimes(process: isize, created: *mut u64, exited: *mut u64, kernel: *mut u64, user: *mut u64) -> i32; }
    let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
    assert_ne!(unsafe { GetProcessTimes(-1, &mut created, &mut exited, &mut kernel, &mut user) }, 0);
    (kernel + user) * 100
}
#[cfg(not(windows))]
fn cpu_ns() -> u64 { 0 }

fn create(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir(root)?; // Never populate an existing directory.
    std::fs::write(root.join("fixture-version"), b"fileop-folder-stats-v1")?;
    let flat = root.join("small");
    std::fs::create_dir(&flat)?;
    for index in 0..12_000 { std::fs::write(flat.join(format!("file-{index:05}")), [7; 32])?; }
    let nested = root.join("nested");
    for index in 0..128 {
        let dir = nested.join(format!("branch-{}", index / 16)).join(format!("leaf-{index}"));
        std::fs::create_dir_all(&dir)?;
        for file in 0..32 { std::fs::write(dir.join(format!("file-{file}")), vec![3; file + 1])?; }
        std::fs::create_dir(dir.join("empty"))?;
    }
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args_os().collect();
    #[cfg(windows)]
    if args.len() == 3 && args[1] == "--tree" { return tree(Path::new(&args[2])); }
    if args.len() == 3 && args[1] == "--create" { create(Path::new(&args[2])).unwrap(); return; }
    assert_eq!(args.len(), 2, "usage: folder_stats_bench [--create] <fixture-root>");
    let root = Path::new(&args[1]);
    assert_eq!(std::fs::read(root.join("fixture-version")).unwrap(), b"fileop-folder-stats-v1");
    println!("workload,mode,run,wall_us,cpu_us,allocations,peak_extra_heap_bytes,files,folders,bytes,descendants");
    for workload in ["small", "nested"] {
        for mode in ["raw", "manual-reference", "manual", "automatic"] {
            for run in 0..8 { // Run zero warms caches; omit it from the output.
                let path = root.join(workload);
                let cancel = AtomicBool::new(false);
                let descendants = AtomicU64::new(0);
                let allocs = ALLOCS.load(Relaxed);
                let live = LIVE.load(Relaxed);
                PEAK.store(live, Relaxed);
                let cpu = cpu_ns();
                let wall = Instant::now();
                let report = if mode == "automatic" {
                    atlas_core::fs::folder_size::scan_automatic(vec![path], &cancel, 1, |_| {}, |_| { descendants.fetch_add(1, Relaxed); })
                } else if mode == "manual-reference" {
                    atlas_core::fs::folder_size::scan_with_stats(vec![path], &cancel,
                        |p| atlas_core::vault::is_private_path(p) || atlas_core::vault::live::is_private(p),
                        |_| {}, |_| { descendants.fetch_add(1, Relaxed); })
                } else if mode == "manual" {
                    atlas_core::fs::folder_size::scan_manual(vec![path], &cancel, |_| {}, |_| { descendants.fetch_add(1, Relaxed); })
                } else {
                    atlas_core::fs::folder_size::scan_with_stats(vec![path], &cancel, |_| false, |_| {}, |_| { descendants.fetch_add(1, Relaxed); })
                };
                let elapsed = wall.elapsed().as_micros();
                let cpu = (cpu_ns() - cpu) / 1000;
                let allocs = ALLOCS.load(Relaxed) - allocs;
                let peak = PEAK.load(Relaxed).saturating_sub(live);
                assert!(report.done && !report.cancelled && report.errors == 0 && report.skipped == 0, "{report:?}");
                let expected = if workload == "small" { (12_000, 0, 384_000, 1) } else { (4096, 264, 67_584, 265) };
                assert_eq!((report.files, report.folders, report.bytes, descendants.load(Relaxed)), expected);
                if run > 0 { println!("{workload},{},{run},{elapsed},{cpu},{allocs},{peak},{},{},{},{}", mode, report.files, report.folders, report.bytes, descendants.load(Relaxed)); }
            }
        }
    }
}

#[cfg(windows)]
fn tree(root: &Path) {
    use atlas_model::folder_stats::{Cache, Inbox, SizeCell};
    use atlas_core::fs::statistics::{Coordinator, Request};
    use std::{path::PathBuf, sync::{Arc, Mutex, mpsc}, time::Duration};
    #[link(name="kernel32")]
    extern "system" {
        fn GetProcessIoCounters(handle: isize, counters: *mut [u64;6]) -> i32;
        fn GetProcessHandleCount(handle: isize, count: *mut u32) -> i32;
    }
    fn counters() -> (u64,u64,u32) {
        let mut io = [0;6];
        let mut handles = 0;
        unsafe {
            assert_ne!(GetProcessIoCounters(-1,&mut io),0);
            assert_ne!(GetProcessHandleCount(-1,&mut handles),0);
        }
        (io[0],io[2],handles)
    }
    // Loading User32 for the first hidden watcher initializes process-wide
    // handles. Prime and close one watcher before comparing handle counts.
    if std::env::var_os("FLDR_STATS_IDLE").is_some() {
        drop(atlas_win_space::directory::DirectoryWatcher::statistics(root, |_| {}).unwrap());
    }
    let baseline = counters();
    let children = || {
        let mut p: Vec<_> = root.read_dir().unwrap().flatten()
            .filter(|e| e.file_type().is_ok_and(|m| m.is_dir())).map(|e| e.path()).collect();
        p.sort();
        p.truncate(96);
        p
    };
    let (changed, events) = mpsc::channel();
    let mut cache = Cache::default();
    let coordinator = Coordinator::connect(move |changes| { let _ = changed.send(changes); });
    let mut run = |mode: &str, paths: Vec<PathBuf>, automatic: bool| {
        let start = Instant::now();
        let cpu = cpu_ns();
        let io = counters();
        let live = LIVE.load(Relaxed);
        PEAK.store(live, Relaxed);
        cache.set_visible(paths.clone());
        coordinator.visible(&paths);
        let mut first = None;
        let mut emitted = 0;
        for chunk in paths.chunks(if automatic {2} else {128}) {
            let ticket = if automatic { cache.begin_automatic(chunk,Instant::now()) }
                else {cache.calculate(chunk,Instant::now())}.unwrap();
            let (tx,rx) = mpsc::channel();
            let inbox = Arc::new(Mutex::new(Inbox::new(chunk)));
            let out = inbox.clone();
            coordinator.submit(Request {
                paths:chunk.to_vec(),directories:chunk.to_vec(),automatic,concurrency:2,
                cancel:Arc::new(AtomicBool::new(false)),
                progress:Box::new(move |r| tx.send(r).unwrap()),
                result:Box::new(move |s| out.lock().unwrap().push(s)),
            });
            loop {
                let r = rx.recv_timeout(Duration::from_secs(120)).unwrap();
                for batch in events.try_iter() { for change in batch { cache.mutation(&change); } }
                for s in inbox.lock().unwrap().drain() {
                    emitted += 1;
                    cache.publish(ticket,s,Instant::now());
                }
                if first.is_none() && chunk.iter().any(|p| matches!(cache.cell(p,Instant::now()),SizeCell::Exact(_))) {
                    first = Some(start.elapsed().as_micros());
                }
                if r.done {
                    cache.finish_missing(ticket,r.cancelled,Instant::now());
                    assert_eq!((r.skipped,r.errors,r.cancelled),(0,0,false),"{r:?}");
                    break
                }
            }
        }
        let mut totals = (0,0,0);
        for p in &paths {
            assert!(matches!(cache.cell(p,Instant::now()),SizeCell::Exact(_)),"{p:?}");
            let r = &cache.entry(p).unwrap().stats.report;
            totals.0+=r.bytes;totals.1+=r.files;totals.2+=r.folders;
        }
        let wall=start.elapsed().as_micros();
        let end = counters();
        println!("{mode} visible={} first_us={} all_us={wall} cpu_us={} reads={} other={} handles={} live={} peak_extra={} delivered={emitted} totals={totals:?}",
            paths.len(),first.unwrap(),(cpu_ns()-cpu)/1000,end.0-io.0,end.1-io.1,end.2,LIVE.load(Relaxed),
            PEAK.load(Relaxed).saturating_sub(live));
    };
    let mode = std::env::var("FLDR_STATS_CASE").unwrap_or_default();
    if mode=="siblings" {
        run("siblings",children(),false);
        run("repeat",children(),false);
    } else if mode=="auto" {
        run("auto",children().into_iter().take(12).collect(),true);
    } else {
        run("parent",vec![root.into()],false);
        run("repeat",vec![root.into()],false);
        run("children",children(),false);
    }
    if std::env::var_os("FLDR_STATS_IDLE").is_some() {
        std::thread::sleep(Duration::from_millis(250));
        let io=counters();
        let cpu=cpu_ns();
        let live=LIVE.load(Relaxed);
        std::thread::sleep(Duration::from_secs(10));
        let end=counters();
        println!("idle_us={} reads={} other={} handles={} live={} end_live={}",(cpu_ns()-cpu)/1000,
            end.0-io.0,end.1-io.1,end.2,live,LIVE.load(Relaxed));
        let start=Instant::now();
        drop(coordinator);
        while counters().2>baseline.2 && start.elapsed()<Duration::from_secs(1) {std::thread::sleep(Duration::from_millis(1));}
        println!("shutdown_us={} handles_before={} handles_after={}",start.elapsed().as_micros(),baseline.2,counters().2);
    }
}
