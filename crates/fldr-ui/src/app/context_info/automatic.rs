//! Viewport-driven orchestration for the shared scanner and cache.
use super::{App, SizeJob, Work};
use fldr_model::{
    app_state::BgResult,
    automatic_stats::{enabled, StorageKind},
    folder_stats,
    location::Location,
    pane::TabId,
    tab::LoadState,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(PartialEq)]
struct ViewportIntent {
    directory: PathBuf,
    span: (Option<usize>, Option<usize>, usize),
    sort: (
        fldr_model::file_entry::SortColumn,
        fldr_model::file_entry::SortDir,
    ),
    filter: String,
    kinds: (bool, bool),
    settings: [bool; 5],
}

#[derive(Default)]
pub(super) struct Automatic {
    visible: HashMap<TabId, (PathBuf, Vec<PathBuf>)>,
    intents: HashMap<TabId, ViewportIntent>,
    storage: fldr_model::automatic_stats::Classifications,
    armed: bool,
    suspended: bool,
    observation: fldr_model::automatic_stats::ObservationWake,
    priority: Option<TabId>,
    next: u64,
    pending: HashMap<TabId, u64>,
    ready: HashMap<TabId, u64>,
    retry: Option<Instant>,
    pub running: bool,
    pub manual: Option<(TabId, Vec<PathBuf>, u64, Vec<PathBuf>)>,
}

impl App {
    /// Driven by the window lifecycle, even when no frames are being painted.
    /// Keep the live watches and dirty bits. Explicit requests remain independent.
    pub(crate) fn statistics_activity_changed(&mut self, _cx: &mut gpui::Context<Self>) {
        let auto = &mut self.context_info.automatic;
        if auto.suspended == self.stats_minimized { return; }
        auto.suspended = self.stats_minimized;
        if self.stats_minimized {
            auto.pending.clear();
            auto.ready.clear();
            if auto.running {
                if let Some(job) = self.context_info.scan.as_mut().filter(|job| !job.report.done) {
                    job.request_cancel();
                }
            }
            self.context_info.retire_access_checks();
            return;
        }
        // Recheck access before exposing cached values again. A live revision
        // may also have arrived while viewport work was suspended.
        self.context_info.stats.guard_visible();
        self.validate_statistics();
        self.resort_folder_statistics();
        self.arm_stats_persistence();
        self.arm_automatic_statistics();
    }

    pub(crate) fn leave_statistics_viewport(&mut self, tab: TabId) {
        let auto = &mut self.context_info.automatic;
        auto.visible.remove(&tab);
        auto.pending.remove(&tab);
        auto.ready.remove(&tab);
        auto.intents.remove(&tab);
        if auto.running {
            if let Some(job) = self.context_info.scan.as_mut().filter(|job| job.tab == tab) {
                job.request_cancel();
            }
        }
        self.protect_statistics_viewports(false);
    }

    /// Called after a file view has a live, laid-out viewport. Never performs IO.
    pub(crate) fn observe_automatic_statistics(&mut self, tab: TabId, rows: &[usize]) {
        if self.stats_minimized { return; }
        let Some(data) = self.tab_data_for(tab) else {
            return;
        };
        let Location::Directory(directory) = &data.location else {
            return;
        };
        let directory = directory.clone();
        let Some(state) = self.state.tab_states.get(&tab) else {
            return;
        };
        if state.load_state != LoadState::Loaded {
            return;
        }
        let intent = ViewportIntent {
            directory: directory.clone(),
            span: (rows.first().copied(), rows.last().copied(), rows.len()),
            sort: (data.sort_col.clone(), data.sort_dir.clone()),
            filter: state.filter.to_string(),
            kinds: (state.show_files, state.show_folders),
            settings: [
                self.state.settings.automatic_folder_statistics,
                self.state.settings.folder_statistics_ssd,
                self.state.settings.folder_statistics_hdd,
                self.state.settings.folder_statistics_network,
                self.state.settings.show_hidden,
            ],
        };
        let intent_changed = self.context_info.automatic.intents.get(&tab) != Some(&intent);
        self.context_info.automatic.intents.insert(tab, intent);
        let paths = fldr_model::automatic_stats::visible_size_rows(&directory, &state.entries, rows);
        let priority_changed =
            self.context_info.automatic.priority != Some(self.state.focused_tile);
        let changed = intent_changed
            || self.context_info.automatic.visible.get(&tab)
                != Some(&(directory.clone(), paths.clone()))
            || priority_changed;
        self.context_info.automatic.priority = Some(self.state.focused_tile);
        self.context_info
            .automatic
            .visible
            .insert(tab, (directory, paths));
        if changed {
            self.context_info.automatic.pending.remove(&tab);
            self.context_info.automatic.ready.remove(&tab);
            self.protect_statistics_viewports(intent_changed || priority_changed);
            #[cfg(windows)]
            if fldr_core::fs::folder_size::rc2_enabled() {
                // Start the read-only batch as soon as layout identifies the
                // rows. The general cache still gates recursive fallback.
                self.prepare_visible_sizes();
            }
            if let Some(c) = &self.context_info.coordinator {
                let tx = self.tx.clone();
                let paths = &self.context_info.automatic.visible[&tab].1;
                let missing: Vec<_> = paths.iter().filter(|p|
                    self.context_info.stats.cell(p, Instant::now()) == folder_stats::SizeCell::Unknown)
                    .cloned().collect();
                if !missing.is_empty() {
                    let generation = self.context_info.current_access_generation();
                    c.lookup(missing, move |hits| { let _ = tx.send(BgResult::FolderStatsIndexed { generation, hits }); });
                }
            }
        }
        let auto = &mut self.context_info.automatic;
        if auto
            .observation
            .update(changed, auto.running, &self.state.settings)
        {
            self.arm_automatic_statistics();
        }
    }

    /// Same live-pane checks and focus priority as dispatch. Protect terminal
    /// visible snapshots across batches before descendant results can evict them.
    fn protect_statistics_viewports(&mut self, reset_budget: bool) {
        let mut panes = self.state.pane_tree.visible_panes();
        panes.sort_by_key(|tab| (*tab != self.state.focused_tile, *tab));
        let mut paths = Vec::new();
        for tab in panes {
            let Some(data) = self.tab_data_for(tab) else {
                continue;
            };
            let Some(state) = self.state.tab_states.get(&tab) else {
                continue;
            };
            let Some((directory, visible)) = self.context_info.automatic.visible.get(&tab) else {
                continue;
            };
            if fldr_model::automatic_stats::viewport_enabled(&data.view_mode)
                && state.load_state == LoadState::Loaded
                && matches!(&data.location, Location::Directory(path) if path == directory)
            {
                paths.extend(visible.iter().cloned());
            }
        }
        if let Some(c) = &self.context_info.coordinator { c.visible(&paths); }
        self.context_info.stats.guard_newly_visible(&paths);
        if reset_budget {
            self.context_info.stats.set_visible(paths);
        } else {
            self.context_info.stats.update_visible(paths);
        }
        self.validate_statistics();
    }

    pub(crate) fn arm_automatic_statistics(&mut self) {
        if self.stats_minimized || self.context_info.automatic.armed { return; }
        self.context_info.automatic.armed = true;
        let _ = self.tx.send(BgResult::AutomaticFolderStats);
    }

    pub(crate) fn coalesce_statistics(&mut self) {
        if self.stats_minimized || !self.state.settings.automatic_folder_statistics { return; }
        if self.context_info.automatic.armed {
            return;
        }
        #[cfg(windows)]
        let refresh = !fldr_core::fs::folder_size::rc2_enabled()
            || fldr_core::search::native::enabled();
        #[cfg(not(windows))]
        let refresh = true;
        if refresh {
            self.context_info.automatic.ready.clear();
        }
        self.context_info.automatic.armed = true;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = tx.send(BgResult::AutomaticFolderStats);
        });
    }

    pub(crate) fn invalidate_automatic_statistics_storage(&mut self) {
        self.context_info.automatic.storage.invalidate();
        self.context_info.automatic.pending.clear();
        self.context_info.automatic.ready.clear();
        self.arm_automatic_statistics();
    }
    pub(crate) fn apply_statistics_storage(
        &mut self,
        path: PathBuf,
        kind: StorageKind,
        generation: u64,
    ) {
        self.context_info
            .automatic
            .storage
            .complete(&path, kind, generation, Instant::now());
        self.arm_automatic_statistics();
    }

    #[cfg(windows)]
    fn prepare_visible_sizes(&mut self) {
        if self.stats_minimized { return; }
        let auto = &mut self.context_info.automatic;
        if !self.state.settings.automatic_folder_statistics {
            auto.pending.clear();
            auto.ready.clear();
            return;
        }
        let rev = fldr_core::search::native::revision();
        for (&tab, (directory, paths)) in &auto.visible {
            if paths.is_empty() || auto.pending.contains_key(&tab) || auto.ready.get(&tab) == Some(&rev) {
                continue;
            }
            let directory = directory.clone();
            let cached = if fldr_core::fs::folder_size::rc2_enabled() {
                let now = Instant::now();
                auto.storage.get(&directory, now)
            } else { None };
            let paths = paths.clone();
            let tx = self.tx.clone();
            let ticket = self.context_info.stats.viewport_ticket();
            auto.next += 1;
            let id = auto.next;
            auto.pending.insert(tab, id);
            let s = &self.state.settings;
            let (ssd, hdd) = (s.folder_statistics_ssd, s.folder_statistics_hdd);
            self.rt.spawn_blocking(move || {
                // Only ordinary direct children, never links or mounted folders.
                // Classify the listed directory, not a possibly inaccessible
                // first child. Network share roots require a child path.
                let kind = if let Some(kind) = cached {
                    kind
                } else if directory.parent().is_none() {
                    let kind = fldr_win_space::storage::catalog_storage(&directory);
                    if kind == StorageKind::Unknown {
                        fldr_win_space::storage::statistics_storage(&paths[0])
                    } else { kind }
                } else {
                    fldr_win_space::storage::catalog_storage(&directory)
                };
                let send = |revision, previous, hits| {
                    let _ = tx.send(BgResult::FolderViewport {tab,id,ticket,kind,revision,previous,hits});
                };
                let enabled = match kind {
                    StorageKind::Ssd => ssd,
                    StorageKind::Hdd | StorageKind::FixedUnknown => hdd,
                    _ => false,
                };
                if enabled {
                    let (revision, hits) = fldr_core::search::native::viewport::visible_totals(
                        &directory, &paths, |hits| send(rev,true,hits));
                    send(revision,false,hits);
                } else {
                    send(rev,false,Vec::new());
                }
            });
        }
    }

    #[cfg(windows)]
    pub(crate) fn apply_visible_sizes(&mut self, tab: TabId, id: u64, ticket: folder_stats::Ticket,
        kind: StorageKind, revision: u64, previous: bool, hits: Vec<folder_stats::DirectoryStats>) -> bool {
        let auto = &mut self.context_info.automatic;
        if auto.pending.get(&tab) != Some(&id) { return false; }
        let current = fldr_core::search::native::revision();
        let now = Instant::now();
        if !previous {
            auto.pending.remove(&tab);
            auto.ready.insert(tab, revision);
            if let Some((directory, paths)) = auto.visible.get(&tab) {
                if fldr_core::fs::folder_size::rc2_enabled()
                    && matches!(kind, StorageKind::Ssd | StorageKind::Hdd | StorageKind::FixedUnknown)
                    && auto.storage.get(directory, now).is_none()
                {
                    auto.storage.remember(directory, kind, now);
                }
                for path in paths { auto.storage.remember(path,kind,now); }
            }
        }
        let mut changed = false;
        if (previous || current == revision) && enabled(&self.state.settings,kind) {
            if !previous {
                if let Some((_, paths)) = auto.visible.get(&tab) {
                    for path in paths {
                        let key = folder_stats::key(path);
                        if !hits.iter().any(|hit| hit.path == key) {
                            changed |= self.context_info.stats.retire_catalog(&key);
                        }
                    }
                }
            }
            for stats in hits {
                changed |= self.context_info.stats.install_catalog(ticket, stats, previous, now);
            }
        }
        if !previous { self.arm_automatic_statistics(); }
        if changed { self.resort_folder_statistics(); }
        changed
    }

    pub(crate) fn automatic_statistics_tick(&mut self) {
        self.context_info.automatic.armed = false;
        // Cache loading is local and asynchronous. Let it populate snapshots
        // before treating visible folders as unknown and starting duplicate IO.
        if self.stats_minimized || !self.context_info.stats_loaded { return; }
        let visible_panes = self.state.pane_tree.visible_panes();
        let live: HashMap<_, _> = visible_panes
            .into_iter()
            .filter_map(|tab| {
                let data = self.tab_data_for(tab)?;
                let state = self.state.tab_states.get(&tab)?;
                match &data.location {
                    Location::Directory(dir)
                        if fldr_model::automatic_stats::viewport_enabled(&data.view_mode)
                            && state.load_state == LoadState::Loaded =>
                    {
                        Some((tab, dir.clone()))
                    }
                    _ => None,
                }
            })
            .collect();
        let auto = &mut self.context_info.automatic;
        auto.visible
            .retain(|tab, (dir, _)| live.get(tab) == Some(dir));
        auto.intents.retain(|tab, _| live.contains_key(tab));
        auto.pending.retain(|tab, _| live.contains_key(tab));
        auto.ready.retain(|tab, _| live.contains_key(tab));
        #[cfg(windows)]
        self.prepare_visible_sizes();
        self.protect_statistics_viewports(false);
        let auto = &mut self.context_info.automatic;
        let allowed = self.state.settings.automatic_folder_statistics;
        if auto.running {
            if let Some(job) = &mut self.context_info.scan {
                let wanted = allowed
                    && auto.visible.get(&job.tab).is_some_and(|(_, paths)| {
                        job.paths.iter().all(|path| paths.contains(path))
                    })
                    && job.paths.iter().all(|path| {
                        auto.storage
                            .known(path)
                            .is_some_and(|kind| enabled(&self.state.settings, kind))
                    });
                if !wanted {
                    job.request_cancel();
                }
                if !job.report.done {
                    return;
                }
            }
        }
        if !allowed
            || self
                .context_info
                .scan
                .as_ref()
                .is_some_and(|job| !job.report.done)
        {
            return;
        }
        if fldr_core::fs::folder_size::rc2_enabled() {
            let now = Instant::now();
            let next = self.context_info.stats.next_visible_retry(now);
            let retry = &mut self.context_info.automatic.retry;
            if retry.is_some_and(|at| at <= now) { *retry = None; }
            if let Some(at) = next.filter(|at| retry.is_none_or(|old| *at < old)) {
                // One wake for the earliest deferred row. Subsequent bursts
                // can move the deadline without spawning a timer per event.
                *retry = Some(at);
                let tx = self.tx.clone();
                self.rt.spawn(async move {
                    tokio::time::sleep_until(at.into()).await;
                    let _ = tx.send(BgResult::AutomaticFolderStats);
                });
            }
        }
        let mut panes: Vec<_> = self
            .context_info
            .automatic
            .visible
            .keys()
            .copied()
            .collect();
        panes.sort_by_key(|tab| (*tab != self.state.focused_tile, *tab));
        let now = Instant::now();
        for tab in panes {
            if self.context_info.automatic.pending.contains_key(&tab) { continue; }
            let paths = self.context_info.automatic.visible[&tab].1.clone();
            let mut candidates = Vec::new();
            let mut batch_kind = None;
            for path in paths {
                // Keep partial/failed results; completed snapshots refresh only after the longer refresh interval.
                if !self.context_info.stats.automatic_candidate(&path, now) {
                    continue;
                }
                #[cfg(windows)]
                if !self.state.settings.folder_statistics_network
                    && path.components().any(|c| matches!(c, std::path::Component::Prefix(p)
                        if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..)))) {
                    continue;
                }
                let kind = self.context_info.automatic.storage.get(&path, now);
                let Some(kind) = kind else {
                    if let Some(generation) = self.context_info.automatic.storage.begin(&path) {
                        let tx = self.tx.clone();
                        self.rt.spawn_blocking(move || {
                            #[cfg(windows)]
                            let _priority =
                                fldr_win_space::storage::BackgroundStatisticsPriority::enter();
                            #[cfg(windows)]
                            let kind = fldr_win_space::storage::statistics_storage(&path);
                            #[cfg(not(windows))]
                            let kind = StorageKind::Unknown;
                            let _ = tx.send(BgResult::FolderStatsStorage {
                                path,
                                kind,
                                generation,
                            });
                        });
                    }
                    // A slow classification must not starve already classified siblings.
                    continue;
                };
                if !enabled(&self.state.settings, kind) {
                    continue;
                }
                if batch_kind.is_some_and(|first| first != kind) {
                    continue;
                }
                batch_kind = Some(kind);
                candidates.push(path);
                // Admit a viewport, not one child per storage round trip.
                // Network and seeking media retain the single-request limit.
                let batch = if kind == StorageKind::Ssd { 32 } else { 1 };
                if candidates.len() >= batch.min(self.context_info.stats.automatic_slots()) {
                    break;
                }
            }
            if candidates.is_empty() {
                continue;
            }
            let paths = candidates;
            let concurrency = fldr_model::automatic_stats::concurrency(batch_kind.unwrap())
                .min(self.context_info.stats.automatic_slots());
            let Some(ticket) = self.context_info.stats.begin_automatic(&paths, now) else {
                return;
            };
            let inbox = Arc::new(Mutex::new(folder_stats::Inbox::new(&paths)));
            let version = self.state.tab_states[&tab].entries_version;
            let Some(Work {
                tab,
                generation,
                paths,
                cancel,
            }) = super::size_job::dispatch(
                &mut self.context_info.scan,
                &mut self.context_info.next,
                Some((tab, paths, version)),
            )
            else {
                return;
            };
            let job: &mut SizeJob<TabId> = self.context_info.scan.as_mut().unwrap();
            job.dismissed = true;
            job.stats_ticket = Some(ticket);
            job.stats_inbox = Some(inbox.clone());
            self.context_info.automatic.running = true;
            let directories = paths.clone();
            self.submit_statistics(Work { tab, generation, paths, cancel }, directories, Some(concurrency), inbox);
            return;
        }
    }
}
