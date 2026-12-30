//! Size-column reads never queue behind a recursive statistics scan.
//! The caller is a blocking worker. A batch holds a single committed generation.
use super::*;
use fldr_model::folder_stats::DirectoryStats;
use rusqlite::OptionalExtension;

static WAKE: OnceLock<fn()> = OnceLock::new();

pub fn set_wake(wake: fn()) {
    let _ = WAKE.set(wake);
}

pub(super) fn notify() {
    if let Some(wake) = WAKE.get() {
        wake();
    }
}

fn checked(path: &Path, id: Identity, summary: Summary) -> Option<DirectoryStats> {
    // Direct children share the already checked parent. Opening each child
    // once checks list access and rejects replacement, reparse and offline rows.
    if crate::fs::scan_policy::is_scan_excluded(path) || identity(path)? != id {
        return None;
    }
    Some(DirectoryStats::new(
        path.to_owned(),
        SizeReport {
            bytes: summary.bytes,
            files: summary.files,
            folders: summary.folders,
            skipped: summary.missing,
            done: true,
            ..Default::default()
        },
    ))
}

// While directory identities and name pages are being restored, locate only
// the visible siblings via the unique (root,parent,name) index. These values
// remain explicitly previous until the watcher and USN fence agree.
fn previous(db: &Path, parent: &Path, paths: &[PathBuf]) -> Result<Vec<DirectoryStats>> {
    previous_mode(db, parent, paths, crate::fs::folder_size::rc2_enabled())
}

fn previous_mode(db: &Path, parent: &Path, paths: &[PathBuf], batch: bool) -> Result<Vec<DirectoryStats>> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // A simultaneous WAL recovery can briefly own the first read lock.
    conn.busy_timeout(Duration::from_millis(if batch { 100 } else { 30 }))?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; BEGIN")?;
    if conn.query_row("SELECT paused FROM settings", [], |r| r.get::<_, bool>(0))? {
        return Ok(vec![]);
    }
    let mut result = Vec::new();
    let mut roots = conn.prepare("SELECT path FROM roots LIMIT 16")?;
    let mut find = conn.prepare("SELECT id FROM dir WHERE root=? AND parent=? AND name=?")?;
    let mut row = conn.prepare(
        "SELECT d.serial,d.fid,s.bytes,s.files,s.folders,s.missing
         FROM dir d JOIN subtotal s ON s.dir=d.id WHERE d.root=? AND d.parent=? AND d.name=?",
    )?;
    for root in roots.query_map([], |r| r.get::<_, String>(0))? {
        let name = root?;
        let root = Path::new(&name);
        let mut id = 0i64;
        let child_scope = root.parent() == Some(parent);
        if !child_scope {
            let Ok(rel) = parent.strip_prefix(root) else {
                continue;
            };
            let mut found = true;
            for component in std::iter::once(std::ffi::OsStr::new("")).chain(rel.iter()) {
                let Some(text) = component.to_str() else {
                    return Ok(vec![]);
                };
                let Some(next) = find
                    .query_row(params![name, id, text], |r| r.get::<_, i64>(0))
                    .optional()?
                else {
                    found = false;
                    break;
                };
                id = next;
            }
            if !found {
                continue;
            }
        }
        if batch && !child_scope {
            // Probe only this viewport with the unique (root, parent, name)
            // index. Preserve the order of caller rows independently of SQL.
            for chunk in paths.chunks(fldr_model::folder_stats::MAX_REQUEST_PATHS) {
                let names: Vec<_> = chunk.iter()
                    .filter_map(|p| p.file_name()?.to_str())
                    .collect();
                if names.is_empty() { continue; }
                let placeholders = vec!["?"; names.len()].join(",");
                let mut stmt = conn.prepare(&format!(
                    "SELECT d.name,d.serial,d.fid,s.bytes,s.files,s.folders,s.missing
                     FROM dir d JOIN subtotal s ON s.dir=d.id
                     WHERE d.root=? AND d.parent=? AND d.name IN ({placeholders})"
                ))?;
                stmt.raw_bind_parameter(1, &name)?;
                stmt.raw_bind_parameter(2, id)?;
                for (i, child) in names.iter().enumerate() {
                    stmt.raw_bind_parameter(i + 3, child)?;
                }
                let mut rows = stmt.raw_query();
                let mut saved = HashMap::with_capacity(names.len());
                while let Some(r) = rows.next()? {
                    let child: String = r.get(0)?;
                    let identity: Identity = (u64::from_le_bytes(r.get(1)?), r.get(2)?);
                    let summary = Summary {
                        bytes: r.get(3)?, files: r.get(4)?, folders: r.get(5)?,
                        missing: r.get(6)?, excluded: 0,
                    };
                    saved.insert(child, (identity, summary));
                }
                for p in chunk {
                    let Some(child) = p.file_name().and_then(|n| n.to_str()) else { continue };
                    if let Some(&(identity, summary)) = saved.get(child) {
                        result.extend(checked(p, identity, summary));
                    }
                }
            }
            continue;
        }
        for p in paths {
            if child_scope && p != root {
                continue;
            }
            let Some(text) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some((identity, summary)) = row
                .query_row(
                    params![name, id, if child_scope { "" } else { text }],
                    |r| {
                        Ok((
                            (u64::from_le_bytes(r.get(0)?), r.get(1)?),
                            Summary {
                                bytes: r.get(2)?,
                                files: r.get(3)?,
                                folders: r.get(4)?,
                                missing: r.get(5)?,
                                excluded: 0,
                            },
                        ))
                    },
                )
                .optional()?
            {
                result.extend(checked(p, identity, summary));
            }
        }
    }
    Ok(result)
}

fn live(scope: &Scope, paths: &[PathBuf], out: &mut Vec<DirectoryStats>) {
    let Some(watch) = scope.watching.as_ref() else {
        return;
    };
    if watch.gap.load(Ordering::Acquire) { return; }
    let start = out.len();
    let epoch = watch.epoch.load(Ordering::Acquire);
    for p in paths {
        let Some(dir) = scope.tree.dirs.get(p) else {
            continue;
        };
        // Watcher traffic does not imply loss of permission or coverage.
        // Preserve the checked snapshot until the changed branch commits.
        if let Some(mut row) = checked(p, dir.identity, dir.summary) {
            row.catalog_pending = !watch.clean_for(p);
            out.push(row);
        }
    }
    if epoch != watch.epoch.load(Ordering::Acquire) {
        for row in &mut out[start..] {
            row.catalog_pending |= !watch.clean_for(&row.path);
        }
    }
    if watch.gap.load(Ordering::Acquire) {
        out.truncate(start);
    }
}

/// Return live totals only for matching, readable immediate children. The
/// temporary callback is never a source for sorting or manual calculations.
pub fn visible_totals(
    directory: &Path,
    visible: &[PathBuf],
    interim: impl FnOnce(Vec<DirectoryStats>),
) -> (u64, Vec<DirectoryStats>) {
    if crate::fs::folder_size::rc2_enabled() && GLOBAL.get().is_none() {
        // The first laid-out viewport may beat the settings-cache loader.
        // restore only uses an existing database and shares the same OnceLock.
        restore();
    }
    let Some(state) = GLOBAL.get() else {
        return (0, vec![]);
    };
    let parent = key(directory);
    if state.paused.load(Ordering::Acquire) || !safe(&parent) {
        return (revision(), vec![]);
    }
    let paths: Vec<_> = visible
        .iter()
        .map(|p| key(p))
        .filter(|p| p.parent() == Some(&parent))
        .collect();
    let covers = |s: &Scope| parent.starts_with(&s.root) || paths.contains(&s.root);
    let booting = revision() == 0;
    if booting
        || state
            .roots()
            .iter()
            .any(|s| covers(s) && s.needs_recovery())
    {
        let before = revision();
        if let Ok(rows) = previous(&state.db, &parent, &paths) {
            // If the writer won the race with opening SQLite, use the new
            // generation below. A first restore can still supply checked hints.
            let valid = !crate::fs::folder_size::rc2_enabled()
                || !state.paused.load(Ordering::Acquire)
                    && (before == revision() || before == 0 && state.roots().iter().any(|s| covers(s)));
            if valid && !rows.is_empty() {
                interim(rows)
            }
        }
        let (done, reply) = flume::bounded(1);
        if state
            .tx
            .try_send(Work::Viewport(parent.clone(), paths.clone(), done))
            .is_ok()
        {
            let _ = reply.recv_timeout(Duration::from_secs(8));
        }
    }
    let generation = revision();
    let mut rows = vec![];
    if !state.paused.load(Ordering::Acquire) {
        for scope in state.roots().into_iter().filter(|s| covers(s)) {
            live(&scope, &paths, &mut rows);
        }
    }
    (generation, rows)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{after_bootstrap, fixture, test_owner};
    use super::*;
    use std::fs;

    #[test]
    fn validate_siblings_without_enumerating_partial_tree_or_trusting_dev1_zeros() {
        let temp = tempfile::tempdir().unwrap();
        let root = fixture(temp.path());
        let (s, _rx) = test_owner(temp.path());
        let (db, _lease) = store::open(&s.db).unwrap();
        let mut writer = Worker {
            shared: &s,
            db,
            watches: HashMap::new(),
        };
        writer.build(root.clone()).unwrap();
        after_bootstrap(&mut writer);
        let paths = [root.join("A"), root.join("B")];
        let saved = previous(&s.db, &root, &paths).unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!((saved[0].report.bytes, saved[1].report.bytes), (8, 0));
        for batch in [false, true] {
            let requested = [paths[1].clone(), root.join("missing"), paths[0].clone()];
            let hits = previous_mode(&s.db, &root, &requested, batch).unwrap();
            assert_eq!(hits.len(), 2);
            assert_eq!((&hits[0].path, hits[0].report.bytes), (&paths[1], 0));
            assert_eq!((&hits[1].path, hits[1].report.bytes), (&paths[0], 8));
            // A separate indexed child scope has its own empty root name.
            let child = previous_mode(&s.db, &key(temp.path()), std::slice::from_ref(&root), batch).unwrap();
            assert_eq!(child.len(), 1);
            assert_eq!(child[0].report.bytes, 8);
        }
        let current = s.roots()[0].clone();
        let mut tree = current.tree.clone();
        tree.dirs.get_mut(&root).unwrap().summary.missing = 1;
        tree.dirs.get_mut(&paths[0]).unwrap().summary.missing = 1;
        let watch = Arc::new(Pending::default());
        let scope = Scope {
            root: root.clone(),
            tree,
            watching: Some(watch.clone()),
        };
        let mut rows = Vec::new();
        live(&scope, &paths, &mut rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, fldr_model::folder_stats::State::Partial);
        assert_eq!(rows[1].state, fldr_model::folder_stats::State::Completed);
        watch.record(vec![Change::Upsert(paths[0].join("b.txt"))], &s.db);
        rows.clear();
        live(&scope, &paths, &mut rows);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].catalog_pending);
        assert!(!rows[1].catalog_pending);
        assert_eq!(rows[1].path, paths[1]);
        watch.gap.store(true, Ordering::Release);
        rows.clear();
        live(&scope, &paths, &mut rows);
        assert!(rows.is_empty());
        fs::rename(&paths[1], root.join("oldB")).unwrap();
        fs::create_dir(&paths[1]).unwrap();
        assert_eq!(previous(&s.db, &root, &paths).unwrap().len(), 1);
        assert_eq!(previous_mode(&s.db, &root, &paths, true).unwrap().len(), 1);
        writer.db.execute("DELETE FROM subtotal", []).unwrap();
        assert!(previous_mode(&s.db, &root, &paths, true).unwrap().is_empty());
        assert!(previous(&s.db, &root, &paths).unwrap().is_empty());
    }
}
