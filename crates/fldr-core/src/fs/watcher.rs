use fldr_model::app_state::{BgResult, FsChange};
use std::path::{Path, PathBuf};

pub struct WatcherHandle {
    #[cfg(windows)]
    _native: fldr_win_space::directory::DirectoryWatcher,
    #[cfg(not(windows))]
    _watcher: notify::RecommendedWatcher,
    pub watched_path: PathBuf,
}

#[derive(Debug)]
enum Change {
    Upsert(PathBuf),
    Remove(PathBuf),
    Rename(PathBuf, PathBuf),
    Rescan,
}

fn coalesce_rename_chains(events: Vec<Change>) -> Vec<Change> {
    let invalidated: std::collections::HashMap<_, _> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| match event {
            Change::Rename(from, _) | Change::Remove(from) => Some((from.clone(), index)),
            _ => None,
        })
        .collect();
    let mut result = Vec::new();
    let mut rename_destinations = std::collections::HashMap::<PathBuf, (usize, usize)>::new();
    let mut last_use = std::collections::HashMap::<PathBuf, usize>::new();
    let mut upserts = std::collections::HashSet::new();
    for (sequence, event) in events.into_iter().enumerate() {
        match event {
            // A removed or renamed temporary no longer has meaningful metadata.
            // Keep later recreations and only stat the surviving version.
            Change::Upsert(path) => {
                last_use.insert(path.clone(), sequence);
                if invalidated.get(&path).is_some_and(|index| *index > sequence) { continue; }
                if upserts.insert(path.clone()) { result.push(Change::Upsert(path)); }
            }
            Change::Remove(path) => {
                last_use.insert(path.clone(), sequence);
                upserts.remove(&path);
                rename_destinations.remove(&path);
                result.push(Change::Remove(path));
            }
            Change::Rename(from, to) => {
                upserts.remove(&from);
                upserts.remove(&to);
                // Moving this step earlier is unsafe if either endpoint was
                // reused in the meantime (editor backups, swaps, replacement).
                let prior = rename_destinations.remove(&from).filter(|&(index, start)| {
                    let Some(Change::Rename(original, _)) = result.get(index) else { return false };
                    [original, &to].iter().all(|path| last_use.get(*path).is_none_or(|t| *t <= start))
                });
                last_use.insert(from.clone(), sequence);
                last_use.insert(to.clone(), sequence);
                let (index, start) = prior.unwrap_or((result.len(), sequence));
                rename_destinations.insert(to.clone(), (index, start));
                if let Some(Change::Rename(_, destination)) = result.get_mut(index) {
                    *destination = to;
                } else {
                    result.push(Change::Rename(from, to));
                }
            }
            other => result.push(other),
        }
    }
    result
}

/// Resolve transient destinations in one backwards pass. An overwritten or
/// explicitly deleted destination has no surviving entry in this batch.
fn rename_redirects(events: &[Change]) -> std::collections::HashMap<usize, Option<PathBuf>> {
    let mut next = std::collections::HashMap::<&Path, Option<&Path>>::new();
    let mut redirects = std::collections::HashMap::new();
    for (i, event) in events.iter().enumerate().rev() {
        match event {
            Change::Rename(from, to) => {
                let end = next.insert(to, None).unwrap_or(Some(to));
                next.insert(from, end);
                if end != Some(to.as_path()) {
                    redirects.insert(i, end.map(Path::to_path_buf));
                }
            }
            Change::Remove(path) => { next.insert(path, None); }
            _ => {}
        }
    }
    redirects
}

/// Preserve the transient name for the ordered UI delta. The later rename
/// replaces this row with its final metadata in the same batch.
fn intermediate_entry(path: PathBuf, entry: &fldr_model::file_entry::FileEntry) -> fldr_model::file_entry::FileEntry {
    fldr_model::file_entry::FileEntryData {
        name: path.file_name().unwrap_or_default().to_string_lossy().as_ref().into(),
        path, kind: entry.kind(), size: entry.size(), modified: entry.modified,
        _is_hidden: entry.is_hidden(), _is_symlink: entry.is_symlink(),
        archive_root: None, recycle_info: None,
    }.into()
}

pub fn watch_path(path: &Path, tx: flume::Sender<BgResult>) -> anyhow::Result<WatcherHandle> {
    watch_path_with_mode(path, tx, false, None)
}

pub fn watch_pane_path(
    path: &Path, tx: flume::Sender<BgResult>, tab: fldr_model::pane::TabId, generation: u64,
) -> anyhow::Result<WatcherHandle> {
    watch_path_with_mode(path, tx, false, Some((tab, generation)))
}

pub fn watch_path_recursive(path: &Path, tx: flume::Sender<BgResult>) -> anyhow::Result<WatcherHandle> {
    watch_path_with_mode(path, tx, true, None)
}

fn watch_path_with_mode(
    path: &Path, tx: flume::Sender<BgResult>, recursive: bool,
    #[cfg_attr(not(windows), allow(unused_variables))] pane: Option<(fldr_model::pane::TabId, u64)>,
) -> anyhow::Result<WatcherHandle> {
    anyhow::ensure!(!super::scan_policy::is_scan_excluded(path) || crate::vault::live::mount_root(path).is_some(), "Background watching is disabled for this system directory");
    anyhow::ensure!(!super::preview::is_cloud_placeholder(path), "Background watching is disabled for an offline cloud directory");
    let directory = path.to_path_buf();
    let watched_path = directory.clone();
    let (events_tx, events_rx) = std::sync::mpsc::channel::<Vec<Change>>();
    #[cfg(windows)]
    let failure_tx = tx.clone();
    #[cfg(windows)]
    let failure_path = directory.clone();
    #[cfg(windows)]
    let native = fldr_win_space::directory::DirectoryWatcher::watch_with_subtree(path, recursive, move |events| {
        use fldr_win_space::directory::Change as Native;
        let events = events
            .into_iter()
            .filter_map(|event| match event {
                Native::Upsert(path) => Some(Change::Upsert(path)),
                Native::Remove(path) => Some(Change::Remove(path)),
                Native::Rename { from, to } => Some(Change::Rename(from, to)),
                Native::Rescan => Some(Change::Rescan),
                Native::Disabled => {
                    let _ = failure_tx.send(BgResult::WatcherDisabled { path: failure_path.clone(), pane });
                    None
                }
            })
            .collect();
        let _ = events_tx.send(events);
    })?;
    #[cfg(not(windows))]
    let watcher = {
        use notify::{
            event::{EventKind, ModifyKind, RenameMode},
            RecursiveMode, Watcher,
        };
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                let events = match result {
                    Ok(event) if event.need_rescan() => vec![Change::Rescan],
                    Ok(event) => match event.kind {
                        EventKind::Remove(_) => {
                            event.paths.into_iter().map(Change::Remove).collect()
                        }
                        EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                            if event.paths.len() == 2 =>
                        {
                            vec![Change::Rename(
                                event.paths[0].clone(),
                                event.paths[1].clone(),
                            )]
                        }
                        EventKind::Access(_) => return,
                        _ => event.paths.into_iter().map(Change::Upsert).collect(),
                    },
                    Err(_) => vec![Change::Rescan],
                };
                let _ = events_tx.send(events);
            })?;
        watcher.watch(path, if recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive })?;
        watcher
    };
    std::thread::Builder::new()
        .name("fldr-watch-metadata".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                let _ = tx.send(BgResult::FsEvent(directory));
                return;
            };
            while let Ok(mut events) = events_rx.recv() {
                // Coalesce write bursts while preserving rename/removal order.
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
                while events.len() < 8192 && std::time::Instant::now() < deadline {
                    let Ok(more) = events_rx.recv_timeout(std::time::Duration::from_millis(30)
                        .min(deadline.saturating_duration_since(std::time::Instant::now()))) else { break; };
                    events.extend(more);
                }
                if events.iter().any(|event| matches!(event, Change::Rescan)) {
                    if tx.send(BgResult::FsEvent(directory.clone())).is_err() {
                        break;
                    }
                    continue;
                }
                // A panic resolving one batch must not end the watcher thread;
                // fall back to a full rescan, which needs no per-event state.
                let changes = crate::util::guard::contain("fs-watcher", || runtime.block_on(async {
                    let mut changes = Vec::new();
                    let events = coalesce_rename_chains(events);
                    #[cfg(windows)]
                    let cached = {
                        let names: std::collections::HashSet<_> = events.iter().filter_map(|event| match event {
                            Change::Upsert(path) | Change::Rename(_, path) if path.parent() == Some(directory.as_path()) => path.file_name(),
                            _ => None,
                        }).collect();
                        if !recursive && names.len() >= 512 {
                            super::list::watcher_entries(&directory, &names).unwrap_or_default()
                        } else { Default::default() }
                    };
                    let metadata = |#[cfg_attr(not(windows), allow(unused_variables))] path: &Path| {
                        #[cfg(windows)]
                        if path.parent() == Some(directory.as_path()) {
                            return path.file_name().and_then(|name| cached.get(name)).cloned();
                        }
                        None::<fldr_model::file_entry::FileEntry>
                    };
                    let mut redirects = rename_redirects(&events);
                    for (i, event) in events.into_iter().enumerate() {
                        let path = match &event { Change::Upsert(path) | Change::Remove(path) => Some(path),
                            Change::Rename(_, to) => Some(to), Change::Rescan => None };
                        if path.is_some_and(|path| super::scan_policy::is_scan_excluded(path) && crate::vault::live::mount_root(path).is_none()) { continue; }
                        match event {
                            Change::Remove(path) => changes.push(FsChange::Remove(path)),
                            Change::Upsert(path) => {
                                // A sharing violation or inaccessible replacement isn't
                                // proof of deletion. Reconcile ambiguous surviving names
                                // with one listing, as for an unreadable rename target.
                                let entry = match metadata(&path) {
                                    Some(entry) => entry,
                                    None => super::list::entry_for_path(&path).await?,
                                };
                                changes.push(FsChange::Upsert(entry));
                            }
                            Change::Rename(from, to) => {
                                let redirect = redirects.remove(&i);
                                if matches!(redirect, Some(None)) {
                                    changes.push(FsChange::Remove(from));
                                    continue;
                                }
                                let target = redirect.flatten();
                                let final_path = target.as_deref().unwrap_or(&to);
                                if super::scan_policy::is_scan_excluded(final_path)
                                    && crate::vault::live::mount_root(final_path).is_none() { return None; }
                                // A disappeared target without a later matching event is
                                // ambiguous. Refresh the watched scope instead of trusting
                                // a removal inferred from one failed metadata read.
                                let entry = match metadata(final_path) {
                                    Some(entry) => entry,
                                    None => super::list::entry_for_path(final_path).await?,
                                };
                                let entry = if target.is_some() { intermediate_entry(to, &entry) } else { entry };
                                changes.push(FsChange::Rename { from, entry });
                            }
                            Change::Rescan => unreachable!(),
                        }
                    }
                    Some(changes)
                }));
                let Ok(Some(changes)) = changes else {
                    if tx.send(BgResult::FsEvent(directory.clone())).is_err() {
                        break;
                    }
                    continue;
                };
                if !changes.is_empty()
                    && tx
                        .send(BgResult::FsChanges {
                            directory: directory.clone(),
                            changes,
                        })
                        .is_err()
                {
                    break;
                }
            }
        })?;
    Ok(WatcherHandle {
        #[cfg(windows)]
        _native: native,
        #[cfg(not(windows))]
        _watcher: watcher,
        watched_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recreation_after_rename_is_kept_and_repeated_writes_collapse() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let changes = coalesce_rename_chains(vec![
            Change::Upsert(a.clone()), Change::Rename(a.clone(), b.clone()),
            Change::Upsert(a.clone()), Change::Upsert(a.clone()),
        ]);
        assert!(matches!(&changes[..], [Change::Rename(from, to), Change::Upsert(new)] if from == &a && to == &b && new == &a));
    }
    #[test]
    fn burst_renames_keep_original_identity_and_final_metadata_path() {
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let c = PathBuf::from("c");
        let events = coalesce_rename_chains(vec![
            Change::Upsert(a.clone()),
            Change::Rename(a.clone(), b.clone()),
            Change::Upsert(b.clone()),
            Change::Rename(b, c.clone()),
        ]);
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0],Change::Rename(from,to) if from==&a && to==&c));
    }
    #[test]
    fn swap_preserves_order_and_reads_metadata_from_the_final_name() {
        let events = coalesce_rename_chains(vec![
            Change::Rename("a".into(), "park".into()),
            Change::Rename("b".into(), "a".into()),
            Change::Rename("park".into(), "b".into()),
        ]);
        assert_eq!(events.len(), 3);
        assert!(matches!(&events[0], Change::Rename(a, b) if a == Path::new("a") && b == Path::new("park")));
        let redirects = rename_redirects(&events);
        assert_eq!(redirects.get(&0), Some(&Some("b".into())));
        assert_eq!(redirects.len(), 1);
    }

    #[test]
    fn editor_reuse_only_requests_metadata_for_the_surviving_write() {
        let events = coalesce_rename_chains(vec![
            Change::Upsert("tmp".into()), Change::Remove("tmp".into()),
            Change::Upsert("tmp".into()), Change::Rename("tmp".into(), "document".into()),
            Change::Upsert("document".into()), Change::Remove("document".into()),
            Change::Upsert("document".into()), Change::Upsert("document".into()),
        ]);
        assert!(matches!(&events[..], [
            Change::Remove(_), Change::Rename(_, _), Change::Remove(_), Change::Upsert(name)
        ] if name == Path::new("document")));
        assert_eq!(rename_redirects(&events).get(&1), Some(&None));
    }

    #[test]
    fn atomic_save_preserves_replacement_and_discards_removed_backup() {
        let events = coalesce_rename_chains(vec![
            Change::Rename("file".into(), "backup".into()),
            Change::Rename("temp".into(), "file".into()),
            Change::Remove("backup".into()),
        ]);
        assert_eq!(rename_redirects(&events).get(&0), Some(&None));
        assert!(matches!(&events[1], Change::Rename(from, to) if from == Path::new("temp") && to == Path::new("file")));
        let events = coalesce_rename_chains(vec![
            Change::Rename("file".into(), "park".into()),
            Change::Remove("target".into()),
            Change::Rename("park".into(), "target".into()),
        ]);
        assert_eq!(events.len(), 3);
        assert_eq!(rename_redirects(&events).get(&0), Some(&Some("target".into())));
    }

    fn wait_for(rx: &flume::Receiver<BgResult>, predicate: impl Fn(&FsChange) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(BgResult::FsChanges { changes, .. }) if changes.iter().any(&predicate) => return,
                Ok(BgResult::FsEvent(path)) => panic!("Unexpected recovery rescan: {path:?}"),
                _ => {}
            }
        }
        panic!("Expected surgical watcher delta was not received");
    }
    #[test]
    fn create_modify_rename_remove_emit_ready_metadata_without_rescanning() {
        let root = tempfile::tempdir().unwrap();
        let (tx, rx) = flume::unbounded();
        let watcher = watch_path(root.path(), tx).unwrap();
        let a = root.path().join("a.txt");
        let b = root.path().join("b.txt");
        std::fs::write(&a, b"first").unwrap();
        wait_for(
            &rx,
            |change| matches!(change,FsChange::Upsert(entry) if entry.path()==a && entry.size()==Some(5)),
        );
        std::fs::write(&a, b"modified data").unwrap();
        wait_for(
            &rx,
            |change| matches!(change,FsChange::Upsert(entry) if entry.path()==a && entry.size()==Some(13)),
        );
        std::fs::rename(&a, &b).unwrap();
        wait_for(
            &rx,
            |change| matches!(change,FsChange::Rename { from,entry } if from==&a && entry.path()==b),
        );
        std::fs::remove_file(&b).unwrap();
        wait_for(
            &rx,
            |change| matches!(change,FsChange::Remove(path) if path==&b),
        );
        drop(watcher);
    }
}
