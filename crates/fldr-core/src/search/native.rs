//! Explicitly selected local roots. One writer owns SQLite and the recursive
//! notifications. Readers pin a committed generation, never the writer lock.
use anyhow::{ensure, Result};
use fldr_model::{folder_size::SizeReport, folder_stats::key};
use fldr_win_space::directory::{Change, DirectoryWatcher, StatisticsCursor};
use rusqlite::{params, Connection, OpenFlags};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

mod directories;
mod query;
mod replay;
pub mod viewport;
mod store;
pub use query::{search, search_checked};

const MAX_ROOTS: usize = 16;
const HOT_BYTES: usize = 64 << 20;
const MAX_CHANGES: usize = 4096;
const MAX_DIRECTORIES: usize = 500_000;
type Identity = (u64, [u8; 16]);

// Per-directory coverage counters make removal of an incomplete child reversible.
// An ancestor changes once per refreshed branch, without walking sibling trees.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Summary {
    bytes: u64,
    files: u64,
    folders: u64,
    missing: u64,
    excluded: u64,
}
impl Summary {
    fn own(path: &Path, d: &Directory) -> Self {
        Self {
            bytes: d.own.bytes,
            files: d.own.files,
            folders: 0,
            missing: d.partial as u64,
            excluded: crate::fs::scan_policy::is_statistics_excluded(path) as u64,
        }
    }
    fn replace(&mut self, old: Self, new: Self) -> Result<()> {
        let change = |base: u64, from: u64, to: u64| {
            base.checked_sub(from)
                .and_then(|n| n.checked_add(to))
                .ok_or_else(|| anyhow::anyhow!("Inconsistent folder totals"))
        };
        self.bytes = change(self.bytes, old.bytes, new.bytes)?;
        self.files = change(self.files, old.files, new.files)?;
        self.folders = change(self.folders, old.folders, new.folders)?;
        self.missing = change(self.missing, old.missing, new.missing)?;
        self.excluded = change(self.excluded, old.excluded, new.excluded)?;
        Ok(())
    }
    fn save(self, db: &Connection, id: i64) -> Result<()> {
        db.prepare_cached("INSERT OR REPLACE INTO subtotal(dir,bytes,files,folders,missing,excluded) VALUES(?,?,?,?,?,?)")?
          .execute(params![id,self.bytes,self.files,self.folders,self.missing,self.excluded])?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LocalTotals {
    files: u64,
    bytes: u64,
}

#[derive(Clone)]
struct Directory {
    id: i64,
    parent: i64,
    identity: Identity,
    hidden: bool,
    partial: bool,
    ignore_rules: bool,
    own: LocalTotals,
    summary: Summary,
    name_mask: u64,
    // None means retrieve the bounded pages directly from SQLite.
    pages: Option<Arc<Vec<Vec<u8>>>>,
}

#[derive(Default, Clone)]
struct Tree {
    dirs: directories::Directories,
    memory: usize,
}

struct Scope {
    root: PathBuf,
    tree: Tree,
    // Restored and interrupted generations supply live-checked name hints only.
    watching: Option<Arc<Pending>>,
}

impl Scope {
    fn needs_recovery(&self) -> bool {
        self.watching.as_ref().is_none_or(|watch| {
            match *watch.retry.lock().unwrap() {
                None => watch.gap.load(Ordering::Acquire),
                Some(Retry::After(due)) => Instant::now() >= due,
                Some(Retry::WhenChanged(epoch)) => watch.epoch.load(Ordering::Acquire) != epoch,
                Some(Retry::Manual) => false,
            }
        })
    }
}

// No timers. An explicit refresh can always retry. A full tree which cannot
// fit must not restart a doomed build on each viewport, query or wake.
enum Retry {
    After(Instant),
    WhenChanged(u64),
    Manual,
}

#[derive(Default)]
struct Pending {
    retry: Mutex<Option<Retry>>,
    observed_pending: AtomicBool,
    paths: Mutex<BTreeSet<PathBuf>>,
    applying: Mutex<BTreeSet<PathBuf>>,
    gap: AtomicBool,
    epoch: AtomicU64,
    committed: AtomicU64,
}
impl Pending {
    fn begin_batch(&self) -> (u64, BTreeSet<PathBuf>) {
        let mut pending = self.paths.lock().unwrap();
        *self.applying.lock().unwrap() = pending.clone();
        (self.epoch.load(Ordering::Acquire), std::mem::take(&mut *pending))
    }


    // An update transaction rolled back. Keep the watch and merge back the
    // exact paths that were taken from its queue, including concurrent events.
    fn defer(&self, err: &anyhow::Error) -> bool {
        let mut paths = self.paths.lock().unwrap();
        let mut applying = self.applying.lock().unwrap();
        let new_changes = !paths.is_empty();
        paths.append(&mut applying);
        if paths.len() > MAX_CHANGES {
            paths.clear();
            self.gap.store(true, Ordering::Release);
        }
        let mut retry = self.retry.lock().unwrap();
        let first = retry.is_none();
        *retry = Some(if self.gap.load(Ordering::Acquire) {
            Retry::After(Instant::now())
        } else if err.is::<store::DirectoryLimit>() && !new_changes {
            Retry::WhenChanged(self.epoch.load(Ordering::Acquire))
        } else {
            Retry::After(Instant::now() + if first { Duration::ZERO } else { Duration::from_secs(5) })
        });
        first
    }

    fn ready(&self) -> bool {
        !self.gap.load(Ordering::Acquire)
            && self.epoch.load(Ordering::Acquire) == self.committed.load(Ordering::Acquire)
    }

    fn reader_ready(&self) -> bool {
        if self.ready() { return true; }
        self.observed_pending.store(true, Ordering::Release);
        self.ready()
    }

    // Do not let an unrelated noisy subtree stall every visible sibling.
    // Keep paths visible to readers during the whole SQLite transaction.
    fn clean_for(&self, path: &Path) -> bool {
        if self.reader_ready() { return true; }
        let pending = self.paths.lock().unwrap();
        let applying = self.applying.lock().unwrap();
        !self.gap.load(Ordering::Acquire)
            && !pending.iter().chain(applying.iter()).any(|p| overlap(p, path))
    }

    fn record(&self, changes: Vec<Change>, cache: &Path) -> bool {
        if self.gap.load(Ordering::Acquire) {
            return false;
        }
        let mut paths = self.paths.lock().unwrap();
        let mut relevant = false;
        let mut push = |path: PathBuf| {
            let path = key(&path);
            if !under_cache(&path, cache) {
                relevant = true;
                if paths.len() < MAX_CHANGES || paths.contains(&path) {
                    paths.insert(path);
                } else {
                    self.gap.store(true, Ordering::Release);
                }
            }
        };
        for change in changes {
            match change {
                Change::Upsert(p) | Change::Remove(p) => push(p),
                Change::Rename { from, to } => {
                    push(from);
                    push(to);
                }
                Change::Rescan | Change::Disabled => self.gap.store(true, Ordering::Release),
            }
        }
        // A deferred batch can remain nonempty. SQLite's own writes must
        // neither wake it nor count as evidence that capacity has changed.
        if !relevant && !self.gap.load(Ordering::Acquire) {
            return false;
        }
        self.epoch.fetch_add(1, Ordering::AcqRel);
        true
    }
}

pub enum Command {
    Add(PathBuf),
    Forget(PathBuf),
    Refresh,
    Pause,
    Resume,
    Clear,
}
enum Work {
    User(Command),
    Changed,
    Reconcile(Option<PathBuf>, flume::Sender<()>),
    Viewport(PathBuf, Vec<PathBuf>, flume::Sender<()>),
}
struct Shared {
    roots: RwLock<Vec<Arc<Scope>>>,
    status: Mutex<String>,
    cancel: AtomicBool,
    paused: AtomicBool,
    revision: AtomicU64,
    db: PathBuf,
    tx: flume::Sender<Work>,
}

impl Shared {
    fn set_status(&self, text: impl Into<String>) {
        *self.status.lock().unwrap() = text.into();
    }
    fn roots(&self) -> Vec<Arc<Scope>> {
        self.roots.read().unwrap().clone()
    }
    fn publish(&self, roots: Vec<Arc<Scope>>) {
        let mut current = self.roots.write().unwrap();
        *current = roots;
        self.revision.fetch_add(1, Ordering::AcqRel);
        viewport::notify();
    }
    fn describe(&self) {
        if self.paused.load(Ordering::Acquire) {
            self.set_status("Paused");
            return;
        }
        let roots = self.roots();
        if roots.is_empty() {
            self.set_status("Off");
            return;
        }
        let mut entries = 0;
        let mut partial = false;
        let mut stale = false;
        for scope in &roots {
            stale |= scope
                .watching
                .as_ref()
                .is_none_or(|watch| watch.gap.load(Ordering::Acquire) || watch.retry.lock().unwrap().is_some());
            if scope.tree.dirs.compact() {
                // The persisted root already accounts for all descendants.
                if let Some(d) = scope.tree.dirs.get(&scope.root) {
                    entries += d.summary.files + d.summary.folders + 1;
                    partial |= d.summary.missing != 0;
                }
            } else {
                for (_, dir) in &scope.tree.dirs {
                    entries += dir.own.files + 1;
                    partial |= dir.partial;
                }
            }
        }
        let label = if stale {
            "Cached · refresh needed"
        } else if partial {
            "Active · partial"
        } else {
            "Active"
        };
        self.set_status(format!("{label} · {} roots · {entries} items", roots.len()));
    }
}

static GLOBAL: OnceLock<Arc<Shared>> = OnceLock::new();

fn location() -> Option<PathBuf> {
    crate::fs::stats_cache::path()?
        .parent()
        .map(|p| key(&p.join("Catalog").join("names-v1.db")))
}
fn init(db: PathBuf) -> Arc<Shared> {
    let (tx, rx) = flume::bounded(32);
    let state = Arc::new(Shared {
        roots: RwLock::default(),
        status: Mutex::new("Off".to_owned()),
        cancel: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        revision: AtomicU64::new(0),
        db,
        tx,
    });
    let owner = state.clone();
    if std::thread::Builder::new()
        .name("fldr-catalog".into())
        .spawn(move || {
            if let Err(e) = serve(&owner, &rx) {
                owner.publish(vec![]);
                owner.set_status(format!("Unavailable · {e}"));
            }
        })
        .is_err()
    {
        state.set_status("Index worker unavailable");
    }
    state
}

/// Called at startup from a background worker. No new database or drive scan.
pub fn restore() {
    if let Some(db) = location().filter(|p| p.is_file()) {
        GLOBAL.get_or_init(|| init(db));
    }
}
pub fn command(cmd: Command) {
    let Some(db) = location() else { return };
    let shared = GLOBAL.get_or_init(|| init(db));
    if matches!(cmd, Command::Pause | Command::Clear | Command::Forget(_)) {
        shared.cancel.store(true, Ordering::Release);
    }
    shared.set_status("Queued…");
    if shared.tx.try_send(Work::User(cmd)).is_err() {
        shared.set_status("Busy · retry");
    }
}
pub fn status() -> String {
    GLOBAL
        .get()
        .map_or_else(|| "Off".into(), |s| s.status.lock().unwrap().clone())
}
pub fn locations() -> String {
    let roots = GLOBAL.get().map(|s| s.roots()).unwrap_or_default();
    if roots.is_empty() {
        return "None".to_owned();
    }
    roots
        .iter()
        .map(|s| s.root.display().to_string())
        .collect::<Vec<_>>()
        .join(" · ")
}
pub fn paused() -> bool {
    GLOBAL
        .get()
        .is_some_and(|s| s.paused.load(Ordering::Acquire))
}
pub fn revision() -> u64 {
    GLOBAL
        .get()
        .map_or(0, |s| s.revision.load(Ordering::Acquire))
}
pub fn covers(path: &Path) -> bool {
    coverage(path, true)
}
pub fn has_hints(path: &Path) -> bool {
    coverage(path, false)
}
fn coverage(path: &Path, require_live: bool) -> bool {
    let path = key(path);
    GLOBAL.get().is_some_and(|s| {
        !s.paused.load(Ordering::Acquire)
            && s.roots.read().unwrap().iter().any(|root| {
                root.tree.dirs.get(&path).is_some_and(|d| {
                    !require_live
                        || (d.summary.missing == 0
                            && root.watching.as_ref().is_some_and(|w| w.reader_ready()))
                })
            })
    })
}
pub fn enabled() -> bool {
    GLOBAL
        .get()
        .is_some_and(|s| !s.paused.load(Ordering::Acquire) && !s.roots.read().unwrap().is_empty())
}

fn local(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(path.components().next(),Some(Component::Prefix(p)) if matches!(p.kind(),Prefix::Disk(_)))
}
fn safe(path: &Path) -> bool {
    local(path)
        && !crate::fs::scan_policy::is_scan_excluded(path)
        && path.ancestors().all(|p| {
            !fldr_win_space::directory::is_cloud_placeholder(p)
                && std::fs::symlink_metadata(p).is_ok_and(|m| {
                    use std::os::windows::fs::MetadataExt;
                    !fldr_win_space::directory::skip_statistics_entry(m.file_attributes())
                })
        })
}
fn identity(path: &Path) -> Option<Identity> {
    StatisticsCursor::open(path).ok()?.identity()
}

fn request_reconciliation(state: &Shared, base: Option<&Path>) {
    let base = base.map(key);
    if state
        .roots
        .read()
        .unwrap()
        .iter()
        .any(|s| s.needs_recovery() && base.as_ref().is_none_or(|p| p.starts_with(&s.root)))
    {
        // Called on worker threads only. Give a short replay a chance to
        // finish before starting a second recursive walk for the same tree.
        let (done, reply) = flume::bounded(1);
        if state.tx.try_send(Work::Reconcile(base, done)).is_ok() {
            let _ = reply.recv_timeout(Duration::from_millis(120));
        }
    }
}

// The existing statistics coordinator still decides which rows may show sizes.
fn total(scope: &Scope, path: &Path, automatic: bool) -> Option<SizeReport> {
    let watch = scope.watching.as_ref()?;
    if !watch.reader_ready() {
        return None;
    }
    let dir = scope.tree.dirs.get(path)?;
    let s = dir.summary;
    if s.missing != 0
        || (automatic && s.excluded != 0)
        || !safe(path)
        || identity(path)? != dir.identity
        || !watch.reader_ready()
    {
        return None;
    }
    Some(SizeReport {
        bytes: s.bytes,
        files: s.files,
        folders: s.folders,
        done: true,
        ..Default::default()
    })
}
pub(crate) fn folder_size(path: &Path, automatic: bool) -> Option<SizeReport> {
    let state = GLOBAL.get()?;
    if state.paused.load(Ordering::Acquire) {
        return None;
    }
    let p = key(path);
    request_reconciliation(state, Some(&p));
    let generation = revision();
    let root = state.roots().into_iter().find(|r| p.starts_with(&r.root))?;
    let report = total(&root, &p, automatic)?;
    (revision() == generation).then_some(report)
}

/// Supply a disk-analysis view from one complete local generation. All rows
/// are descriptive only. Cleanup candidate planning must still inspect files.
pub(crate) fn visit_tree(
    path: &Path,
    stop: impl Fn() -> bool,
    mut row: impl FnMut(&Path, Option<(&str, u64)>) -> bool,
) -> bool {
    let Some(state) = GLOBAL.get() else {
        return false;
    };
    let version = revision();
    let path = key(path);
    if !covers(&path) || !safe(&path) {
        return false;
    }
    let Some(root) = state
        .roots()
        .into_iter()
        .find(|r| path.starts_with(&r.root))
    else {
        return false;
    };
    let Some(watch) = root.watching.as_ref() else {
        return false;
    };
    let mut db = None;
    for (p, d) in root
        .tree
        .dirs
        .range(path.clone()..)
        .take_while(|(p, _)| p.starts_with(&path))
    {
        if stop() || !watch.ready() || d.partial || identity(p) != Some(d.identity) || !row(p, None)
        {
            return false;
        }
        let mut visit = |page: &[u8]| {
            if stop() || !watch.ready() { return Ok(false); }
            store::records(page, 0, |name, _, _, bytes| Ok(row(p, Some((name, bytes)))))
        };
        if let Some(pages) = &d.pages {
            for page in pages.iter() {
                if !matches!(visit(page), Ok(true)) { return false; }
            }
        } else if d.own.files != 0 {
            if db.is_none() {
                let Ok(reader) = store::reader(&state.db) else { return false };
                db = Some(reader);
            }
            if !matches!(store::checked_pages(db.as_ref().unwrap(), d, visit), Ok(true)) {
                return false;
            }
        }
    }
    watch.ready() && version == revision()
}

struct Worker<'a> {
    shared: &'a Arc<Shared>,
    db: Connection,
    watches: HashMap<PathBuf, DirectoryWatcher>,
}

fn serve(state: &Arc<Shared>, rx: &flume::Receiver<Work>) -> Result<()> {
    let _priority = fldr_win_space::storage::BackgroundStatisticsPriority::enter();
    let (db, _lease) = store::open(&state.db)?;
    let mut worker = Worker {
        shared: state,
        db,
        watches: HashMap::new(),
    };
    state.paused.store(
        worker
            .db
            .query_row("SELECT paused FROM settings", [], |r| r.get(0))?,
        Ordering::Release,
    );
    let result = store::restore(&worker.db);
    if let Ok(roots) = result {
        state.publish(roots);
        state.describe();
    } else {
        state.set_status("Index damaged · clear and reindex");
    }
    while let Ok(msg) = rx.recv() {
        let result = match msg {
            Work::User(cmd) => worker.user(cmd),
            Work::Reconcile(base, done) if !state.paused.load(Ordering::Acquire) => {
                let r = worker.reconcile(base.as_deref());
                let _ = done.try_send(());
                r
            }
            Work::Viewport(parent, paths, done) => {
                if !state.paused.load(Ordering::Acquire) {
                    for scope in state.roots() {
                        if scope.needs_recovery() && (parent.starts_with(&scope.root) || paths.contains(&scope.root)) {
                            if let Err(e) = worker.reconcile(Some(&scope.root)) {
                                state.set_status(format!("Index stopped · {e}"));
                            }
                        }
                    }
                }
                let _ = done.try_send(());
                Ok(())
            }
            Work::Changed => {
                std::thread::sleep(Duration::from_millis(90));
                Ok(())
            }
            Work::Reconcile(_, _) => Ok(()),
        };
        if let Err(err) = result {
            state.set_status(format!("Index stopped · {err}"));
        }
        for scope in state.roots() {
            if let Some(pending) = &scope.watching {
                if pending.gap.load(Ordering::Acquire) {
                    if worker.watches.remove(&scope.root).is_some() {
                        *pending.retry.lock().unwrap() = None;
                        state.revision.fetch_add(1, Ordering::AcqRel);
                        viewport::notify();
                        state.set_status("Changes missed · refresh needed");
                    }
                } else if !pending.ready() && pending.retry.lock().unwrap().is_none() {
                    if let Err(e) = worker.update(&scope, pending) {
                        worker.defer_update(pending, &e);
                    }
                }
            }
        }
    }
    Ok(())
}

impl Worker<'_> {
    fn user(&mut self, cmd: Command) -> Result<()> {
        let state = self.shared;
        state.cancel.store(false, Ordering::Release);
        match cmd {
            Command::Add(path) => {
                ensure!(
                    !state.paused.load(Ordering::Acquire),
                    "Resume indexing first"
                );
                let p = key(&path);
                ensure!(
                    local(&p) && safe(&p) && !under_cache(&p, state.db.parent().unwrap()),
                    "Choose an accessible local folder"
                );
                use fldr_model::automatic_stats::StorageKind;
                ensure!(
                    matches!(
                        fldr_win_space::storage::catalog_storage(&p),
                        StorageKind::Ssd | StorageKind::Hdd | StorageKind::FixedUnknown
                    ),
                    "Choose a local fixed drive"
                );
                let roots = state.roots();
                ensure!(roots.len() < MAX_ROOTS, "Limit of 16 roots");
                ensure!(
                    !roots.iter().any(|r| overlap(&r.root, &p)),
                    "Already covered or overlapping · remove the other root first"
                );
                self.build(p)?;
            }
            Command::Forget(path) => {
                let p = key(&path);
                let mut roots = state.roots();
                let pos = roots
                    .iter()
                    .position(|r| p.starts_with(&r.root))
                    .ok_or_else(|| anyhow::anyhow!("No index for this folder"))?;
                let scope = roots.remove(pos);
                store::remove(&self.db, &scope.root)?;
                self.watches.remove(&scope.root);
                state.publish(roots);
            }
            Command::Clear => {
                self.db.execute_batch("BEGIN IMMEDIATE; DELETE FROM page; DELETE FROM dir; DELETE FROM roots; UPDATE settings SET paused=0; COMMIT; PRAGMA wal_checkpoint(TRUNCATE);")?;
                self.watches.clear();
                state.paused.store(false, Ordering::Release);
                state.publish(vec![]);
            }
            Command::Pause => {
                self.db.execute("UPDATE settings SET paused=1", [])?;
                state.paused.store(true, Ordering::Release);
                self.watches.clear();
                state.publish(
                    state
                        .roots()
                        .iter()
                        .map(|r| {
                            Arc::new(Scope {
                                root: r.root.clone(),
                                tree: r.tree.clone(),
                                watching: None,
                            })
                        })
                        .collect(),
                );
            }
            Command::Refresh | Command::Resume => {
                self.db.execute("UPDATE settings SET paused=0", [])?;
                state.paused.store(false, Ordering::Release);
                if matches!(cmd, Command::Resume) {
                    self.reconcile(None)?;
                } else {
                    self.refresh()?;
                }
            }
        }
        state.describe();
        Ok(())
    }

    fn refresh(&mut self) -> Result<()> {
        for s in self.shared.roots() {
            if self.shared.cancel.load(Ordering::Acquire) {
                break;
            }
            ensure!(
                safe(&s.root) && identity(&s.root) == s.tree.dirs.get(&s.root).map(|d| d.identity),
                "Volume or root changed · remove and add again"
            );
            self.build(s.root.clone())?;
        }
        self.shared.describe();
        Ok(())
    }
    fn watch(&self, root: &Path) -> Result<(Arc<Pending>, DirectoryWatcher)> {
        let state = self.shared;
        let pending = Arc::new(Pending::default());
        let notify = pending.clone();
        let tx = state.tx.clone();
        let cache = state.db.parent().unwrap().to_owned();
        let watcher = DirectoryWatcher::statistics(root, move |events| {
            if notify.record(events, &cache) && tx.is_empty() {
                let _ = tx.try_send(Work::Changed);
            }
        })?;
        Ok((pending, watcher))
    }
    fn build(&mut self, root: PathBuf) -> Result<()> {
        let state = self.shared;
        state.set_status("Indexing…");
        let (pending, watcher) = self.watch(&root)?;
        let checkpoint = replay::sample(&root);
        let mut tree = Tree::default();
        let tx = self.db.transaction()?;
        store::remove(&tx, &root)?;
        tx.execute(
            "INSERT INTO roots(path) VALUES(?)",
            [root
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid path"))?],
        )?;
        let mut scan = store::Scan::new(&tx, state, &root, &mut tree);
        scan.initial = Some(Vec::new());
        scan.branch(root.clone(), 0, false, 0)?;
        if let Some(mut refs) = scan.initial.take() {
            refs.sort_unstable();
            for pair in refs.windows(2) {
                if pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1 {
                    scan.verify.insert(pair[0].0);
                }
            }
        }
        let mut ambiguous = BTreeSet::new();
        Self::alias_parents(&tx, state, scan.tree, &scan.verify, &mut ambiguous)?;
        for path in ambiguous {
            scan.refresh(&path)?;
        }
        ensure!(
            !pending.gap.load(Ordering::Acquire) && !state.cancel.load(Ordering::Acquire),
            "Interrupted · refresh needed"
        );
        if let Some(at) = checkpoint {
            replay::commit(&tx, &root, at)?;
        }
        tx.commit()?;
        tree.dirs.finish_load();
        self.watches.insert(root.clone(), watcher);
        let mut roots = state.roots();
        roots.retain(|r| r.root != root);
        roots.push(Arc::new(Scope {
            root,
            tree,
            watching: Some(pending),
        }));
        state.publish(roots);
        Ok(())
    }
    fn defer_update(&self, watch: &Pending, error: &anyhow::Error) {
        self.shared.set_status(format!("Refresh needed · {error}"));
        if watch.defer(error) {
            self.shared.revision.fetch_add(1, Ordering::AcqRel);
            viewport::notify();
        }
    }

    fn acknowledge_unchanged(&self, watch: &Pending, epoch: u64) {
        watch.committed.store(epoch, Ordering::Release);
        watch.applying.lock().unwrap().clear();
        let recovered = watch.retry.lock().unwrap().take().is_some();
        // No new generation is needed. A reader which saw this transaction
        // pending still needs one wake to replace its provisional answer.
        if watch.observed_pending.swap(false, Ordering::AcqRel) || recovered {
            self.shared.revision.fetch_add(1, Ordering::AcqRel);
            viewport::notify();
        }
        if recovered { self.shared.describe(); }
    }

    fn update(&mut self, scope: &Scope, watch: &Arc<Pending>) -> Result<()> {
        if watch.gap.load(Ordering::Acquire) {
            self.shared.set_status("Changes missed · refresh needed");
            return Ok(());
        }
        let (epoch, paths) = watch.begin_batch();
        if paths.is_empty() {
            return Ok(());
        }
        ensure!(
            safe(&scope.root)
                && identity(&scope.root) == Some(scope.tree.dirs[&scope.root].identity),
            "Root changed"
        );
        let mut links = std::collections::HashSet::new();
        for p in &paths {
            if let Some(parent) = p.parent().filter(|p| scope.tree.dirs.contains_key(*p)) {
                if !safe(parent) {
                    continue;
                }
                if let Some((id, n, _)) = fldr_win_space::directory::link_metadata(p) {
                    if n > 1 {
                        links.insert(id);
                    }
                }
            }
        }
        let mut parents = BTreeSet::new();
        for path in &paths {
            if let Some(p) = path.parent().filter(|p| p.starts_with(&scope.root)) {
                parents.insert(p.to_owned());
            }
        }
        Self::alias_parents(&self.db, self.shared, &scope.tree, &links, &mut parents)?;
        if !parents.iter().any(|p| scope.tree.dirs.contains_key(p)) {
            // A protected or excluded branch did not contribute to any totals.
            self.acknowledge_unchanged(watch, epoch);
            return Ok(());
        }
        let mut tree = scope.tree.clone();
        let previous = self.db.total_changes();
        let tx = self.db.transaction()?;
        let mut scan = store::Scan::new(&tx, self.shared, &scope.root, &mut tree);
        scan.verify = links;
        let mut removals = BTreeSet::new();
        // Refreshing an unchanged parent alone cannot detect a revoked ACL.
        // Recheck affected children. Removed / moved names are reconciled below.
        for p in &paths {
            if let Some(dir) = scan.tree.dirs.get(p) {
                if !p.try_exists()? {
                    if let Some(parent) = p.parent().filter(|p| parents.contains(*p)) {
                        removals.insert(parent.to_owned());
                    }
                } else if !safe(p) || identity(p) != Some(dir.identity) {
                    anyhow::bail!("Directory access or identity changed")
                }
            }
        }
        scan.refresh_parents(&parents, &removals)?;
        ensure!(!watch.gap.load(Ordering::Acquire), "Coverage lost");
        tx.commit()?;
        if self.db.total_changes() == previous {
            self.acknowledge_unchanged(watch, epoch);
            return Ok(());
        }
        let mut roots = self.shared.roots();
        for old in &mut roots {
            if old.root == scope.root {
                *old = Arc::new(Scope {
                    root: scope.root.clone(),
                    tree,
                    watching: Some(watch.clone()),
                });
                break;
            }
        }
        // Make the coverage fence and the matching rows visible together.
        {
            let mut current = self.shared.roots.write().unwrap();
            *current = roots;
            watch.committed.store(epoch, Ordering::Release);
            watch.applying.lock().unwrap().clear();
            *watch.retry.lock().unwrap() = None;
            watch.observed_pending.store(false, Ordering::Release);
            self.shared.revision.fetch_add(1, Ordering::AcqRel);
        }
        viewport::notify();
        self.shared.describe();
        Ok(())
    }
}
// Compare the private cache conservatively even on case-sensitive volumes.
// User names themselves always retain the filesystem's original spelling.
fn under_cache(path: &Path, cache: &Path) -> bool {
    path.starts_with(cache)
        || path.ancestors().any(|p| {
            p.as_os_str().len() == cache.as_os_str().len()
                && p.to_string_lossy().to_lowercase() == cache.to_string_lossy().to_lowercase()
        })
}
fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests;
