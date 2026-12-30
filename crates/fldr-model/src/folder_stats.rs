//! Shared, bounded directory snapshots with optional background persistence. Reading the cache never schedules IO.
use crate::folder_size::SizeReport;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Debug)]
pub struct Mutation {
    pub path: PathBuf,
    pub subtree: bool,
    pub suppress: bool,
}

#[derive(Clone, Copy)]
enum Change {
    Explicit,
    Watch(Instant),
    Snapshot,
}

pub const CACHE_CAPACITY: usize = 512;
// Busy system trees can change faster than their recursive totals complete.
// Debounce only the expensive automatic fallback, never access checks, manual
// requests, catalog responses or the initial listing of an unknown directory.
fn watcher_delay(report: &SizeReport, pinned: bool) -> Duration {
    if report.files.saturating_add(report.folders) >= 10_000 {
        Duration::from_secs(8)
    } else if pinned {
        Duration::from_millis(1500)
    } else {
        Duration::from_millis(750)
    }
}
pub const REFRESH_AGE: Duration = Duration::from_secs(15 * 60);
pub const DISK_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
pub const MAX_REQUEST_PATHS: usize = 128;
/// Age for subdued presentation, not an expiration or invalidation deadline.
pub const MAX_AGE: Duration = Duration::from_secs(60);

/// Lexical filesystem key; no filesystem access or lossy Unicode conversion.
pub fn key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c })
            .collect();
        let prefix: Vec<u16> = "\\\\?\\unc\\".encode_utf16().collect();
        if wide.get(..prefix.len()).is_some_and(|p| {
            p.iter().zip(&prefix).all(|(a, b)| {
                (if (b'A' as u16..=b'Z' as u16).contains(a) {
                    *a + 32
                } else {
                    *a
                }) == *b
            })
        }) {
            wide.splice(..prefix.len(), "\\\\".encode_utf16());
        } else if wide.starts_with(&"\\\\?\\".encode_utf16().collect::<Vec<_>>())
            && wide.get(5) == Some(&(b':' as u16))
        {
            wide.drain(..4);
        }
        // Preserve component case: NTFS directories and SMB servers can be case
        // sensitive. Only the drive letter has universally case-insensitive identity.
        if wide.get(1) == Some(&(b':' as u16)) && (b'A' as u16..=b'Z' as u16).contains(&wide[0]) {
            wide[0] += 32;
        }
        PathBuf::from(std::ffi::OsString::from_wide(&wide))
    };
    #[cfg(not(windows))]
    let path = path.to_path_buf();
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(part.as_os_str()),
        }
    }
    normalized
}
fn related(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Unknown,
    Calculating,
    Completed,
    Partial,
    Failed,
    Cancelled,
}
#[derive(Clone, Debug)]
pub struct DirectoryStats {
    pub path: PathBuf,
    pub report: SizeReport,
    pub state: State,
    pub calculated_at: SystemTime,
    pub observed_at: Instant,
    /// The catalog still owns this branch but has overlapping watcher work.
    /// Its checked value is for display only, never an exact or sortable result.
    pub catalog_pending: bool,
}
impl DirectoryStats {
    pub fn new(path: PathBuf, report: SizeReport) -> Self {
        let state = if !report.done {
            State::Calculating
        } else if report.cancelled {
            State::Cancelled
        } else if (report.errors > 0 || (report.skipped > 0 && report.first_error.is_some()))
            && report.bytes == 0 && report.files == 0 && report.folders == 0
        {
            State::Failed
        } else if report.errors > 0 || report.skipped > 0 {
            State::Partial
        } else {
            State::Completed
        };
        Self {
            path,
            report,
            state,
            calculated_at: SystemTime::now(),
            observed_at: Instant::now(),
            catalog_pending: false,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Bytes,
    Folders,
    Files,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum SizeCell {
    Unknown,
    Calculating,
    Exact(u64),
    /// Resident snapshot past the freshness interval; usable, not invalidated.
    Cached(u64),
    Partial(u64),
    Failed,
    Cancelled,
    Stale,
    Previous(u64),
}
#[derive(Clone, Copy, Debug)]
pub struct Ticket {
    pub generation: u64,
    pub change_epoch: u64,
}
pub struct Entry {
    pub stats: DirectoryStats,
    pub generation: u64,
    pub invalidated: bool,
    from_catalog: bool,
    completed: Instant,
    aged: bool,
    refresh_due: bool,
    retry_after: Option<Instant>,
    used: Cell<u64>,
    pinned: bool,
    requested: bool,
    depth: usize,
}
pub struct Cache {
    // Snapshot the eviction order once per batch. Recheck LRU touches lazily.
    victims: Option<std::collections::BTreeSet<(bool, bool, bool, std::cmp::Reverse<usize>, u64, PathBuf)>>,
    entries: HashMap<PathBuf, Entry>,
    /// At most MAX_REQUEST_PATHS prior snapshots during an automatic refresh.
    fallbacks: HashMap<PathBuf, Entry>,
    capacity: usize,
    ttl: Duration,
    generation: u64,
    active: Option<u64>,
    roots: Vec<PathBuf>,
    visible: HashSet<PathBuf>,
    automatic: bool,
    automatic_slots: usize,
    epoch: u64,
    changes: VecDeque<(u64, Option<PathBuf>, bool)>,
    unverified: HashSet<PathBuf>,
    suppressed: HashSet<PathBuf>,
    clock: Cell<u64>,
    pub revision: u64,
}
impl Default for Cache {
    fn default() -> Self {
        Self::new(CACHE_CAPACITY, MAX_AGE)
    }
}
impl Cache {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            victims: None,
            entries: HashMap::new(),
            fallbacks: HashMap::new(),
            capacity: capacity.max(MAX_REQUEST_PATHS),
            ttl,
            generation: 0,
            active: None,
            roots: Vec::new(),
            visible: HashSet::new(),
            automatic: false,
            automatic_slots: capacity.max(MAX_REQUEST_PATHS),
            epoch: 0,
            changes: VecDeque::new(),
            unverified: HashSet::new(),
            suppressed: HashSet::new(),
            clock: Cell::new(0),
            revision: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    fn touch(&self) -> u64 {
        let next = self.clock.get().wrapping_add(1);
        self.clock.set(next);
        next
    }
    fn rank(&self, path: &Path, entry: &Entry) -> (bool, bool, bool, std::cmp::Reverse<usize>, u64, PathBuf) {
        let current = entry.generation == self.generation && self.active.is_some();
        (self.visible.contains(path), entry.requested, current,
            std::cmp::Reverse(if current { entry.depth } else { 0 }), entry.used.get(), path.to_owned())
    }
    fn make_room(
        &mut self,
        path: &Path,
        depth: Option<usize>,
        requested: bool,
        force_visible: bool,
    ) -> bool {
        if self.entries.contains_key(path) || self.entries.len() < self.capacity {
            return true;
        }
        if self.victims.is_none() {
            self.victims = Some(self.entries.iter().filter(|(_, e)| !e.pinned)
                .map(|(p,e)| self.rank(p,e)).collect());
        }
        loop {
            let Some(rank) = self.victims.as_ref().unwrap().first() else { return false };
            if (!force_visible && rank.0) || (!requested && rank.1) { return false; }
            let victim = &rank.5;
            let current = self.entries.get(victim).filter(|e| !e.pinned).map(|e| self.rank(victim,e));
            if current.as_ref() != Some(rank) {
                let queue = self.victims.as_mut().unwrap();
                queue.pop_first();
                queue.extend(current);
                continue;
            }
            if let Some(depth) = depth {
                let entry = &self.entries[victim];
                if entry.generation == self.generation && depth > entry.depth {
                    return false;
                }
            }
            self.unverified.remove(victim);
            self.entries.remove(victim);
            self.victims.as_mut().unwrap().pop_first();
            return true;
        }
    }
    /// Protect a bounded visible working set. Extra panes/rows outside this budget
    /// cannot trigger automatic churn; reprioritize them on navigation/focus change.
    pub fn set_visible(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.automatic_slots = self.capacity;
        self.update_visible(paths);
    }
    /// Result-driven sorting may change visible identities without user movement.
    /// Update protection without replenishing that unchanged viewport's admission budget.
    pub fn update_visible(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let old = std::mem::take(&mut self.visible);
        for path in paths {
            self.visible.insert(key(&path));
            if self.visible.len() >= self.capacity {
                break;
            }
        }
        if old != self.visible {
            self.victims = None;
            // Offscreen paths no longer receive catalog revision callbacks.
            // An access probe on return cannot prove their totals are current.
            for path in old.difference(&self.visible) {
                if let Some(entry) = self.entries.get_mut(path).filter(|e| e.from_catalog) {
                    entry.invalidated = true;
                    self.revision += 1;
                }
            }
        }
    }
    pub fn visible_paths(&self) -> Vec<PathBuf> {
        self.visible.iter().cloned().collect()
    }
    pub fn guard_visible(&mut self) {
        for path in &self.visible {
            if self.entries.get(path).is_some_and(|e| e.stats.report.done) {
                self.unverified.insert(path.clone());
            }
        }
        self.revision += 1;
    }
    pub fn guard_newly_visible(&mut self, paths: &[PathBuf]) {
        for p in paths {
            let p = key(p);
            if !self.visible.contains(&p) && self.entries.get(&p).is_some_and(|e| e.stats.report.done) {
                self.unverified.insert(p);
            }
        }
    }
    pub fn automatic_candidate(&self, path: &Path, now: Instant) -> bool {
        !self.unverified.contains(&key(path)) && self.automatic_slots > 0
            && self.visible.contains(&key(path))
            && self.entry(path).is_none_or(|e| e.retry_after.is_none_or(|at| at <= now))
            && (matches!(self.cell(path, now), SizeCell::Unknown | SizeCell::Stale)
                || self.entry(path).is_some_and(|e| e.stats.state == State::Completed
                    && now.saturating_duration_since(e.completed) >= REFRESH_AGE))
    }
    pub fn automatic_slots(&self) -> usize {
        self.automatic_slots
    }
    pub fn calculate(&mut self, paths: &[PathBuf], now: Instant) -> Option<Ticket> {
        self.begin_request(paths, now, false, false)
    }
    /// Explicit manual recalculation invalidates related older snapshots.
    pub fn begin(&mut self, paths: &[PathBuf], now: Instant) -> Option<Ticket> {
        self.begin_request(paths, now, false, true)
    }
    /// Computing an unknown/stale visible child is not a filesystem mutation.
    pub fn begin_automatic(&mut self, paths: &[PathBuf], now: Instant) -> Option<Ticket> {
        if paths.is_empty()
            || paths.len() > self.automatic_slots
            || paths.iter().any(|p| !self.automatic_candidate(p, now))
        {
            return None;
        }
        self.begin_request(paths, now, true, false)
    }
    fn begin_request(
        &mut self,
        paths: &[PathBuf],
        now: Instant,
        automatic: bool, force: bool,
    ) -> Option<Ticket> {
        if self.active.is_some() || paths.len() > MAX_REQUEST_PATHS {
            return None;
        }
        let paths: HashSet<_> = paths.iter().map(|p| key(p)).collect();
        if paths.iter().any(|p| {
            self.entries
                .get(p)
                .is_some_and(|e| e.stats.state == State::Calculating)
        }) {
            return None;
        }
        // Explicit recalculation makes related older snapshots suspect. In
        // particular, a refreshed child must not leave an older parent exact.
        if force {
            for path in &paths {
                self.invalidate(Some(path));
            }
        }
        self.victims = None;
        self.automatic = automatic;
        self.roots = paths.iter().cloned().collect();
        self.generation += 1;
        self.suppressed.clear();
        self.active = Some(self.generation);
        let ticket = Ticket {
            generation: self.generation,
            change_epoch: self.epoch,
        };
        for path in paths {
            if !self.make_room(&path, None, true, !automatic) {
                return None;
            }
            // Manual verification can retain the same permitted snapshot as
            // automatic verification. Access denial still discards it.
            if !self.unverified.contains(&path) && self.entries.get(&path).is_some_and(|e|
                matches!(e.stats.state, State::Completed | State::Partial)) {
                if let Some(previous) = self.entries.remove(&path) { self.fallbacks.insert(path.clone(), previous); }
            }
            let used = self.touch();
            self.entries.insert(
                path.clone(),
                Entry {
                    stats: DirectoryStats::new(path, SizeReport::default()),
                    generation: ticket.generation,
                    invalidated: false,
                    from_catalog: false,
                    completed: now,
                    aged: false,
                    refresh_due: false,
                    retry_after: None,
                    used: Cell::new(used),
                    pinned: true,
                    requested: true,
                    depth: 0,
                },
            );
        }
        if automatic {
            self.automatic_slots -= self.roots.len();
        }
        self.revision += 1;
        Some(ticket)
    }
    pub fn publish(&mut self, ticket: Ticket, mut stats: DirectoryStats, now: Instant) -> bool {
        if self.active != Some(ticket.generation) {
            return false;
        }
        let path = key(&stats.path);
        stats.path = path.clone();
        if self.entries.get(&path).is_some_and(|entry| {
            entry.generation > ticket.generation
                || (entry.generation == ticket.generation && entry.stats.report.done)
        }) {
            return false;
        }
        // An incidental failed/cancelled automatic subtree must not replace a
        // valid completed snapshot (including a prior explicit manual result).
        if self.automatic
            && stats.state != State::Completed
            && self
                .entries
                .get(&path)
                .is_some_and(|entry| !entry.invalidated && entry.stats.state == State::Completed)
        {
            return false;
        }
        let depth = relative_depth(&path, self.roots.iter());
        if !self.make_room(&path, Some(depth), false, false) {
            return false;
        }
        let pinned = self.entries.get(&path).is_some_and(|entry| entry.pinned);
        let requested = self.entries.get(&path).is_some_and(|entry| entry.requested);
        // Reserved roots carry their own dirty bit throughout the request.
        // Bounded history only affects incidental results with no reservation.
        if self.suppressed.iter().any(|p| path.starts_with(p)) { return false; }
        let invalidated = if pinned {
            self.entries[&path].invalidated
        } else {
            self.changes.front().is_some_and(|(epoch, _, _)| ticket.change_epoch + 1 < *epoch)
                || self.changes.iter().any(|(epoch, changed, subtree)| {
                    *epoch > ticket.change_epoch && changed.as_ref().is_none_or(|p|
                        p.starts_with(&path) || (*subtree && path.starts_with(p)))
                })
        };
        // A watcher can invalidate a pinned root while its worker is still
        // running. Publishing the snapshot must retain its quiet deadline.
        let retry_after = if pinned && invalidated {
            self.entries[&path].retry_after.map(|at| {
                // The reservation did not know the size of a new tree yet.
                at.max(now + watcher_delay(&stats.report, true))
            })
        } else { None };
        self.unverified.remove(&path);
        // A newly measured change is evidence against older ancestors, even
        // when the filesystem event came from outside the watched viewport.
        if stats.state == State::Completed && self.fallbacks.get(&path).is_some_and(|old| {
            let a = &old.stats.report;
            let b = &stats.report;
            old.stats.state == State::Completed && (a.files,a.folders,a.bytes) != (b.files,b.folders,b.bytes)
        }) {
            for parent in path.ancestors().skip(1) {
                if let Some(entry) = self.entries.get_mut(parent).filter(|e| e.generation < ticket.generation) {
                    entry.invalidated = true;
                }
            }
        }
        let used = self.touch();
        let completed = now.min(stats.observed_at);
        self.entries.insert(
            path.clone(),
            Entry {
                stats,
                generation: ticket.generation,
                invalidated,
                from_catalog: false,
                completed,
                aged: false,
                refresh_due: false,
                retry_after,
                used: Cell::new(used),
                pinned,
                requested,
                depth,
            },
        );
        if self.victims.is_some() && !pinned {
            let rank = self.rank(&path, &self.entries[&path]);
            self.victims.as_mut().unwrap().insert(rank);
        }
        self.revision += 1;
        true
    }
    pub fn entry(&self, path: &Path) -> Option<&Entry> {
        let path = key(path);
        if self.unverified.contains(&path) { return None; }
        let entry = self.entries.get(&path)?;
        entry.used.set(self.touch());
        Some(entry)
    }
    /// Supplement only the visible value. Never expose an access-gated
    /// snapshot to the tooltip or accessibility layer.
    pub fn display_snapshot(&self, path: &Path) -> Option<&DirectoryStats> {
        let entry = self.entry(path)?;
        if entry.stats.state == State::Calculating {
            return self.fallbacks.get(&key(path)).map(|old| &old.stats);
        }
        Some(&entry.stats)
    }
    /// Keep presentation separate from freshness and sorting decisions.
    pub fn display_metric(&self, path: &Path, metric: Metric, now: Instant) -> SizeCell {
        let state = self.metric_cell(path, metric, now);
        let previous = match state {
            SizeCell::Stale => self.entry(path),
            SizeCell::Calculating => self.fallbacks.get(&key(path)),
            _ => None,
        };
        if let Some(old) = previous.filter(|e| matches!(e.stats.state, State::Completed | State::Partial)) {
            let r = &old.stats.report;
            if metric == Metric::Bytes && old.stats.state == State::Partial && r.bytes == 0 {
                return state;
            }
            return SizeCell::Previous(match metric {
                Metric::Bytes => r.bytes, Metric::Files => r.files, Metric::Folders => r.folders,
            });
        }
        state
    }
    pub fn display_cell(&self, path: &Path, now: Instant) -> SizeCell {
        self.display_metric(path, Metric::Bytes, now)
    }
    pub fn install_visible(&mut self, mut stats: DirectoryStats, now: Instant) {
        let path = key(&stats.path);
        if !self.visible.contains(&path) || self.entries.contains_key(&path)
            || !self.make_room(&path, None, false, false) { return; }
        stats.path = path.clone();
        let used = self.touch();
        self.entries.insert(path, Entry { stats, generation: self.generation,
            invalidated: false, from_catalog: false, completed: now, aged: false, refresh_due: false,
            retry_after: None, used: Cell::new(used), pinned: false, requested: false, depth: 0 });
        self.victims = None;
        self.revision += 1;
    }
    /// Catalog reads do not reserve the single manual/recursive scan slot.
    pub fn viewport_ticket(&self) -> Ticket {
        Ticket { generation: self.generation, change_epoch: self.epoch }
    }

    pub fn install_catalog(&mut self, ticket: Ticket, mut stats: DirectoryStats, previous: bool, now: Instant) -> bool {
        let path = key(&stats.path);
        if !self.visible.contains(&path) || !stats.report.done || stats.report.cancelled
            || self.changes.front().is_some_and(|(epoch, _, _)| ticket.change_epoch + 1 < *epoch)
            || self.changes.iter().any(|(epoch, changed, subtree)| {
                *epoch > ticket.change_epoch && changed.as_ref().is_none_or(|p|
                    p.starts_with(&path) || (*subtree && path.starts_with(p)))
            })
            || self.entries.get(&path).is_some_and(|entry|
                entry.pinned || entry.generation > ticket.generation
                || (previous && entry.generation != 0 && !entry.invalidated))
            || !self.make_room(&path, None, true, false)
        {
            return false;
        }
        let pending = stats.catalog_pending;
        let invalidated = previous || pending;
        // Unrelated volume commits deliver the same visible summaries. Do
        // not replace them, re-sort the pane or restart validation work.
        if !self.unverified.contains(&path) {
            if let Some(old) = self.entries.get_mut(&path).filter(|e|
                e.from_catalog && e.invalidated == invalidated
                && e.stats.catalog_pending == pending && e.stats.state == stats.state
                && e.stats.report == stats.report)
            {
                if !invalidated {
                    old.completed = now;
                    old.aged = false;
                    old.refresh_due = false;
                }
                return false;
            }
        }
        stats.path = path.clone();
        self.unverified.remove(&path);
        self.fallbacks.remove(&path);
        let used = self.touch();
        self.entries.insert(path, Entry { stats, generation: ticket.generation,
            invalidated, from_catalog: true, completed: now, aged: false, refresh_due: false,
            // Let a pending commit settle rather than racing a second recursive
            // walk. A lost wake or stalled writer can still fall back once.
            retry_after: pending.then(|| now + Duration::from_secs(8)),
            used: Cell::new(used), pinned: false, requested: true, depth: 0 });
        self.victims = None;
        self.revision += 1;
        true
    }

    pub fn retire_catalog(&mut self, path: &Path) -> bool {
        let p = key(path);
        let Some(entry) = self.entries.get_mut(&p)
            .filter(|e| e.from_catalog && !e.pinned)
        else { return false };
        // A definite miss (including loss of list rights) must gate even a
        // provisional result. Retire ownership once, avoiding repeated probes.
        entry.from_catalog = false;
        entry.invalidated = true;
        entry.stats.catalog_pending = false;
        entry.retry_after = None;
        self.unverified.insert(p);
        self.revision += 1;
        true
    }

    pub fn guard_restored(&mut self) {
        // A disk snapshot is useful for display after the access check, but
        // time alone cannot establish that no edits happened while closed.
        for (p, e) in &mut self.entries {
            // A checked viewport may already have arrived before disk IO.
            if e.generation == 0 && !e.from_catalog {
                e.invalidated = true;
                self.unverified.insert(p.clone());
            }
        }
    }
    pub fn validation_paths(&self) -> Vec<PathBuf> {
        self.unverified.intersection(&self.visible).cloned().collect()
    }
    pub fn validated(&mut self, path: PathBuf, allowed: bool) {
        if self.unverified.remove(&path) {
            if !allowed { self.entries.remove(&path); self.fallbacks.remove(&path); }
            self.revision += 1;
        }
    }
    pub fn cell(&self, path: &Path, now: Instant) -> SizeCell {
        self.metric_cell(path, Metric::Bytes, now)
    }
    pub fn metric_cell(&self, path: &Path, metric: Metric, now: Instant) -> SizeCell {
        let Some(entry) = self.entry(path) else {
            return SizeCell::Unknown;
        };
        if entry.stats.state == State::Calculating {
            return SizeCell::Calculating;
        }
        if entry.invalidated {
            return SizeCell::Stale;
        }
        let value = match metric {
            Metric::Bytes => entry.stats.report.bytes,
            Metric::Folders => entry.stats.report.folders,
            Metric::Files => entry.stats.report.files,
        };
        match entry.stats.state {
            State::Unknown => SizeCell::Unknown,
            State::Calculating => SizeCell::Calculating,
            State::Completed if now.saturating_duration_since(entry.completed) >= self.ttl => {
                SizeCell::Cached(value)
            }
            State::Completed => SizeCell::Exact(value),
            State::Partial => SizeCell::Partial(value),
            State::Failed => SizeCell::Failed,
            State::Cancelled => SizeCell::Cancelled,
        }
    }
    /// Complete snapshot bytes for ordering, including aged cached values.
    /// Known-invalidated and partial results are never returned.
    pub fn exact_bytes(&self, path: &Path, now: Instant) -> Option<u64> {
        match self.cell(path, now) {
            SizeCell::Exact(bytes) | SizeCell::Cached(bytes) => Some(bytes),
            _ => None,
        }
    }
    /// Scope invalidation covers known ancestors and descendants (rename/delete/overflow).
    /// None is conservative invalidation for operation messages without path information.
    pub fn invalidate(&mut self, path: Option<&Path>) {
        self.change(path, true, Change::Explicit);
    }
    pub fn mutation(&mut self, event: &Mutation) {
        self.observe_change(event, Change::Explicit);
    }
    /// Our own cache write may change an ancestor's size, but must neither
    /// trigger its own recursive scan nor cancel an existing quiet interval.
    pub fn snapshot_mutation(&mut self, event: &Mutation) -> bool {
        self.observe_change(event, Change::Snapshot)
    }
    /// Recursive watcher bursts invalidate immediately. Only the automatic
    /// recursive fallback waits for a quiet interval on the affected branch.
    /// Return whether presentation or persistence needs a wake. Subsequent
    /// events still extend a dirty row's deadline and invalidate older tickets.
    pub fn watch_mutation(&mut self, event: &Mutation, now: Instant) -> bool {
        self.observe_change(event, Change::Watch(now))
    }
    fn observe_change(&mut self, event: &Mutation, observed: Change) -> bool {
        let path = key(&event.path);
        let revision = self.revision;
        let mut changed = self.change(Some(&path), event.subtree, observed);
        if event.suppress {
            let before = self.fallbacks.len() + self.entries.len();
            self.fallbacks.retain(|p,_| !p.starts_with(&path));
            self.unverified.retain(|p| !p.starts_with(&path));
            self.entries.retain(|p,e| {
                if !p.starts_with(&path) { return true; }
                if !e.pinned { return false; }
                changed = true;
                e.stats = DirectoryStats::new(p.clone(), SizeReport { errors: 1, done: true, ..Default::default() });
                e.invalidated = false;
                true
            });
            if self.active.is_some() && self.roots.iter().any(|r| related(r,&path)) {
                if self.suppressed.len() >= CACHE_CAPACITY {
                    self.suppressed = self.roots.iter().cloned().collect();
                } else {
                    self.suppressed.insert(path);
                }
            }
            self.victims = None;
            changed |= before != self.fallbacks.len() + self.entries.len();
            if changed && self.revision == revision {
                // Removing an already stale entry also changes selection totals.
                self.revision += 1;
                self.automatic_slots = self.capacity;
            }
        }
        changed
    }
    pub fn next_visible_retry(&self, now: Instant) -> Option<Instant> {
        self.visible.iter().filter_map(|p| {
            let entry = self.entries.get(p)?;
            entry.retry_after.filter(|at| *at > now && !entry.pinned && entry.invalidated)
        }).min()
    }
    fn change(&mut self, path: Option<&Path>, subtree: bool, observed: Change) -> bool {
        self.epoch += 1;
        let path = path.map(key);
        let mut changed = matches!(observed, Change::Explicit);
        let mut dirty = |entry: &mut Entry| {
            changed |= !entry.invalidated;
            entry.invalidated = true;
            match observed {
                Change::Watch(now) => {
                    changed |= entry.retry_after.is_none();
                    let quiet = now + watcher_delay(&entry.stats.report, entry.pinned);
                    // Never shorten an outstanding journal reconciliation window.
                    entry.retry_after = Some(entry.retry_after.unwrap_or(quiet).max(quiet));
                }
                Change::Explicit => entry.retry_after = None,
                Change::Snapshot => {}
            }
        };
        if let Some(changed) = path.as_ref().filter(|_| !subtree) {
            for ancestor in changed.ancestors() {
                if let Some(entry) = self.entries.get_mut(ancestor) { dirty(entry); }
                if let Some(entry) = self.fallbacks.get_mut(ancestor) { dirty(entry); }
            }
        } else {
            for (cached, entry) in self.entries.iter_mut().chain(self.fallbacks.iter_mut()) {
                if path.as_ref().is_none_or(|p| related(p,cached)) { dirty(entry); }
            }
        }
        self.changes.push_back((self.epoch, path, subtree));
        while self.changes.len() > 128 {
            self.changes.pop_front();
        }
        if changed {
            self.automatic_slots = self.capacity;
            self.revision += 1;
        }
        changed
    }
    /// Request a repaint at the freshness boundary without invalidating snapshots.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for entry in self.entries.values_mut() {
            if entry.retry_after.is_some_and(|at| at <= now) {
                entry.retry_after = None;
                self.automatic_slots = self.capacity;
                changed = true;
            }
            if entry.stats.state == State::Completed && !entry.refresh_due
                && now.saturating_duration_since(entry.completed) >= REFRESH_AGE {
                entry.refresh_due = true;
                self.automatic_slots = self.capacity;
                changed = true;
            }
            if entry.stats.report.done
                && !entry.invalidated
                && !entry.aged
                && now.saturating_duration_since(entry.completed) >= self.ttl
            {
                entry.aged = true;
                changed = true;
            }
        }
        if changed {
            self.revision += 1;
        }
        changed
    }
    pub fn next_expiry(&self, now: Instant) -> Option<Duration> {
        self.entries
            .values()
            .filter(|e| e.stats.report.done && (e.retry_after.is_some() || (!e.invalidated && (!e.aged ||
                (e.stats.state == State::Completed && !e.refresh_due)))))
            .map(|e| e.retry_after.map_or_else(|| {
                (if e.aged { REFRESH_AGE } else { self.ttl })
                    .saturating_sub(now.saturating_duration_since(e.completed))
            }, |at| at.saturating_duration_since(now)))
            .min()
    }
    pub fn finish_missing(&mut self, ticket: Ticket, cancelled: bool, now: Instant) {
        for entry in self
            .entries
            .values_mut()
            .filter(|e| e.generation == ticket.generation)
        {
            entry.pinned = false;
            if !entry.stats.report.done {
                entry.stats.report.done = true;
                entry.stats.report.cancelled = cancelled;
                entry.stats.state = if cancelled {
                    State::Cancelled
                } else {
                    State::Failed
                };
                entry.completed = now;
            }
        }
        if self.active == Some(ticket.generation) {
            for (path, mut previous) in self.fallbacks.drain() {
                if let Some(current) = self.entries.get(&path).filter(|e|
                    matches!(e.stats.state, State::Cancelled | State::Failed)) {
                    if current.stats.report.errors > 0 { continue; }
                    previous.invalidated |= current.invalidated;
                    if current.stats.state == State::Failed {
                        // Retain the old cached value without turning a failed
                        // refresh into a five-second scan loop.
                        previous.retry_after = Some(now + REFRESH_AGE);
                        previous.aged = true;
                        previous.refresh_due = true;
                    }
                    previous.pinned = false;
                    self.entries.insert(path, previous);
                }
            }
        }
        self.revision += 1;
        if self.active == Some(ticket.generation) {
            self.active = None;
            self.victims = None;
            self.roots.clear();
        }
    }
    /// Retire every unfinished snapshot of an obsolete automatic batch, including
    /// open descendants. Completed children and unrelated/manual generations stay.
    pub fn retry_cancelled_scan(&mut self, ticket: Ticket) {
        let before = self.entries.len();
        self.entries.retain(|_, entry| {
            entry.generation != ticket.generation || entry.stats.state != State::Cancelled
        });
        if self.entries.len() != before {
            self.revision += 1;
        }
    }
    /// Obsolete automatic roots can be requested when visible again. Keep all
    /// completed descendants, including results obtained before cancellation.
    pub fn retry_cancelled(&mut self, path: &Path) {
        let path = key(path);
        if self
            .entries
            .get(&path)
            .is_some_and(|e| e.stats.state == State::Cancelled)
        {
            self.entries.remove(&path);
            self.revision += 1;
        }
    }
}

/// Versioned disk envelope; values contain no filesystem validation hints. A root's
/// timestamp cannot establish recursive freshness, so restored values are cached.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DiskCache {
    pub version: u32,
    pub entries: Vec<DiskEntry>,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DiskEntry {
    // Native units preserve unusual Windows filenames without lossy conversion.
    pub path: Vec<u16>,
    pub report: SizeReport,
    pub calculated_at: SystemTime,
    pub invalidated: bool,
}
fn encode_path(path: &Path) -> Option<Vec<u16>> {
    #[cfg(windows)] {
        use std::os::windows::ffi::OsStrExt;
        Some(path.as_os_str().encode_wide().collect())
    }
    #[cfg(not(windows))] { Some(path.to_str()?.encode_utf16().collect()) }
}
fn decode_path(path: &[u16]) -> Option<PathBuf> {
    #[cfg(windows)] {
        use std::os::windows::ffi::OsStringExt;
        Some(std::ffi::OsString::from_wide(path).into())
    }
    #[cfg(not(windows))] { String::from_utf16(path).ok().map(PathBuf::from) }
}
impl Cache {
    pub fn disk_snapshot(&self, now: SystemTime) -> DiskCache {
        let mut entries: Vec<_> = self.entries.values().chain(self.fallbacks.values().filter(|previous|
            self.entries.get(&previous.stats.path).is_some_and(|current| current.stats.state == State::Calculating)))
            .filter(|e|
            matches!(e.stats.state, State::Completed | State::Partial)
            && now.duration_since(e.stats.calculated_at).is_ok_and(|age| age <= DISK_MAX_AGE))
            .collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.used.get()));
        DiskCache { version: 1, entries: entries.into_iter().take(CACHE_CAPACITY).filter_map(|e|
            Some(DiskEntry { path: encode_path(&e.stats.path)?, report: e.stats.report.clone(),
                calculated_at: e.stats.calculated_at, invalidated: e.invalidated })).collect() }
    }
    /// Merge only absent paths and respect all mutations since asynchronous load began.
    /// Never probes cached paths (including remote shares).
    pub fn restore_disk(&mut self, disk: DiskCache, now: Instant, wall: SystemTime) {
        if disk.version != 1 || disk.entries.len() > CACHE_CAPACITY { return; }
        let available = self.capacity.saturating_sub(self.entries.len());
        for record in disk.entries.into_iter().take(available).collect::<Vec<_>>().into_iter().rev() {
            let Ok(age) = wall.duration_since(record.calculated_at) else { continue; };
            if age > DISK_MAX_AGE || !record.report.done || record.report.cancelled
                || record.path.len() > 32768 { continue; }
            let Some(path) = decode_path(&record.path) else { continue; };
            let path = key(&path);
            if !path.is_absolute() || self.entries.contains_key(&path) || self.entries.len() >= self.capacity { continue; }
            let invalidated = record.invalidated || self.epoch > self.changes.len() as u64
                || self.changes.iter().any(|(_, changed, subtree)| changed.as_ref().is_none_or(|p| p.starts_with(&path) || (*subtree && path.starts_with(p))));
            let mut stats = DirectoryStats::new(path.clone(), record.report);
            if !matches!(stats.state, State::Completed | State::Partial) { continue; }
            stats.calculated_at = record.calculated_at;
            let completed = now.checked_sub(age.max(self.ttl)).unwrap_or(now);
            let used = self.touch();
            self.entries.insert(path, Entry { stats, generation: 0, invalidated, from_catalog: false,
                completed, aged: true, refresh_due: false, retry_after: None, used: Cell::new(used),
                pinned: false, requested: false, depth: 0 });
        }
        self.revision += 1;
    }
}

fn relative_depth<'a>(path: &Path, roots: impl Iterator<Item = &'a PathBuf>) -> usize {
    roots
        .filter_map(|root| path.strip_prefix(root).ok().map(|p| p.components().count()))
        .min()
        .unwrap_or(usize::MAX)
}

/// Bounded coalescing mailbox. Requested roots have priority over incidental children.
pub struct Inbox {
    depths: std::collections::BTreeSet<(usize, PathBuf)>,
    entries: HashMap<PathBuf, DirectoryStats>,
    requested: HashSet<PathBuf>,
}
impl Inbox {
    pub fn new(requested: &[PathBuf]) -> Self {
        Self {
            entries: HashMap::new(),
            depths: Default::default(),
            requested: requested.iter().map(|p| key(p)).collect(),
        }
    }
    pub fn push(&mut self, stats: DirectoryStats) {
        let path = key(&stats.path);
        let depth = relative_depth(&path, self.requested.iter());
        if self.entries.len() >= CACHE_CAPACITY && !self.entries.contains_key(&path) {
            if self.depths.last().is_none_or(|(d, _)| depth > *d) { return; }
            let (_, victim) = self.depths.pop_last().unwrap();
            self.entries.remove(&victim);
        }
        if !self.requested.contains(&path) { self.depths.insert((depth, path.clone())); }
        self.entries.insert(path, stats);
    }
    pub fn drain(&mut self) -> Vec<DirectoryStats> {
        self.depths.clear();
        let mut values: Vec<_> = self.entries.drain().map(|(_, value)| value).collect();
        values.sort_by_cached_key(|s| {
            std::cmp::Reverse(relative_depth(&key(&s.path), self.requested.iter()))
        });
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn completed(path: &Path, bytes: u64, now: Instant) -> DirectoryStats {
        let mut stats = DirectoryStats::new(
            path.to_path_buf(),
            SizeReport {
                bytes,
                files: 1,
                done: true,
                ..Default::default()
            },
        );
        stats.observed_at = now;
        stats
    }
    #[test]
    fn watcher_during_scan_defers_only_stale_siblings_and_wakes_after_quiet() {
        let now = Instant::now();
        let hot = PathBuf::from("root/hot");
        let cold = PathBuf::from("root/cold");
        let mut cache = Cache::default();
        cache.set_visible([hot.clone(), cold.clone()]);
        let ticket = cache.begin_automatic(std::slice::from_ref(&hot), now).unwrap();
        let event = Mutation { path: hot.join("a"), suppress: false, subtree: false };
        cache.watch_mutation(&event, now);
        assert!(cache.publish(ticket, completed(&hot, 17, now), now));
        cache.finish_missing(ticket, false, now);
        assert_eq!(cache.display_cell(&hot, now), SizeCell::Previous(17));
        assert_eq!(cache.exact_bytes(&hot, now), None);
        assert!(!cache.automatic_candidate(&hot, now));
        assert!(cache.automatic_candidate(&cold, now));
        let at = cache.next_visible_retry(now).unwrap();
        cache.watch_mutation(&event, at - Duration::from_millis(20));
        let later = cache.next_visible_retry(at).unwrap();
        assert!(cache.automatic_candidate(&hot, later));
        assert_eq!(cache.next_visible_retry(later), None);
        // A settled, live catalog answer supersedes any queued rescan.
        assert!(cache.install_catalog(cache.viewport_ticket(), completed(&hot, 21, at), false, at));
        assert_eq!(cache.exact_bytes(&hot, at), Some(21));
        assert_eq!(cache.next_visible_retry(at), None);
        cache.watch_mutation(&event, later);
        assert!(cache.calculate(&[hot], later).is_some());
    }

    #[test]
    fn hot_tree_extends_one_quiet_deadline_without_rearming_work_on_each_change() {
        let now = Instant::now();
        let p = PathBuf::from("root/users");
        let mut cache = Cache::default();
        cache.set_visible([p.clone()]);
        let ticket = cache.begin_automatic(std::slice::from_ref(&p), now).unwrap();
        let mut report = completed(&p, 99, now);
        report.report.files = 75_000;
        let event = Mutation { path: p.join("log"), suppress: false, subtree: false };
        assert!(cache.watch_mutation(&event, now));
        assert!(cache.publish(ticket, report, now));
        cache.finish_missing(ticket, false, now);
        let revision = cache.revision;
        let outstanding = cache.viewport_ticket();
        for i in 1..=10 {
            let t = now + Duration::from_secs(i * 2);
            assert!(!cache.watch_mutation(&event, t));
            assert!(!cache.automatic_candidate(&p, t));
            assert_eq!(cache.display_cell(&p, t), SizeCell::Previous(99));
            assert_eq!(cache.exact_bytes(&p, t), None);
        }
        assert_eq!(cache.revision, revision);
        assert!(!cache.snapshot_mutation(&event));
        let deadline = cache.next_visible_retry(now).unwrap();
        assert_eq!(deadline, now + Duration::from_secs(28));
        assert!(!cache.install_catalog(outstanding, completed(&p, 7, deadline), false, deadline));
        assert!(cache.automatic_candidate(&p, deadline));
        assert!(cache.calculate(&[p], now).is_some());
    }

    #[test]
    fn suppressing_a_stale_snapshot_still_evicts_it_and_notifies_selection() {
        let now = Instant::now();
        let p = PathBuf::from("root/secure");
        let mut cache = Cache::default();
        cache.set_visible([p.clone()]);
        cache.install_visible(completed(&p, 99, now), now);
        let event = Mutation { path: p.join("file"), suppress: false, subtree: false };
        assert!(cache.watch_mutation(&event, now));
        let revision = cache.revision;
        assert!(cache.watch_mutation(&Mutation { path: p.clone(), suppress: true, subtree: true }, now));
        assert_ne!(cache.revision, revision);
        assert_eq!(cache.display_cell(&p, now), SizeCell::Unknown);
    }

    #[test]
    fn returning_to_visible_rows_requires_access_without_invalidating_fresh_totals() {
        let p = PathBuf::from("root/secure");
        let now = Instant::now();
        let mut c = Cache::default();
        c.set_visible([p.clone()]);
        c.install_visible(completed(&p, 10, now), now);
        c.guard_visible();
        assert_eq!(c.display_cell(&p, now), SizeCell::Unknown);
        assert_eq!(c.validation_paths(), vec![p.clone()]);
        c.validated(p.clone(), true);
        assert_eq!(c.display_cell(&p, now), SizeCell::Exact(10));
        c.guard_visible();
        c.validated(p.clone(), false);
        assert_eq!(c.display_cell(&p, now), SizeCell::Unknown);
    }

    #[test]
    fn early_catalog_row_keeps_its_own_access_and_freshness_decision() {
        let mut cache = Cache::default();
        let p = PathBuf::from("root/a");
        let now = Instant::now();
        cache.set_visible([p.clone()]);
        assert!(cache.install_catalog(cache.viewport_ticket(), completed(&p, 99, now), false, now));
        cache.guard_restored();
        assert!(cache.validation_paths().is_empty());
        assert_eq!(cache.exact_bytes(&p, now), Some(99));
    }

    #[test]
    fn pending_catalog_permission_loss_clears_previous_and_unknown_zero() {
        let now = Instant::now();
        let mut c = Cache::default();
        let p = PathBuf::from("test/child");
        c.set_visible([p.clone()]);
        let mut pending = completed(&p, 0, now);
        pending.catalog_pending = true;
        pending.state = State::Partial;
        pending.report.skipped = 1;
        assert!(c.install_catalog(c.viewport_ticket(), pending, false, now));
        assert_eq!(c.display_cell(&p, now), SizeCell::Stale);
        assert!(c.retire_catalog(&p));
        assert!(!c.retire_catalog(&p));
        assert!(c.display_snapshot(&p).is_none());
        c.validated(key(&p), false);
        assert_eq!(c.display_cell(&p, now), SizeCell::Unknown);
    }

    #[test]
    fn viewport_watcher_churn_keeps_previous_without_rescanning_or_sorting() {
        let now = Instant::now();
        let mut c = Cache::default();
        let p = PathBuf::from("test/child");
        c.set_visible([p.clone()]);
        let t = c.viewport_ticket();
        assert!(c.install_catalog(t, completed(&p, 42, now), false, now));
        let old = c.revision;
        assert!(!c.install_catalog(t, completed(&p, 42, now), false, now));
        assert_eq!(c.revision, old);
        let mut pending = completed(&p, 42, now);
        pending.catalog_pending = true;
        assert!(c.install_catalog(t, pending.clone(), false, now));
        assert_eq!(c.display_cell(&p, now), SizeCell::Previous(42));
        assert_eq!(c.exact_bytes(&p, now), None);
        assert!(!c.automatic_candidate(&p, now));
        assert!(!c.install_catalog(t, pending, false, now));
        assert!(c.automatic_candidate(&p, now + Duration::from_secs(9)));
        assert!(c.install_catalog(t, completed(&p, 78, now), false, now));
        assert_eq!(c.exact_bytes(&p, now), Some(78));
        assert!(c.retire_catalog(&p));
        assert!(c.display_snapshot(&p).is_none());
        c.validated(key(&p), false);
        assert!(c.display_snapshot(&p).is_none());
    }

    #[test]
    fn viewport_return_after_lost_coverage_requires_more_than_access() {
        let now = Instant::now();
        let mut c = Cache::default();
        let p = PathBuf::from("test/child");
        c.set_visible([p.clone()]);
        assert!(c.install_catalog(c.viewport_ticket(), completed(&p, 42, now), false, now));
        c.update_visible([]);
        c.guard_newly_visible(std::slice::from_ref(&p));
        c.set_visible([p.clone()]);
        c.validated(key(&p), true);
        assert_eq!(c.exact_bytes(&p, now), None);
        assert_eq!(c.display_cell(&p, now), SizeCell::Previous(42));
        assert!(c.automatic_candidate(&p, now));
        assert!(c.install_catalog(c.viewport_ticket(), completed(&p, 76, now), false, now));
        assert_eq!(c.exact_bytes(&p, now), Some(76));
        assert!(c.retire_catalog(&p));
        assert!(!c.retire_catalog(&p));
        assert_eq!(c.exact_bytes(&p, now), None);
    }

    #[test]
    fn viewport_batch_promotes_previous_and_rejects_late_rows() {
        let now = Instant::now();
        let mut c = Cache::default();
        let p = PathBuf::from("test/child");
        c.set_visible([p.clone()]);
        let t = c.viewport_ticket();
        assert!(c.install_catalog(t, completed(&p, 42, now), true, now));
        assert_eq!(c.display_cell(&p, now), SizeCell::Previous(42));
        assert_eq!(c.exact_bytes(&p, now), None);
        assert!(c.install_catalog(t, completed(&p, 76, now), false, now));
        assert_eq!(c.exact_bytes(&p, now), Some(76));
        c.invalidate(Some(&p));
        assert!(!c.install_catalog(t, completed(&p, 87, now), false, now));
        let ticket = c.viewport_ticket();
        assert!(c.begin(std::slice::from_ref(&p), now).is_some());
        assert!(!c.install_catalog(ticket, completed(&p, 87, now), false, now));
        assert_eq!(c.cell(&p, now),SizeCell::Calculating);
    }

    #[test]
    fn resident_results_survive_selection_navigation_and_ordinary_time() {
        let now = Instant::now();
        let path = PathBuf::from("fixture/a");
        let mut cache = Cache::default();
        let ticket = cache.begin(&[path.clone()], now).unwrap();
        assert_eq!(cache.cell(&path, now), SizeCell::Calculating);
        cache.publish(ticket, completed(&path, 123, now), now);
        cache.finish_missing(ticket, false, now);
        // Cache lookup has no tab, selection or listing-version dependency.
        assert_eq!(cache.cell(&path, now), SizeCell::Exact(123));
        assert_eq!(
            cache.cell(Path::new("fixture/unvisited"), now),
            SizeCell::Unknown
        );
        assert_eq!(
            cache.cell(&path, now + Duration::from_secs(30)),
            SizeCell::Exact(123)
        );
        assert_eq!(cache.cell(&path, now + MAX_AGE), SizeCell::Cached(123));
        assert!(cache.expire(now + MAX_AGE));
        assert_eq!(cache.next_expiry(now + MAX_AGE), Some(REFRESH_AGE - MAX_AGE));
        let later = now + Duration::from_secs(86400);
        assert_eq!(cache.cell(&path, later), SizeCell::Cached(123));
        assert_eq!(cache.exact_bytes(&path, later), Some(123));
        assert!(cache.expire(later));
        assert!(!cache.expire(later));
        cache.invalidate(Some(&path));
        assert_eq!(cache.cell(&path, later), SizeCell::Stale);
        assert_eq!(cache.exact_bytes(&path, later), None);
        let newer = cache.begin(&[path.clone()], later).unwrap();
        cache.publish(newer, completed(&path, 456, later), later);
        cache.finish_missing(newer, false, later);
        assert_eq!(cache.cell(&path, later), SizeCell::Exact(456));
    }
    #[test]
    fn changes_invalidate_ancestors_descendants_and_inflight_snapshots() {
        let now = Instant::now();
        let mut cache = Cache::default();
        let root = PathBuf::from("fixture/root");
        let child = root.join("child");
        let sibling = PathBuf::from("fixture/other");
        let ticket = cache
            .begin(&[root.clone(), child.clone(), sibling.clone()], now)
            .unwrap();
        for p in [&root, &child, &sibling] {
            cache.publish(ticket, completed(p, 10, now), now);
        }
        cache.finish_missing(ticket, false, now);
        cache.invalidate(Some(&child.join("nested/changed.txt")));
        assert_eq!(cache.cell(&root, now), SizeCell::Stale);
        assert_eq!(cache.cell(&child, now), SizeCell::Stale);
        assert_eq!(cache.cell(&sibling, now), SizeCell::Exact(10));
        let next = cache.begin(&[child.clone()], now).unwrap();
        cache.invalidate(Some(&root));
        cache.publish(next, completed(&child, 99, now), now);
        cache.finish_missing(next, false, now);
        assert_eq!(cache.cell(&child, now), SizeCell::Stale);
        cache.invalidate(None);
        assert_eq!(cache.cell(&sibling, now), SizeCell::Stale);
    }
    #[test]
    fn concurrent_duplicate_requests_share_one_reservation() {
        let cache = std::sync::Arc::new(std::sync::Mutex::new(Cache::default()));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let cache = cache.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    cache
                        .lock()
                        .unwrap()
                        .begin(&[PathBuf::from("same")], Instant::now())
                        .is_some()
                })
            })
            .collect();
        assert_eq!(
            threads
                .into_iter()
                .map(|t| t.join().unwrap() as usize)
                .sum::<usize>(),
            1
        );
    }
    #[test]
    fn older_completions_cannot_replace_newer_results() {
        let now = Instant::now();
        let path = PathBuf::from("fixture");
        let mut cache = Cache::default();
        let old = cache.begin(&[path.clone()], now).unwrap();
        cache.finish_missing(old, true, now);
        let new = cache.begin(&[path.clone()], now).unwrap();
        assert!(cache.publish(new, completed(&path, 200, now), now));
        cache.finish_missing(new, false, now);
        assert!(!cache.publish(old, completed(&path, 1, now), now));
        assert_eq!(cache.cell(&path, now), SizeCell::Exact(200));
    }
    #[test]
    fn ordinary_child_calculation_preserves_parent_until_totals_change() {
        let mut cache = Cache::default();
        let now = Instant::now();
        let root = PathBuf::from("root");
        let child = root.join("child");
        let first = cache.calculate(&[root.clone()], now).unwrap();
        cache.publish(first, completed(&child, 10, now), now);
        cache.publish(first, completed(&root, 10, now), now);
        cache.finish_missing(first, false, now);
        for bytes in [10, 20] {
            let ticket = cache.calculate(&[child.clone()], now).unwrap();
            assert_eq!(cache.cell(&root, now), SizeCell::Exact(10));
            cache.publish(ticket, completed(&child, bytes, now), now);
            cache.finish_missing(ticket, false, now);
        }
        assert_eq!(cache.cell(&root, now), SizeCell::Stale);
        assert_eq!(cache.cell(&child, now), SizeCell::Exact(20));
    }
    #[test]
    fn manual_child_recalculation_invalidates_an_older_parent_snapshot() {
        let now = Instant::now();
        let root = PathBuf::from("root");
        let child = root.join("child");
        let mut cache = Cache::default();
        let first = cache.begin(&[root.clone()], now).unwrap();
        cache.publish(first, completed(&root, 100, now), now);
        cache.finish_missing(first, false, now);
        assert_eq!(cache.cell(&root, now), SizeCell::Exact(100));
        let next = cache.begin(&[child.clone()], now).unwrap();
        assert_eq!(cache.cell(&root, now), SizeCell::Stale);
        cache.publish(next, completed(&child, 120, now), now);
        cache.finish_missing(next, false, now);
        assert_eq!(cache.cell(&child, now), SizeCell::Exact(120));
        assert_eq!(cache.cell(&root, now), SizeCell::Stale);
    }
    #[test]
    fn refresh_retains_display_until_denied_and_never_leaks_a_pending_snapshot() {
        let now=Instant::now();
        let mut cache=Cache::default();
        let path=PathBuf::from("visible");
        let t=cache.calculate(std::slice::from_ref(&path),now).unwrap();
        cache.publish(t,completed(&path,42,now),now);
        cache.finish_missing(t,false,now);
        cache.invalidate(Some(&path.join("changed")));
        assert_eq!(cache.display_cell(&path,now),SizeCell::Previous(42));
        let t=cache.calculate(std::slice::from_ref(&path),now).unwrap();
        assert_eq!(cache.display_cell(&path,now),SizeCell::Previous(42));
        cache.mutation(&Mutation {path:path.clone(),subtree:true,suppress:true});
        assert!(!cache.publish(t,completed(&path,99,now),now));
        cache.finish_missing(t,false,now);
        assert_eq!(cache.display_cell(&path,now),SizeCell::Failed);
    }
    #[test]
    fn unrelated_history_overflow_preserves_reserved_results() {
        let now = Instant::now();
        let root = PathBuf::from("root");
        let mut cache = Cache::default();
        let ticket = cache.begin(&[root.clone()], now).unwrap();
        for i in 0..140 {
            cache.invalidate(Some(&PathBuf::from(format!("other/{i}"))));
        }
        cache.publish(ticket, completed(&root, 5, now), now);
        cache.finish_missing(ticket, false, now);
        assert_eq!(cache.cell(&root, now), SizeCell::Exact(5));
    }
    #[test]
    fn reads_and_invalidation_never_create_automatic_work() {
        let now = Instant::now();
        let mut cache = Cache::default();
        for _ in 0..100 {
            assert_eq!(
                cache.cell(Path::new("never-scanned"), now),
                SizeCell::Unknown
            );
        }
        cache.invalidate(Some(Path::new("never-scanned")));
        cache.expire(now + MAX_AGE);
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.generation, 0);
    }
    #[test]
    fn retained_children_survive_deeper_result_floods_without_navigation_work() {
        let now = Instant::now();
        let root = PathBuf::from("root");
        let first = root.join("first");
        let second = root.join("second");
        let mut cache = Cache::default();
        let ticket = cache.begin(&[root.clone()], now).unwrap();
        let mut inbox = Inbox::new(&[root.clone()]);
        inbox.push(completed(&first, 1, now));
        for i in 0..1000 {
            inbox.push(completed(&first.join(format!("deep/{i}")), 1, now));
        }
        inbox.push(completed(&second, 2, now));
        inbox.push(completed(&root, 3, now));
        for result in inbox.drain() {
            cache.publish(ticket, result, now);
        }
        for i in 0..1000 {
            cache.publish(
                ticket,
                completed(&second.join(format!("deep/{i}")), 1, now),
                now,
            );
        }
        cache.finish_missing(ticket, false, now);
        assert!(cache.len() <= CACHE_CAPACITY);
        assert_eq!(cache.cell(&first, now), SizeCell::Exact(1));
        assert_eq!(cache.cell(&second, now), SizeCell::Exact(2));
        assert_eq!(cache.cell(&root, now), SizeCell::Exact(3));
        // Navigation only reads: it cannot increment a generation or reserve work.
        for _ in 0..10 {
            cache.metric_cell(&first, Metric::Files, now);
        }
        assert_eq!(cache.generation, ticket.generation);
        assert!(cache.active.is_none());
        cache.invalidate(Some(&first));
        assert_eq!(cache.cell(&root, now), SizeCell::Stale);
        assert_eq!(cache.cell(&first, now), SizeCell::Stale);
        assert_eq!(cache.cell(&second, now), SizeCell::Exact(2));
    }
    #[test]
    fn metric_counts_share_partial_calculating_and_aged_snapshot_states() {
        let now = Instant::now();
        let root = PathBuf::from("root");
        let mut cache = Cache::default();
        assert_eq!(
            cache.metric_cell(&root, Metric::Folders, now),
            SizeCell::Unknown
        );
        let ticket = cache.begin(&[root.clone()], now).unwrap();
        assert_eq!(
            cache.metric_cell(&root, Metric::Files, now),
            SizeCell::Calculating
        );
        let mut result = completed(&root, 4, now);
        result.report.files = 8;
        result.report.folders = 3;
        result.report.skipped = 1;
        result.state = State::Partial;
        cache.publish(ticket, result, now);
        cache.finish_missing(ticket, false, now);
        assert_eq!(
            cache.metric_cell(&root, Metric::Files, now),
            SizeCell::Partial(8)
        );
        assert_eq!(
            cache.metric_cell(&root, Metric::Folders, now + MAX_AGE),
            SizeCell::Partial(3)
        );
        cache.invalidate(Some(&root));
        assert_eq!(
            cache.metric_cell(&root, Metric::Files, now),
            SizeCell::Stale
        );
    }
    #[test]
    fn bounded_cache_and_mailbox_keep_explicit_roots() {
        let now = Instant::now();
        let root = PathBuf::from("root");
        let mut inbox = Inbox::new(&[root.clone()]);
        inbox.push(completed(&root, 10, now));
        for i in 0..1000 {
            inbox.push(completed(&root.join(i.to_string()), i, now));
        }
        let entries = inbox.drain();
        assert_eq!(entries.len(), CACHE_CAPACITY);
        assert!(entries.iter().any(|e| e.path == root));
        let mut cache = Cache::new(MAX_REQUEST_PATHS, MAX_AGE);
        for i in 0..(MAX_REQUEST_PATHS + 5) {
            let path = root.join(i.to_string());
            let ticket = cache.begin(&[path.clone()], now).unwrap();
            cache.publish(ticket, completed(&path, i as u64, now), now);
            cache.finish_missing(ticket, false, now);
        }
        assert_eq!(cache.len(), MAX_REQUEST_PATHS);
        assert!(cache
            .begin(&vec![root; MAX_REQUEST_PATHS + 1], now)
            .is_none());
    }
    #[test]
    fn unreadable_or_excluded_folder_is_unavailable_without_requeue() {
        let now = Instant::now();
        let path = PathBuf::from("protected");
        let mut cache = Cache::default();
        cache.set_visible([path.clone()]);
        for (errors, skipped) in [(0, 1), (1, 0)] {
            let ticket = cache.calculate(std::slice::from_ref(&path), now).unwrap();
            let report = SizeReport { errors, skipped, done: true,
                first_error: Some("Cannot enumerate the selected folder".into()), ..Default::default() };
            assert!(cache.publish(ticket, DirectoryStats::new(path.clone(), report), now));
            cache.finish_missing(ticket, false, now);
            assert_eq!(cache.cell(&path, now), SizeCell::Failed);
            assert!(!cache.automatic_candidate(&path, now));
        }
    }

    #[test]
    fn partial_failed_and_cancelled_results_are_never_exact() {
        let now = Instant::now();
        let path = PathBuf::from("root");
        let mut cache = Cache::default();
        for (report, expected) in [
            (
                SizeReport {
                    bytes: 5,
                    files: 1,
                    skipped: 1,
                    done: true,
                    ..Default::default()
                },
                SizeCell::Partial(5),
            ),
            (
                SizeReport {
                    errors: 1,
                    done: true,
                    ..Default::default()
                },
                SizeCell::Failed,
            ),
            (
                SizeReport {
                    bytes: 5,
                    cancelled: true,
                    done: true,
                    ..Default::default()
                },
                SizeCell::Cancelled,
            ),
        ] {
            let ticket = cache.begin(&[path.clone()], now).unwrap();
            let mut stats = DirectoryStats::new(path.clone(), report);
            stats.observed_at = now;
            cache.publish(ticket, stats, now);
            cache.finish_missing(ticket, false, now);
            assert_eq!(cache.cell(&path, now), expected);
            assert!(cache.exact_bytes(&path, now).is_none());
        }
    }
    #[cfg(windows)]
    #[test]
    fn windows_keys_preserve_unusual_names_and_normalize_prefixes() {
        use std::os::windows::ffi::OsStringExt;
        assert_eq!(
            key(Path::new(r"C:\A\.\B\..\Child")),
            key(Path::new(r"\\?\c:\A\Child"))
        );
        assert_eq!(
            key(Path::new(r"\\?\UNC\server\share\A")),
            key(Path::new(r"\\server\share\A"))
        );
        assert_ne!(key(Path::new(r"C:\case\a")), key(Path::new(r"C:\case\A")));
        let unusual = PathBuf::from(std::ffi::OsString::from_wide(&[
            b'C' as u16,
            58,
            92,
            0xd800,
        ]));
        assert_eq!(key(&unusual).file_name(), unusual.file_name());
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    fn root() -> PathBuf {
        #[cfg(windows)] { PathBuf::from(r"C:\FileOP-fixture\root") }
        #[cfg(not(windows))] { PathBuf::from("/FileOP-fixture/root") }
    }
    fn scanned(path: PathBuf, now: Instant) -> Cache {
        let mut cache = Cache::default();
        let ticket = cache.begin(&[path.clone()], now).unwrap();
        let mut stats = DirectoryStats::new(path, SizeReport { bytes: 12345, files: 7, folders: 3,
            done: true, ..Default::default() });
        stats.observed_at = now;
        cache.publish(ticket, stats, now);
        cache.finish_missing(ticket, false, now);
        cache
    }
    #[test]
    fn restart_keeps_all_metrics_but_never_claims_freshness_or_queues_io() {
        let now = Instant::now(); let wall = SystemTime::now(); let path = root();
        let cache = scanned(path.clone(), now);
        let disk = cache.disk_snapshot(SystemTime::now());
        let json = serde_json::to_vec(&disk).unwrap();
        let mut restored = Cache::default();
        restored.restore_disk(serde_json::from_slice(&json).unwrap(), now, wall + Duration::from_secs(1));
        for (metric, value) in [(Metric::Bytes, 12345), (Metric::Files, 7), (Metric::Folders, 3)] {
            assert_eq!(restored.metric_cell(&path, metric, now), SizeCell::Cached(value));
        }
        assert_eq!(restored.len(), 1);
        assert!(!restored.automatic_candidate(&path, now)); // not visible; reads never enqueue
        restored.set_visible([path.clone()]);
        assert!(!restored.automatic_candidate(&path, now)); // recent snapshots get a refresh interval
        assert!(restored.automatic_candidate(&path, now + REFRESH_AGE));
    }
    #[test]
    fn late_disk_load_cannot_resurrect_mutated_or_replace_live_results() {
        let now = Instant::now(); let path = root();
        let disk = scanned(path.clone(), now).disk_snapshot(SystemTime::now());
        let mut restored = Cache::default();
        restored.invalidate(Some(&path.join("changed.txt")));
        restored.restore_disk(disk.clone(), now, SystemTime::now());
        assert_eq!(restored.cell(&path, now), SizeCell::Stale);
        let mut live = scanned(path.clone(), now);
        live.restore_disk(disk, now, SystemTime::now());
        assert_eq!(live.cell(&path, now), SizeCell::Exact(12345));
        let mut empty = Cache::default();
        for _ in 0..150 { empty.invalidate(Some(&root().join("other"))); }
        empty.restore_disk(scanned(path.clone(), now).disk_snapshot(SystemTime::now()), now, SystemTime::now());
        assert_eq!(empty.cell(&path, now), SizeCell::Stale);
    }
    #[test]
    fn persisted_partial_invalidated_future_expired_and_unknown_versions_are_safe() {
        let now = Instant::now(); let wall = SystemTime::now(); let path = root();
        let disk = scanned(path.clone(), now).disk_snapshot(SystemTime::now());
        for variant in 0..5 {
            let mut copy = disk.clone();
            match variant {
                0 => copy.entries[0].report.skipped = 1,
                1 => copy.entries[0].invalidated = true,
                2 => copy.entries[0].calculated_at = wall + Duration::from_secs(3600),
                3 => copy.entries[0].calculated_at = wall - DISK_MAX_AGE - Duration::from_secs(1),
                _ => copy.version = 2,
            }
            let mut restored = Cache::default();
            restored.restore_disk(copy, now, SystemTime::now());
            assert_eq!(restored.cell(&path, now), match variant {
                0 => SizeCell::Partial(12345), 1 => SizeCell::Stale, _ => SizeCell::Unknown });
        }
    }
    #[test]
    fn navigating_away_during_refresh_preserves_old_values_and_invalidation() {
        let now = Instant::now(); let path = root();
        for mutated in [false, true] {
            let mut cache = scanned(path.clone(), now);
            cache.set_visible([path.clone()]);
            let later = now + REFRESH_AGE;
            let ticket = cache.begin_automatic(&[path.clone()], later).unwrap();
            assert_eq!(cache.disk_snapshot(SystemTime::now()).entries.len(), 1);
            if mutated { cache.invalidate(Some(&path.join("changed"))); }
            cache.finish_missing(ticket, true, later);
            cache.retry_cancelled_scan(ticket);
            assert_eq!(cache.cell(&path, later), if mutated { SizeCell::Stale } else { SizeCell::Cached(12345) });
            assert_eq!(cache.entry(&path).unwrap().stats.report.files, 7);
        }
    }
    #[test]
    fn failed_refresh_keeps_cached_values_without_repeated_scanning() {
        let now = Instant::now(); let path = root(); let mut cache = scanned(path.clone(), now);
        cache.set_visible([path.clone()]);
        let later = now + REFRESH_AGE;
        let ticket = cache.begin_automatic(&[path.clone()], later).unwrap();
        cache.finish_missing(ticket, false, later); // failed worker
        assert_eq!(cache.cell(&path, later), SizeCell::Cached(12345));
        assert!(!cache.automatic_candidate(&path, later + Duration::from_secs(5)));
        assert_eq!(cache.next_expiry(later), Some(REFRESH_AGE));
        cache.expire(later + REFRESH_AGE);
        assert!(cache.automatic_candidate(&path, later + REFRESH_AGE));
    }
    #[test]
    fn refresh_is_bounded_and_does_not_replenish_admission_on_each_tick() {
        let now = Instant::now(); let path = root(); let mut cache = scanned(path.clone(), now);
        cache.set_visible([path.clone()]);
        assert!(!cache.automatic_candidate(&path, now + MAX_AGE));
        assert!(cache.expire(now + REFRESH_AGE));
        let ticket = cache.begin_automatic(&[path.clone()], now + REFRESH_AGE).unwrap();
        assert!(cache.begin_automatic(&[path.clone()], now + REFRESH_AGE).is_none());
        let mut stats = DirectoryStats::new(path.clone(), SizeReport { bytes: 99, done: true, ..Default::default() });
        stats.observed_at = now + REFRESH_AGE;
        cache.publish(ticket, stats, now + REFRESH_AGE);
        cache.finish_missing(ticket, false, now + REFRESH_AGE);
        assert!(!cache.automatic_candidate(&path, now + REFRESH_AGE + MAX_AGE));
    }
    #[cfg(windows)]
    #[test]
    fn cached_unc_and_non_unicode_paths_round_trip_without_filesystem_probes() {
        use std::os::windows::ffi::OsStringExt;
        let now = Instant::now();
        for path in [PathBuf::from(r"\\fileop-offline-invalid\share\folder"),
            PathBuf::from(std::ffi::OsString::from_wide(&[67, 58, 92, 0xd800]))] {
            let disk = scanned(path.clone(), now).disk_snapshot(SystemTime::now());
            let mut restored = Cache::default();
            restored.restore_disk(disk, now, SystemTime::now());
            assert_eq!(restored.cell(&path, now), SizeCell::Cached(12345));
        }
    }
}
