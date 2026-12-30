//! Standard-user NTFS pilot. Only the active automatic viewport on a local
//! SSD may enter here. No volume reads, durable state or permanent workers.
use super::{error, skip_requested, Entries, EntryInfo, Reuse, SizeReport, Visit};
use crate::fs::scan_policy::{children_inherit_statistics_policy, is_statistics_excluded};
use fldr_model::folder_stats::DirectoryStats;
use fldr_win_space::storage::{local_statistics_ntfs, BackgroundStatisticsPriority};
use rayon::prelude::*;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    // One buffer per short-lived worker. Do not hold a borrow across a fork.
    static PAGE: RefCell<Option<Vec<u64>>> = const { RefCell::new(None) };
    static PULSE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

fn merge(mut a: SizeReport, b: SizeReport) -> SizeReport {
    a.bytes = a.bytes.saturating_add(b.bytes);
    a.files = a.files.saturating_add(b.files);
    a.folders = a.folders.saturating_add(b.folders);
    a.errors = a.errors.saturating_add(b.errors);
    a.skipped = a.skipped.saturating_add(b.skipped);
    a.cancelled |= b.cancelled;
    a.first_error = a.first_error.or(b.first_error);
    a
}

// A checked parent can pass the path policy down only when no configured
// exclusion lies below it. Still check each new component for the vault and
// private mount namespaces. Unusual names take the full checked path.
fn excluded(child: &Path, inherited: bool) -> bool {
    if inherited
        && child.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            !n.starts_with('.') && !n.eq_ignore_ascii_case(crate::vault::live::NAMESPACE)
        })
    {
        return false;
    }
    is_statistics_excluded(child)
}

// The watched cache serves nearby navigation and reuse after a mutation.
// Deep per-file metadata and long-lived summaries belong to the catalog.
// Avoid an identity IO and a B-tree insertion under the shared mutex for
// every leaf in a wide directory, which would evict the more valuable rows.
fn retain(depth: usize, report: &SizeReport) -> bool {
    depth <= 1 || (depth <= 3 && (report.folders >= 8 || report.files >= 128))
}

struct Batch<'a> {
    rc2: bool,
    cancel: &'a AtomicBool,
    reuse: &'a Reuse,
    ready: &'a (dyn Fn(DirectoryStats) + Sync),
    publish: &'a (dyn Fn(SizeReport) + Sync),
    progress: std::sync::Mutex<(std::time::Instant, SizeReport)>,
}

impl Batch<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    // The coordinator buffers rows until a progress message wakes the pane.
    // Only top-level completions add to this subtotal. Keep the watchdog
    // alive on a single long traversal without counting nested rows twice.
    fn notify(&self, root: Option<&SizeReport>) {
        let mut state = if root.is_some() {
            self.progress.lock().unwrap()
        } else {
            let Ok(state) = self.progress.try_lock() else {
                return;
            };
            if state.0.elapsed() < std::time::Duration::from_millis(150) {
                return;
            }
            state
        };
        if let Some(row) = root {
            state.1 = merge(std::mem::take(&mut state.1), row.clone());
        }
        state.0 = std::time::Instant::now();
        (self.publish)(state.1.clone());
    }

    fn children(
        &self,
        paths: &[PathBuf],
        depth: usize,
        base: &Path,
        inherited: bool,
    ) -> SizeReport {
        let scan = |path: &PathBuf| self.directory(path, depth, base, inherited);
        // Split the broad upper layers only. Limit queued paths and preserve
        // depth-first memory use for arbitrarily deep, skinny branches.
        if depth <= (if self.rc2 { 6 } else { 4 }) && paths.len() > 1 {
            paths
                .par_iter()
                .map(scan)
                .reduce(SizeReport::default, merge)
        } else {
            paths.iter().map(scan).fold(SizeReport::default(), merge)
        }
    }

    fn directory(&self, path: &Path, depth: usize, base: &Path, inherited: bool) -> SizeReport {
        let mut out = SizeReport::default();
        if self.cancelled() {
            out.cancelled = true;
            return out;
        }
        let cached = if !self.rc2 || depth <= 3 {
            self.reuse.index.lock().unwrap().lookup(path, true)
        } else {
            None
        };
        if let Some(saved) = cached.or_else(|| {
            (depth == 0)
                .then(|| crate::search::native::folder_size(path, true))
                .flatten()
        }) {
            out = saved;
        } else if depth >= 256 {
            out.skipped = 1;
        } else {
            match Entries::open(path) {
                Err(e) => error(&mut out, path, &e),
                Ok(mut entries) => {
                    let fold = inherited || children_inherit_statistics_policy(path);
                    let pass_policy = self.rc2 && fold;
                    let mut dirs = Vec::new();
                    while !self.cancelled() {
                        if !self.rc2 {
                            self.notify(None);
                        } else {
                            // Avoid taking the shared progress lock for every
                            // decoded entry. Root completions always wake the UI.
                            PULSE.with(|last| {
                                if last.get().is_none_or(|t| {
                                    t.elapsed() >= std::time::Duration::from_millis(50)
                                }) {
                                    last.set(Some(std::time::Instant::now()));
                                    self.notify(None);
                                }
                            });
                        }
                        let next = PAGE.with(|page| entries.visit(&mut page.borrow_mut(), fold));
                        match next {
                            None => break,
                            Some(Err(e)) => {
                                error(&mut out, path, &e);
                                break;
                            }
                            Some(Ok(Visit::Files(n, bytes))) => {
                                out.files += n;
                                out.bytes = out.bytes.saturating_add(bytes);
                            }
                            Some(Ok(Visit::Path(child, meta))) => {
                                if excluded(&child, pass_policy) {
                                    out.skipped += 1;
                                    continue;
                                }
                                let info = match meta {
                                    Some(info) => info,
                                    None => match std::fs::symlink_metadata(&child) {
                                        Ok(m) => EntryInfo::from_metadata(&m),
                                        Err(e) => {
                                            error(&mut out, &child, &e);
                                            continue;
                                        }
                                    },
                                };
                                if info.skip {
                                    out.skipped += 1;
                                } else if info.file {
                                    out.files += 1;
                                    out.bytes = out.bytes.saturating_add(info.size);
                                } else if info.dir {
                                    out.folders += 1;
                                    dirs.push(child);
                                    if dirs.len() == 64 {
                                        out = merge(
                                            out,
                                            self.children(&dirs, depth + 1, base, pass_policy),
                                        );
                                        dirs.clear();
                                    }
                                } else {
                                    out.skipped += 1;
                                }
                            }
                        }
                    }
                    if !dirs.is_empty() && !self.cancelled() {
                        out = merge(out, self.children(&dirs, depth + 1, base, pass_policy));
                    }
                    if !self.cancelled()
                        && !out.cancelled
                        && out.errors == 0
                        && out.skipped == 0
                        && (!self.rc2 || retain(depth, &out))
                    {
                        if let Entries::Native { cursor, .. } = &entries {
                            self.reuse
                                .index
                                .lock()
                                .unwrap()
                                .record(path, cursor, &out, true);
                        }
                    }
                }
            }
        }
        out.cancelled |= self.cancelled();
        out.done = true;
        if depth <= 1 {
            let target = if depth == 0 {
                base.to_owned()
            } else {
                base.join(path.file_name().unwrap())
            };
            (self.ready)(DirectoryStats::new(target, out.clone()));
            if depth == 0 {
                self.notify(Some(&out));
            }
        }
        out
    }
}

fn worker_count(parallelism: usize, rc2: bool, eco_background: bool) -> usize {
    let normal = if rc2 {
        parallelism.saturating_sub(2).clamp(1, 6)
    } else {
        parallelism.clamp(1, 4)
    };
    if eco_background { normal.min(2) } else { normal }
}

#[test]
fn background_budget_only_caps_parallelism_on_inactive_eco_requests() {
    assert_eq!(worker_count(16, true, false), 6);
    assert_eq!(worker_count(16, true, true), 2);
    assert_eq!(worker_count(16, false, true), 2);
    assert_eq!(worker_count(16, false, false), 4);
    assert_eq!(worker_count(2, true, true), 1);
}

/// Reject unsupported or overlapping roots before publishing anything.
/// Every opened directory still passes the original cursor and access checks.
pub(super) fn run(
    groups: &[Vec<PathBuf>],
    cancel: &AtomicBool,
    reuse: &Reuse,
    ready: &(impl Fn(DirectoryStats) + Sync),
    publish: &(impl Fn(SizeReport) + Sync),
) -> Option<SizeReport> {
    run_mode(groups, cancel, reuse, ready, publish, super::rc2_enabled())
}

fn run_mode(
    groups: &[Vec<PathBuf>],
    cancel: &AtomicBool,
    reuse: &Reuse,
    ready: &(impl Fn(DirectoryStats) + Sync),
    publish: &(impl Fn(SizeReport) + Sync),
    rc2: bool,
) -> Option<SizeReport> {
    let mut roots: Vec<(PathBuf, &Path)> = Vec::new();
    let mut failures = Vec::new();
    for group in groups {
        if cancel.load(Ordering::Relaxed) || group.len() != 1 {
            return None;
        }
        let original = &group[0];
        if original.parent().is_none() || is_statistics_excluded(original) {
            return None;
        }
        // Access denial or a disappearing root should not force an unrelated
        // sibling group through the serial fallback. Queue the failure until
        // admission succeeds, so a fallback never gets a duplicate callback.
        let path = match std::fs::symlink_metadata(original) {
            Ok(meta) if skip_requested(original, &meta) || !meta.is_dir() => return None,
            Ok(_) => std::fs::canonicalize(original),
            Err(e) => Err(e),
        };
        let path = match path {
            Ok(path) => path,
            Err(e) if rc2 => {
                let mut failed = SizeReport {
                    done: true,
                    ..Default::default()
                };
                error(&mut failed, original, &e);
                failures.push((original, failed));
                continue;
            }
            Err(_) => return None,
        };
        if path.parent().is_none()
            || !local_statistics_ntfs(&path)
            || is_statistics_excluded(&path)
            || roots
                .iter()
                .any(|(p, _)| path.starts_with(p) || p.starts_with(&path))
        {
            return None;
        }
        roots.push((path, original));
    }
    if roots.is_empty() && failures.is_empty() {
        return None;
    }
    let batch = Batch {
        rc2,
        cancel,
        reuse,
        ready,
        publish,
        progress: std::sync::Mutex::new((std::time::Instant::now(), SizeReport::default())),
    };
    let parallelism = std::thread::available_parallelism().ok()?.get();
    // The same queue visits every root under either budget.
    let workers = worker_count(parallelism, rc2, reuse.eco_background);
    // Take visible roots in the coordinator's sampled order. As the queue
    // drains, idle workers steal batches inside the remaining large trees.
    let queue = std::sync::Mutex::new(roots.into_iter());
    let mut report = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .stack_size(8 << 20)
        .build_scoped(
            |thread| {
                let _priority = (!rc2 || reuse.eco_background).then(BackgroundStatisticsPriority::enter);
                thread.run()
            },
            |pool| {
                let mut rejected = SizeReport::default();
                for (base, failed) in failures {
                    if batch.cancelled() {
                        break;
                    }
                    ready(DirectoryStats::new(base.clone(), failed.clone()));
                    batch.notify(Some(&failed));
                    rejected = merge(rejected, failed);
                }
                let reports = pool.broadcast(|_| {
                    let mut result = SizeReport::default();
                    while !batch.cancelled() {
                        let Some((path, base)) = queue.lock().unwrap().next() else {
                            break;
                        };
                        result = merge(result, batch.directory(&path, 0, base, false));
                    }
                    result
                });
                reports.into_iter().fold(rejected, merge)
            },
        )
        .ok()?;
    report.cancelled |= batch.cancelled();
    report.done = true;
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    fn compare(paths: Vec<PathBuf>, fast: bool) -> SizeReport {
        let cancel = AtomicBool::new(false);
        let reuse = crate::fs::statistics::test_index(&paths);
        let t = std::time::Instant::now();
        let finished = Mutex::new(Vec::new());
        let emit = |entry: DirectoryStats| {
            if paths.contains(&entry.path) {
                finished.lock().unwrap().push(t.elapsed().as_millis());
            }
        };
        let result = if fast {
            let groups = paths.iter().map(|p| vec![p.clone()]).collect::<Vec<_>>();
            run(&groups, &cancel, &reuse, &emit, &|_| {}).expect("eligible local NTFS")
        } else {
            super::super::calculate_automatic(paths.clone(), &cancel, 2, Some(&reuse), |_| {}, emit)
        };
        let times = finished.into_inner().unwrap();
        assert_eq!(times.len(), paths.len());
        eprintln!("parallel={fast} elapsed_ms={} completions={times:?} bytes={} files={} dirs={} skipped={} errors={}",
          t.elapsed().as_millis(),result.bytes,result.files,result.folders,result.skipped,result.errors);
        result
    }

    #[test]
    fn rc2_isolates_missing_roots_and_rejects_overlaps_before_publication() {
        use fldr_model::folder_stats::State;
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let missing = tmp.path().join("missing");
        let root = tmp.path().join("present");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("file"), b"bytes").unwrap();
        let groups = vec![vec![missing.clone()], vec![root.clone()]];
        let reuse = crate::fs::statistics::test_index(std::slice::from_ref(&root));
        let cancel = AtomicBool::new(false);
        let mut overlap = groups.clone();
        overlap.push(vec![root.clone()]);
        assert!(run_mode(
            &overlap,
            &cancel,
            &reuse,
            &|_| panic!("premature row"),
            &|_| panic!("premature progress"),
            true
        )
        .is_none());

        let rows = Mutex::new(Vec::new());
        let result = run_mode(
            &groups,
            &cancel,
            &reuse,
            &|row| rows.lock().unwrap().push((row.path, row.state)),
            &|_| {},
            true,
        )
        .unwrap();
        assert_eq!((result.errors, result.files, result.bytes), (1, 1, 5));
        assert_eq!(
            rows.into_inner().unwrap(),
            [(missing, State::Failed), (root, State::Completed)]
        );
    }

    #[test]
    fn rc2_keeps_nested_vault_and_mount_exclusions_and_counts_each_hard_link() {
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let root = tmp.path().to_owned();
        let deep = root.join("one/two/three");
        fs::create_dir_all(&deep).unwrap();
        for name in [".ATLAS-Vault-sample", "Atlas-Private-Mounts"] {
            let hidden = deep.join(name);
            fs::create_dir(&hidden).unwrap();
            fs::write(hidden.join("omitted"), [1; 36]).unwrap();
        }
        fs::write(deep.join(".regular"), b"123").unwrap();
        fs::hard_link(deep.join(".regular"), root.join("alias")).unwrap();
        let reuse = crate::fs::statistics::test_index(std::slice::from_ref(&root));
        let scan = |mode| {
            run_mode(
                &[vec![root.clone()]],
                &AtomicBool::new(false),
                &reuse,
                &|_| {},
                &|_| {},
                mode,
            )
            .unwrap()
        };
        let previous = scan(false);
        let candidate = scan(true);
        assert_eq!(candidate, previous);
        assert_eq!(
            (
                candidate.files,
                candidate.bytes,
                candidate.folders,
                candidate.skipped
            ),
            (2, 6, 3, 2)
        );
        assert!(reuse.index.lock().unwrap().lookup(&root, true).is_none());
    }

    #[test]
    fn rc2_retains_shallow_totals_without_indexing_every_leaf() {
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let root = tmp.path().to_owned();
        let child = root.join("child");
        let leaf = child.join("leaf");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("data"), b"test").unwrap();
        let reuse = crate::fs::statistics::test_index(std::slice::from_ref(&root));
        let report = run_mode(
            &[vec![root.clone()]],
            &AtomicBool::new(false),
            &reuse,
            &|_| {},
            &|_| {},
            true,
        )
        .unwrap();
        assert_eq!((report.files, report.bytes, report.folders), (1, 4, 2));
        let mut index = reuse.index.lock().unwrap();
        assert_eq!(index.lookup(&root, true).unwrap().bytes, 4);
        assert_eq!(index.lookup(&child, true).unwrap().bytes, 4);
        assert!(index.lookup(&leaf, true).is_none());
    }

    #[test]
    fn rc2_cancellation_does_not_cache_an_unfinished_parent() {
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let root = tmp.path().to_owned();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        let cancel = AtomicBool::new(false);
        let reuse = crate::fs::statistics::test_index(std::slice::from_ref(&root));
        let report = run_mode(
            &[vec![root.clone()]],
            &cancel,
            &reuse,
            &|row| {
                if row.path == child {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &|_| {},
            true,
        )
        .unwrap();
        assert!(report.done && report.cancelled);
        assert!(reuse.index.lock().unwrap().lookup(&root, true).is_none());
    }

    #[test]
    fn wakes_after_each_visible_root_before_final_completion() {
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let paths = [tmp.path().join("A"), tmp.path().join("B")];
        for path in &paths {
            fs::create_dir_all(path.join("nested")).unwrap();
            fs::write(path.join("nested/file"), b"123").unwrap();
        }
        let reuse = crate::fs::statistics::test_index(&paths);
        let groups = paths.iter().map(|p| vec![p.clone()]).collect::<Vec<_>>();
        let ready = std::sync::atomic::AtomicUsize::new(0);
        let wakes = Mutex::new(Vec::new());
        let result = run(
            &groups,
            &AtomicBool::new(false),
            &reuse,
            &|row| {
                if paths.contains(&row.path) {
                    ready.fetch_add(1, Ordering::SeqCst);
                }
            },
            &|report| {
                assert!(!report.done);
                if report.files > 0 {
                    assert!(ready.load(Ordering::SeqCst) >= report.files as usize);
                    wakes.lock().unwrap().push(report.bytes);
                }
            },
        )
        .unwrap();
        let mut totals = wakes.into_inner().unwrap();
        totals.dedup();
        assert_eq!(totals, [3, 6]);
        assert!(result.done);
        assert_eq!(result.bytes, 6);
    }

    #[test]
    fn handles_links_empty_and_split_boundaries() {
        let tmp = tempfile::tempdir().unwrap();
        if !local_statistics_ntfs(tmp.path()) {
            return;
        }
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        for i in 0..137 {
            let p = a.join(format!("d{i}"));
            fs::create_dir(&p).unwrap();
            fs::write(p.join("data"), b"123").unwrap();
        }
        fs::hard_link(a.join("d1/data"), b.join("alias")).unwrap();
        let f = fs::File::create(b.join("large")).unwrap();
        f.set_len(1024 * 1024 + 5).unwrap();
        drop(f);
        let paths = vec![a, b];
        let expected = compare(paths.clone(), false);
        assert_eq!(expected.bytes, 138 * 3 + 1024 * 1024 + 5);
        assert_eq!(expected, compare(paths, true));
    }

    #[test]
    fn cancellation_and_overlap_decline_without_emission() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().to_owned();
        let reuse = crate::fs::statistics::test_index(&[p.clone()]);
        for (flag, groups) in [
            (true, vec![vec![p.clone()]]),
            (false, vec![vec![p.clone()], vec![p]]),
        ] {
            assert!(run(
                &groups,
                &AtomicBool::new(flag),
                &reuse,
                &|_| panic!("early row"),
                &|_| panic!("prior to admission")
            )
            .is_none());
        }
    }

    #[test]
    #[ignore = "only on a selected disposable fixture or public system directories"]
    fn measure_selected() {
        let paths = std::env::split_paths(&std::env::var_os("FLDR_BENCH_DIRS").unwrap())
            .collect::<Vec<_>>();
        let fast = std::env::var_os("FLDR_BENCH_PARALLEL").is_some();
        compare(paths, fast);
    }
}
