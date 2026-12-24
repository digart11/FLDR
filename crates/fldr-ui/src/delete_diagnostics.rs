//! Opt-in counters for one controlled delete at a time. No paths or per-item
//! writes. Each snapshot is a single append, outside the measured phase.
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicU64, Ordering::Relaxed}, OnceLock},
    time::Instant,
};

macro_rules! metrics {
    ($($name:ident),+ $(,)?) => {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy)]
        pub(crate) enum Key { $($name),+, End }
        const NAMES: &[&str] = &[$(stringify!($name)),+];
    };
}

metrics!(
    worker, confirm, route, lock_wait, policy, sid, plan, volume_probe, bin_pins, quota, usage,
    scan, directory, directory_entry, metadata, source_open, metadata_record_open, record_write,
    verification, old_path_probe, recycle_rename, disposition, first_mutation, last_mutation,
    shell_queue, shell_item, shell_submit, shell_perform, shell_success, filesystem_finished,
    progress, watcher_batch, watcher_event, ui_finished, refresh, listed, native_root,
    shell_root, unsupported_path, policy_disabled, sid_failed, volume_ineligible, bin_pin_failed,
    quota_unknown, quota_zero, usage_failed, over_capacity, parent_pin_failed, source_open_failed,
    sharing, attributes, scan_failed, reservation, record_encoding, destination_probe_failed,
    record_open_failed, bin_unusable, permanent_untouched, fast_disabled, overlapping, com_failed,
);

const COUNT: usize = Key::End as usize;
static EPOCH: OnceLock<Instant> = OnceLock::new();
static LOG: OnceLock<Option<PathBuf>> = OnceLock::new();
static SCOPE: OnceLock<Option<PathBuf>> = OnceLock::new();
static ID: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static START: AtomicU64 = AtomicU64::new(0);
static CONFIRMED: AtomicU64 = AtomicU64::new(0);
static CALLS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
static TIME: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

fn now() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
}

pub(crate) fn enabled() -> bool {
    ACTIVE.load(Relaxed) != 0
}

pub(crate) fn begin(id: u64, start: Option<Instant>, paths: &[PathBuf], confirmation_pending: bool) {
    if LOG.get_or_init(|| std::env::var_os("FLDR_DELETE_DIAG").map(PathBuf::from)).is_none() { return; }
    let Some(scope) = SCOPE.get_or_init(|| std::env::var_os("FLDR_DELETE_DIAG_SCOPE").map(PathBuf::from)) else { return; };
    if paths.is_empty() || paths.iter().any(|path| path == scope || !path.starts_with(scope)) { return; }
    ACTIVE.store(0, Relaxed);
    let t = now();
    START.store(t.saturating_sub(start.map_or(0, |time| time.elapsed().as_nanos() as u64)).max(1), Relaxed);
    CONFIRMED.store(if confirmation_pending { 0 } else { START.load(Relaxed) }, Relaxed);
    for value in CALLS.iter().chain(&TIME) { value.store(0, Relaxed); }
    ID.store(id, Relaxed);
    ACTIVE.store(1, Relaxed);
}

pub(crate) fn dispatch_start() -> Option<Instant> {
    LOG.get_or_init(|| std::env::var_os("FLDR_DELETE_DIAG").map(PathBuf::from)).as_ref().map(|_| {
        EPOCH.get_or_init(Instant::now);
        Instant::now()
    })
}

pub(crate) fn matches(id: u64) -> bool { enabled() && ID.load(Relaxed) == id }

pub(crate) fn confirm() {
    if enabled() {
        CONFIRMED.store(now(), Relaxed);
        mark(Key::confirm);
    }
}

pub(crate) fn add(key: Key, count: u64) {
    if enabled() { CALLS[key as usize].fetch_add(count, Relaxed); }
}

pub(crate) fn hit(key: Key) { add(key, 1); }

pub(crate) fn mark(key: Key) {
    if enabled() {
        CALLS[key as usize].fetch_add(1, Relaxed);
        TIME[key as usize].store(now(), Relaxed);
    }
}

pub(crate) fn mutation() {
    if enabled() {
        let stamp = now();
        let _ = TIME[Key::first_mutation as usize].compare_exchange(0, stamp, Relaxed, Relaxed);
        TIME[Key::last_mutation as usize].fetch_max(stamp, Relaxed);
    }
}

pub(crate) struct Timer(Key, u64);

pub(crate) fn timer(key: Key) -> Timer {
    if enabled() {
        CALLS[key as usize].fetch_add(1, Relaxed);
        Timer(key, now())
    } else { Timer(key, 0) }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if self.1 != 0 { TIME[self.0 as usize].fetch_add(now().saturating_sub(self.1), Relaxed); }
    }
}

pub(crate) fn watcher(path: &Path, events: usize) {
    if enabled() && SCOPE.get().and_then(Option::as_ref).is_some_and(|scope| path.starts_with(scope)) {
        hit(Key::watcher_batch);
        add(Key::watcher_event, events as u64);
    }
}

pub(crate) fn listed(path: &Path) {
    if enabled() && TIME[Key::ui_finished as usize].load(Relaxed) != 0
        && SCOPE.get().and_then(Option::as_ref).is_some_and(|scope| path.starts_with(scope))
        && TIME[Key::listed as usize].compare_exchange(0, now(), Relaxed, Relaxed).is_ok()
    {
        snapshot("refresh");
    }
}

pub(crate) fn snapshot(label: &str) {
    if !enabled() { return; }
    let Some(path) = LOG.get().and_then(Option::as_ref) else { return; };
    let start = START.load(Relaxed);
    let confirmed = CONFIRMED.load(Relaxed);
    let mut line = format!("phase={label} id={} dispatch_ms={:.3} confirm_ms={:.3}",
        ID.load(Relaxed), now().saturating_sub(start) as f64 / 1e6,
        confirmed.saturating_sub(start) as f64 / 1e6);
    use std::fmt::Write as _;
    for (i, name) in NAMES.iter().enumerate() {
        let raw = TIME[i].load(Relaxed);
        let calls = CALLS[i].load(Relaxed);
        if raw == 0 && calls == 0 { continue; }
        if matches!(*name, "worker" | "confirm" | "route" | "first_mutation" | "last_mutation" |
            "filesystem_finished" | "ui_finished" | "listed")
        {
            let _ = write!(line, " {name}_at_ms={:.3}", raw.saturating_sub(start) as f64 / 1e6);
        } else {
            let _ = write!(line, " {name}={calls}");
            if raw != 0 { let _ = write!(line, " {name}_ms={:.3}", raw as f64 / 1e6); }
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
