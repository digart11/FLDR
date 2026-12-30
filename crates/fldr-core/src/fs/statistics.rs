//! Process-wide, demand-driven statistics worker. The UI owns only display
//! snapshots. No directory handle or watch belongs to a traversal thread.
use super::folder_size::{calculate, calculate_automatic, Reuse};
use fldr_model::{
    folder_size::SizeReport,
    folder_stats::{key, DirectoryStats},
};
#[cfg(windows)]
use fldr_win_space::directory::{Change, DirectoryWatcher, StatisticsCursor};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

const BUDGET: usize = 32 * 1024 * 1024;
const WATCH_LIMIT: usize = 16;
const BURST_LIMIT: usize = 512;
const RETIRE: Duration = Duration::from_secs(60);
type Identity = (u64, [u8; 16]);

#[derive(Clone, Copy)]
struct Aggregate {
    identity: Identity,
    bytes: u64,
    files: u64,
    folders: u64,
    automatic: bool,
    used: u64,
}

pub(super) struct Index {
    entries: BTreeMap<PathBuf, Aggregate>,
    bytes: usize,
    limit: usize,
    clock: u64,
    scopes: Vec<PathBuf>,
    protected: HashSet<PathBuf>,
    recent: VecDeque<PathBuf>,
}

#[cfg(all(windows, test))]
pub(super) fn test_index(roots: &[PathBuf]) -> Reuse {
    let mut index = Index::new(BUDGET);
    index.scopes = roots.iter().map(|p| key(p)).collect();
    Reuse { index: Arc::new(Mutex::new(index)), eco_background: false }
}

impl Index {
    fn new(limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            limit,
            bytes: 0,
            clock: 0,
            scopes: vec![],
            protected: HashSet::new(),
            recent: VecDeque::new(),
        }
    }

    // Count allocated key capacity, value, key header, tree links, alignment
    // and heap overhead. Allow three slots/entry for partially full B-tree
    // nodes (11 slots, at least 5 occupied outside the root).
    fn charge(path: &PathBuf) -> usize {
        path.capacity() + 48 + 3 * (std::mem::size_of::<(PathBuf, Aggregate)>() + 16)
    }

    // Include owned allocations outside the tree, including the requested
    // and visible working sets. Recompute when the coordinator changes them.
    fn reserve_metadata(&mut self) {
        let extra = self
            .scopes
            .iter()
            .chain(&self.protected)
            .chain(&self.recent)
            .map(|p| p.capacity() + 32)
            .sum::<usize>()
            + 2 * self.protected.capacity() * std::mem::size_of::<PathBuf>()
            + (self.scopes.capacity() + self.recent.capacity()) * std::mem::size_of::<PathBuf>();
        self.limit = BUDGET.saturating_sub(extra);
        while self.bytes + 4096 > self.limit {
            let Some((p, _)) = self
                .entries
                .iter()
                .find(|(p, _)| !self.protected.contains(*p))
            else {
                break;
            };
            self.remove(&p.clone());
        }
    }

    fn insert(&mut self, path: PathBuf, mut value: Aggregate) {
        self.clock += 1;
        value.used = self.clock;
        if let Some(old) = self.entries.get_mut(&path) {
            *old = value;
            return;
        }
        let cost = Self::charge(&path);
        if cost + 4096 > self.limit {
            return;
        }
        if self.bytes + cost + 4096 > self.limit {
            // Reclaim in batches. No second path map or unbounded LRU queue.
            let mut ages: Vec<_> = self
                .entries
                .iter()
                .filter(|(p, _)| !self.protected.contains(*p))
                .map(|(_, v)| v.used)
                .collect();
            if ages.is_empty() {
                return;
            }
            let count = ages.len() / 8;
            let cutoff = *ages.select_nth_unstable(count).1;
            self.entries.retain(|p, v| {
                if v.used > cutoff || self.protected.contains(p) {
                    return true;
                }
                self.bytes -= Self::charge(p);
                false
            });
        }
        if self.bytes + cost + 4096 <= self.limit {
            self.bytes += cost;
            self.entries.insert(path, value);
        }
    }
    #[cfg(windows)]
    pub(super) fn record(
        &mut self,
        path: &Path,
        cursor: &StatisticsCursor,
        report: &SizeReport,
        automatic: bool,
    ) {
        let path = key(path);
        if !self.scopes.iter().any(|s| path.starts_with(s)) {
            return;
        }
        if let Some(identity) = cursor.identity() {
            self.insert(
                path,
                Aggregate {
                    identity,
                    automatic,
                    bytes: report.bytes,
                    files: report.files,
                    folders: report.folders,
                    used: 0,
                },
            );
        }
    }
    #[cfg(windows)]
    pub(super) fn lookup(&mut self, path: &Path, automatic: bool) -> Option<SizeReport> {
        if self.entries.is_empty() {
            return None;
        }
        let entry = self.entries.get_mut(&key(path))?;
        if entry.automatic != automatic
            || StatisticsCursor::open_for_sizes(path).ok()?.identity()? != entry.identity
        {
            return None;
        }
        self.clock += 1;
        entry.used = self.clock;
        Some(SizeReport {
            bytes: entry.bytes,
            files: entry.files,
            folders: entry.folders,
            done: true,
            ..Default::default()
        })
    }
    fn remove(&mut self, path: &Path) {
        if let Some((p, _)) = self.entries.remove_entry(path) {
            self.bytes -= Self::charge(&p);
        }
    }
    fn invalidate(&mut self, path: &Path, subtree: bool) {
        let path = key(path);
        for p in path.ancestors() {
            self.remove(p);
        }
        if subtree
            && self
                .entries
                .range(path.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&path))
        {
            self.entries.retain(|p, _| {
                if !p.starts_with(&path) {
                    return true;
                }
                self.bytes -= Self::charge(p);
                false
            });
        }
    }
}

#[cfg(windows)]
fn is_unc_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    )
}

pub fn accessible(path: &Path) -> bool {
    let public = |p: &Path| !crate::vault::is_private_path(p) && !crate::vault::live::is_private(p);
    if !public(path) {
        return false;
    }
    #[cfg(windows)]
    if StatisticsCursor::open_for_sizes(path).is_err() {
        return false;
    }
    #[cfg(not(windows))]
    if std::fs::read_dir(path).is_err() {
        return false;
    }
    path.canonicalize().is_ok_and(|p| public(&p))
}

pub struct Request {
    pub paths: Vec<PathBuf>,
    pub directories: Vec<PathBuf>,
    pub automatic: bool,
    pub concurrency: usize,
    pub cancel: Arc<AtomicBool>,
    pub progress: Box<dyn Fn(SizeReport) + Send + Sync>,
    pub result: Box<dyn Fn(DirectoryStats) + Send + Sync>,
}

type Notify = dyn Fn(Vec<fldr_model::folder_stats::Mutation>) + Send + Sync;
struct Listener {
    notify: Box<Notify>,
    visible: Mutex<HashSet<PathBuf>>,
}
enum Command {
    Run(Request, bool),
    Changed,
    Invalidate(Option<PathBuf>),
    Paths(Vec<(PathBuf, bool)>),
    Lookup(Vec<PathBuf>, Box<dyn FnOnce(Vec<DirectoryStats>) + Send>),
    Shutdown,
}

struct Shared {
    tx: flume::Sender<Command>,
    listeners: Mutex<Vec<Weak<Listener>>>,
    running: Mutex<Option<(bool, Arc<AtomicBool>)>>,
    stop: AtomicBool,
}
impl Shared {
    fn cancel_auto(&self) {
        if let Some((true, cancel)) = &*self.running.lock().unwrap() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    fn clients(&self) -> Vec<Arc<Listener>> {
        let mut clients = self.listeners.lock().unwrap();
        clients.retain(|c| c.strong_count() != 0);
        clients.iter().filter_map(Weak::upgrade).collect()
    }
}

struct Owner(Arc<Shared>);
impl Drop for Owner {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        if let Some((_, cancel)) = &*self.0.running.lock().unwrap() {
            cancel.store(true, Ordering::Relaxed);
        }
        let _ = self.0.tx.send(Command::Shutdown);
    }
}

pub struct Coordinator {
    owner: Arc<Owner>,
    listener: Arc<Listener>,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        self.listener.visible.lock().unwrap().clear();
        let _ = self.owner.0.tx.send(Command::Changed);
    }
}

impl Coordinator {
    pub fn connect(
        notify: impl Fn(Vec<fldr_model::folder_stats::Mutation>) + Send + Sync + 'static,
    ) -> Self {
        static PROCESS: Mutex<Weak<Owner>> = Mutex::new(Weak::new());
        Self::connect_to(&PROCESS, notify)
    }

    fn connect_to(
        process: &Mutex<Weak<Owner>>,
        notify: impl Fn(Vec<Mutation>) + Send + Sync + 'static,
    ) -> Self {
        let mut slot = process.lock().unwrap();
        let owner = slot.upgrade().unwrap_or_else(|| {
            let (tx, rx) = flume::unbounded();
            let shared = Arc::new(Shared {
                tx,
                listeners: Mutex::default(),
                running: Mutex::default(),
                stop: AtomicBool::new(false),
            });
            let worker = shared.clone();
            std::thread::Builder::new()
                .name("folder-statistics".into())
                .spawn(move || {
                    Worker::new(worker).serve(rx);
                })
                .expect("statistics coordinator");
            let owner = Arc::new(Owner(shared));
            *slot = Arc::downgrade(&owner);
            owner
        });
        let listener = Arc::new(Listener {
            notify: Box::new(notify),
            visible: Mutex::default(),
        });
        owner
            .0
            .listeners
            .lock()
            .unwrap()
            .push(Arc::downgrade(&listener));
        Self { owner, listener }
    }
    pub fn submit(&self, request: Request) {
        self.submit_with_activity(request, false);
    }

    /// Capture this window's scheduling policy for the batch. A background
    /// window must never change another window's worker budget.
    pub fn submit_with_activity(&self, request: Request, eco_background: bool) {
        if !request.automatic {
            self.owner.0.cancel_auto();
        }
        if let Err(flume::SendError(Command::Run(r, _))) = self.owner.0.tx.send(Command::Run(request, eco_background))
        {
            (r.progress)(SizeReport {
                done: true,
                errors: 1,
                ..Default::default()
            });
        }
    }
    pub fn visible(&self, paths: &[PathBuf]) {
        let mut visible = self.listener.visible.lock().unwrap();
        let next = paths.iter().take(512).map(|p| key(p)).collect();
        if *visible != next {
            *visible = next;
            let _ = self.owner.0.tx.send(Command::Changed);
        }
    }
    pub fn lookup(
        &self,
        paths: Vec<PathBuf>,
        reply: impl FnOnce(Vec<DirectoryStats>) + Send + 'static,
    ) {
        let _ = self
            .owner
            .0
            .tx
            .send(Command::Lookup(paths, Box::new(reply)));
    }
    pub fn changed(&self, paths: Vec<(PathBuf, bool)>) {
        let _ = self.owner.0.tx.send(Command::Paths(paths));
    }
    pub fn invalidate(&self, path: Option<&Path>) {
        let _ = self.owner.0.tx.send(Command::Invalidate(path.map(key)));
    }
}

use fldr_model::folder_stats::Mutation;
#[derive(Default)]
struct Pending {
    paths: BTreeMap<PathBuf, bool>,
    overflow: bool,
    failed: bool,
}
#[cfg(windows)]
impl Pending {
    fn push(&mut self, events: Vec<Change>) {
        for event in events {
            match event {
                Change::Upsert(p) => {
                    self.paths.entry(p).or_default();
                }
                Change::Remove(p) => {
                    self.paths.insert(p, true);
                }
                Change::Rename { from, to } => {
                    self.paths.insert(from, true);
                    self.paths.insert(to, true);
                }
                Change::Rescan => self.overflow = true,
                Change::Disabled => self.failed = true,
            }
            if self.paths.len() > BURST_LIMIT {
                self.overflow = true;
                self.paths.clear();
            }
        }
    }
}
struct Scope {
    root: PathBuf,
    pending: Arc<Mutex<Pending>>,
    #[cfg(windows)]
    _watch: DirectoryWatcher,
    #[cfg(windows)]
    identity: Identity,
    idle: Option<Instant>,
}

struct Worker {
    shared: Arc<Shared>,
    index: Arc<Mutex<Index>>,
    scopes: VecDeque<Scope>,
}

impl Worker {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            index: Arc::new(Mutex::new(Index::new(BUDGET))),
            scopes: VecDeque::new(),
        }
    }
    fn serve(&mut self, rx: flume::Receiver<Command>) {
        let mut jobs = VecDeque::new();
        loop {
            let deadline = self.scopes.iter().filter_map(|s| s.idle).min();
            let command = if !jobs.is_empty() {
                rx.try_recv().ok()
            } else if let Some(at) = deadline {
                rx.recv_deadline(at).ok()
            } else {
                rx.recv().ok()
            };
            for msg in command.into_iter().chain(rx.try_iter()).take(1024) {
                match msg {
                    Command::Run(job, eco) if job.automatic => jobs.push_back((job, eco)),
                    Command::Run(job, _) => jobs.push_front((job, false)),
                    Command::Lookup(paths, reply) => {
                        self.drain();
                        let mut hits = Vec::new();
                        #[cfg(windows)]
                        for path in paths {
                            let p = key(&path);
                            let mut idx = self.index.lock().unwrap();
                            if let Some(record) = idx.entries.get(&p).copied() {
                                if accessible(&path) {
                                    if let Some(report) = idx.lookup(&path, record.automatic) {
                                        hits.push(DirectoryStats::new(path, report));
                                    }
                                }
                            }
                        }
                        if !hits.is_empty() {
                            reply(hits);
                        }
                    }
                    Command::Paths(paths) => {
                        let mut idx = self.index.lock().unwrap();
                        for (p, tree) in paths {
                            idx.invalidate(&p, tree);
                        }
                    }
                    Command::Invalidate(Some(p)) => self.index.lock().unwrap().invalidate(&p, true),
                    Command::Invalidate(None) => {
                        let mut idx = self.index.lock().unwrap();
                        idx.entries.clear();
                        idx.bytes = 0;
                    }
                    Command::Changed => {}
                    Command::Shutdown => return,
                }
            }
            if self.shared.stop.load(Ordering::Acquire) {
                return;
            }
            self.drain();
            if let Some((job, eco_background)) = jobs.pop_front() {
                self.execute(job, eco_background);
            }
            let visible: HashSet<_> = self
                .shared
                .clients()
                .iter()
                .flat_map(|l| l.visible.lock().unwrap().clone())
                .collect();
            let now = Instant::now();
            for s in &mut self.scopes {
                if visible.iter().any(|p| p.starts_with(&s.root)) {
                    s.idle = None;
                } else {
                    s.idle.get_or_insert(now + RETIRE);
                }
            }
            while let Some(i) = self
                .scopes
                .iter()
                .position(|s| s.idle.is_some_and(|at| at <= now))
            {
                let path = self.scopes[i].root.clone();
                self.retire(i);
                for client in self.shared.clients() {
                    (client.notify)(vec![Mutation {
                        path: path.clone(),
                        subtree: true,
                        suppress: false,
                    }]);
                }
            }
        }
    }

    fn retire(&mut self, i: usize) {
        let scope = self.scopes.remove(i).unwrap();
        let mut idx = self.index.lock().unwrap();
        idx.scopes.retain(|p| *p != scope.root);
        idx.invalidate(&scope.root, true);
        drop(idx);
        drop(scope);
    }

    #[cfg(windows)]
    fn cover(&mut self, path: &Path) {
        // Watches are restricted to local fixed NTFS volumes. Never open a
        // disconnected share to decide whether to watch it. The requested
        // scan still runs, and local candidates retain the canonical checks.
        if is_unc_path(path) || !accessible(path) {
            return;
        }
        let Ok(p) = path.canonicalize() else { return };
        if p.parent().is_none() || !fldr_win_space::storage::local_statistics_ntfs(&p) {
            return;
        }
        let root = key(&p);
        let Some(identity) = StatisticsCursor::open(&p).ok().and_then(|c| c.identity()) else {
            return;
        };
        if let Some(i) = self.scopes.iter().position(|s| root.starts_with(&s.root)) {
            let mut scope = self.scopes.remove(i).unwrap();
            scope.idle = None;
            self.scopes.push_back(scope);
            return;
        }
        let pending = Arc::new(Mutex::new(Pending::default()));
        let buffer = pending.clone();
        let tx = self.shared.tx.clone();
        let Ok(watch) = DirectoryWatcher::statistics(&p, move |events| {
            let mut buf = buffer.lock().unwrap();
            let wake = buf.paths.is_empty() && !buf.overflow && !buf.failed;
            buf.push(events);
            if wake {
                let _ = tx.send(Command::Changed);
            }
        }) else {
            return;
        };
        while let Some(i) = self.scopes.iter().position(|s| s.root.starts_with(&root)) {
            self.retire(i);
        }
        if self.scopes.len() == WATCH_LIMIT {
            self.retire(
                self.scopes
                    .iter()
                    .position(|s| s.idle.is_some())
                    .unwrap_or(0),
            );
        }
        if StatisticsCursor::open(&p).ok().and_then(|c| c.identity()) != Some(identity) {
            return;
        }
        self.index.lock().unwrap().scopes.push(root.clone());
        self.scopes.push_back(Scope {
            root,
            pending,
            _watch: watch,
            identity,
            idle: None,
        });
    }

    fn drain(&mut self) {
        let mut changes = Vec::new();
        for i in (0..self.scopes.len()).rev() {
            let scope = &self.scopes[i];
            let buf = std::mem::take(&mut *scope.pending.lock().unwrap());
            if buf.failed || buf.overflow {
                let root = scope.root.clone();
                self.index.lock().unwrap().invalidate(&root, true);
                changes.push(Mutation {
                    suppress: !accessible(&root),
                    path: root,
                    subtree: true,
                });
                if buf.failed {
                    self.retire(i);
                }
                continue;
            }
            for (path, removed) in buf.paths {
                let path = key(&path);
                let directory = !removed
                    && std::fs::symlink_metadata(&path)
                        .map(|m| m.is_dir() || m.is_symlink())
                        .unwrap_or(true);
                let suppress = removed || directory && !accessible(&path);
                // Last-write/attribute notifications for a directory can arrive
                // after enumeration. Its contents have their own recursive
                // notifications. Only trust a still-readable identical object.
                #[cfg(windows)]
                if directory && !suppress {
                    let identity = StatisticsCursor::open(&path)
                        .ok()
                        .and_then(|c| c.identity());
                    if self
                        .index
                        .lock()
                        .unwrap()
                        .entries
                        .get(&path)
                        .is_some_and(|e| Some(e.identity) == identity)
                    {
                        continue;
                    }
                }
                self.index.lock().unwrap().invalidate(&path, suppress);
                changes.push(Mutation {
                    path,
                    subtree: suppress,
                    suppress,
                });
            }
        }
        if !changes.is_empty() {
            for listener in self.shared.clients() {
                (listener.notify)(changes.clone());
            }
        }
    }

    fn execute(&mut self, job: Request, eco_background: bool) {
        *self.shared.running.lock().unwrap() = Some((job.automatic, job.cancel.clone()));
        if self.shared.stop.load(Ordering::Acquire) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        let mut protected: HashSet<_> = self
            .shared
            .clients()
            .iter()
            .flat_map(|l| l.visible.lock().unwrap().clone())
            .collect();
        protected.extend(job.directories.iter().map(|p| key(p)));
        {
            let mut idx = self.index.lock().unwrap();
            if !job.automatic {
                for p in &job.directories {
                    let p = key(p);
                    idx.recent.retain(|other| *other != p);
                    idx.recent.push_back(p);
                    if idx.recent.len() > fldr_model::folder_stats::MAX_REQUEST_PATHS {
                        idx.recent.pop_front();
                    }
                }
            }
            protected.extend(idx.recent.iter().cloned());
            idx.protected = protected;
        }
        #[cfg(windows)]
        let mut checked = HashSet::new();
        #[cfg(windows)]
        for p in &job.directories {
            if job.cancel.load(Ordering::Relaxed) {
                break;
            }
            // Share one native handle for a sibling batch. Avoid watching a
            // whole volume or unrelated single-request parent.
            let scope = p.parent().filter(|parent| {
                parent.parent().is_some()
                    && job
                        .directories
                        .iter()
                        .any(|other| other != p && other.parent() == Some(*parent))
            });
            let scope = scope.unwrap_or(p);
            let name = key(scope);
            if let Some(i) = self.scopes.iter().position(|s| name.starts_with(&s.root)) {
                let armed = &self.scopes[i];
                if !checked.insert(armed.root.clone()) {
                    continue;
                }
                if StatisticsCursor::open(&armed.root)
                    .ok()
                    .and_then(|c| c.identity())
                    != Some(armed.identity)
                {
                    self.retire(i);
                    self.cover(scope);
                    continue;
                }
                let mut current = self.scopes.remove(i).unwrap();
                current.idle = None;
                self.scopes.push_back(current);
            } else {
                self.cover(scope);
                checked.insert(name);
            }
        }
        self.drain();
        self.index.lock().unwrap().reserve_metadata();
        let reuse = Reuse {
            index: self.index.clone(),
            eco_background,
        };
        let progress = |r: SizeReport| {
            if !r.done {
                (job.progress)(r)
            }
        };
        // The coordinator retains reusable descendants. Avoid copying every
        // deep directory into the UI mailbox on a drive-root calculation.
        let viewport_depth = job.automatic.then(|| {
            job.directories.iter().map(|p| p.components().count()).max().unwrap_or(0) + 1
        });
        let result = |s: DirectoryStats| {
            if viewport_depth.is_none_or(|max| s.path.components().count() <= max) {
                (job.result)(s)
            }
        };
        let report = if job.automatic {
            calculate_automatic(
                job.paths,
                &job.cancel,
                job.concurrency,
                Some(&reuse),
                progress,
                result,
            )
        } else {
            calculate(job.paths, &job.cancel, &reuse, progress, result)
        };
        self.drain();
        *self.shared.running.lock().unwrap() = None;
        (job.progress)(report);
    }
}

#[cfg(all(test, windows))]
mod tests;
