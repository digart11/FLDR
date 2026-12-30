//! Resume only the requested root. A new recursive watch is armed before
//! sampling the upper USN fence, so overlap is harmless and gaps are fatal.
use super::*;
use fldr_win_space::ntfs::{user, JournalState};
use rusqlite::OptionalExtension;
use std::collections::HashSet;

fn letter(root: &Path) -> Result<char> {
    ensure!(local(root), "Not a local root");
    Ok(root
        .to_str()
        .and_then(|s| s.chars().next())
        .ok_or_else(|| anyhow::anyhow!("No drive"))?)
}
pub(super) fn sample(root: &Path) -> Option<JournalState> {
    user::checkpoint(letter(root).ok()?).ok()
}
pub(super) fn commit(db: &Connection, root: &Path, at: JournalState) -> Result<()> {
    db.execute(
        "INSERT INTO checkpoint(root,journal,usn) VALUES(?,?,?)
         ON CONFLICT(root) DO UPDATE SET journal=excluded.journal, usn=excluded.usn
         WHERE journal<>excluded.journal OR usn<>excluded.usn",
        params![root.to_str().unwrap(), at.id.to_le_bytes(), at.next_usn],
    )?;
    Ok(())
}

fn reference(d: &Directory) -> Result<u64> {
    ensure!(
        d.identity.1[8..] == [0; 8],
        "Unsupported directory reference"
    );
    Ok(u64::from_le_bytes(d.identity.1[..8].try_into()?))
}

fn changed_alias(page: &[u8], changes: &HashSet<u64>) -> Result<bool> {
    let mut pos = 0;
    while pos < page.len() {
        ensure!(page.len() - pos >= 43, "Short page");
        let file = u64::from_le_bytes(page[pos + 17..pos + 25].try_into()?);
        if changes.contains(&file) {
            return Ok(true);
        }
        pos += 43 + u16::from_le_bytes(page[pos + 41..pos + 43].try_into()?) as usize;
    }
    ensure!(pos == page.len(), "Truncated page");
    Ok(false)
}

// With no resident name pages, walk the index in page order once rather than
// issue one statement for each of hundreds of thousands of directories.
pub(super) fn disk_aliases(
    db: &Connection,
    state: &Shared,
    tree: &Tree,
    content: &HashSet<u64>,
    changed: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let mut owners = HashMap::new();
    for (p, d) in &tree.dirs {
        if d.own.files != 0 && !changed.contains(p) {
            owners.insert(d.id, (p, d.own.files, 0_i64));
        }
    }
    if owners.is_empty() {
        return Ok(());
    }
    let mut sql = db.prepare_cached("SELECT dir,seq,data FROM page ORDER BY dir,seq")?;
    let mut pages = sql.query([])?;
    while let Some(row) = pages.next()? {
        ensure!(!state.cancel.load(Ordering::Relaxed), "Cancelled");
        let id = row.get::<_, i64>(0)?;
        let Some((path, left, seq)) = owners.get_mut(&id) else {
            continue;
        };
        ensure!(row.get::<_, i64>(1)? == *seq, "Missing alias page");
        *seq += 1;
        let bytes = row.get_ref(2)?.as_blob()?;
        let (hit, count) = store::file_references(bytes, |file| content.contains(&file))?;
        *left = left
            .checked_sub(count)
            .ok_or_else(|| anyhow::anyhow!("Extra file records"))?;
        if hit {
            changed.insert(path.to_path_buf());
            ensure!(changed.len() <= MAX_CHANGES, "Replay limit");
        }
    }
    ensure!(
        owners.values().all(|(_, left, _)| *left == 0),
        "Missing alias records"
    );
    Ok(())
}

impl Worker<'_> {
    pub(super) fn reconcile(&mut self, base: Option<&Path>) -> Result<()> {
        let mut failure = None;
        for scope in self.shared.roots() {
            if base.is_some_and(|p| !p.starts_with(&scope.root)) || !scope.needs_recovery() {
                continue;
            }
            if self.shared.cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(watch) = scope.watching.as_ref().filter(|w| !w.gap.load(Ordering::Acquire)) {
                // A rolled-back batch still has continuous coverage. Retry its
                // changed parents only, including events received in the meantime.
                if let Err(e) = self.update(&scope, watch) {
                    self.defer_update(watch, &e);
                    failure = Some(e);
                }
                continue;
            }
            if !safe(&scope.root)
                || identity(&scope.root) != Some(scope.tree.dirs[&scope.root].identity)
            {
                failure = Some(anyhow::anyhow!("Indexed location unavailable or replaced"));
                continue;
            }
            let recovery = match self.resume(&scope) {
                Ok(_) => continue,
                Err(e) if self.shared.cancel.load(Ordering::Acquire) => return Err(e),
                // A larger transaction cannot repair a capacity or SQL failure.
                Err(e) if e.is::<store::DirectoryLimit>() || e.is::<rusqlite::Error>() => Err(e),
                Err(_) => self.build(scope.root.clone()),
            };
            if let Err(err) = recovery {
                self.watches.remove(&scope.root);
                let failed = Arc::new(Pending::default());
                failed.gap.store(true, Ordering::Release);
                *failed.retry.lock().unwrap() = Some(if err.is::<rusqlite::Error>() {
                    Retry::After(Instant::now() + Duration::from_secs(5))
                } else {
                    Retry::Manual
                });
                let mut roots = self.shared.roots();
                if let Some(entry) = roots.iter_mut().find(|r| r.root == scope.root) {
                    *entry = Arc::new(Scope {
                        root: scope.root.clone(),
                        tree: scope.tree.clone(),
                        watching: Some(failed),
                    });
                    self.shared.publish(roots);
                }
                failure = Some(err);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.shared.describe();
        Ok(())
    }

    pub(super) fn alias_parents(
        db: &Connection,
        state: &Shared,
        tree: &Tree,
        content: &HashSet<u64>,
        changed: &mut BTreeSet<PathBuf>,
    ) -> Result<()> {
        if !content.is_empty() {
            if tree.dirs.compact()
                && tree.dirs.len() > 4096
                && db.query_row("SELECT COUNT(*) = 1 FROM roots", [], |r| {
                    r.get::<_, bool>(0)
                })?
            {
                return disk_aliases(db, state, tree, content, changed);
            }
            for (path, d) in &tree.dirs {
                ensure!(!state.cancel.load(Ordering::Relaxed), "Cancelled");
                if d.own.files == 0 || changed.contains(path) {
                    continue;
                }
                let mut matched = false;
                let mut visit = |page: &[u8]| {
                    matched = changed_alias(page, content)?;
                    Ok(!matched)
                };
                if let Some(pages) = &d.pages {
                    for p in pages.iter() {
                        if !visit(p)? {
                            break;
                        }
                    }
                } else {
                    store::checked_pages(db, d, &mut visit)?;
                }
                if matched {
                    changed.insert(path.to_owned());
                }
                ensure!(changed.len() <= MAX_CHANGES, "Replay limit");
            }
        }
        Ok(())
    }
    pub(super) fn resume(&mut self, scope: &Scope) -> Result<usize> {
        let root = &scope.root;
        let (id, start) = self
            .db
            .query_row(
                "SELECT journal,usn FROM checkpoint WHERE root=?",
                [root.to_str().unwrap()],
                |row| Ok((row.get::<_, [u8; 8]>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("No journal checkpoint"))?;
        let (pending, watcher) = self.watch(root)?;
        let mut refs = HashMap::with_capacity(scope.tree.dirs.len());
        for (p, d) in &scope.tree.dirs {
            ensure!(
                refs.insert(reference(d)?, p).is_none(),
                "Ambiguous directory reference"
            );
        }
        let mut removals = BTreeSet::new();
        let mut changed = BTreeSet::new();
        let mut content = HashSet::new();
        let mut count = 0;
        let fence = user::replay(letter(root)?, u64::from_le_bytes(id), start, |r| {
            count += 1;
            if let Some(parent) = refs.get(&r.parent) {
                changed.insert((*parent).to_owned());
                // USN_REASON_FILE_DELETE and USN_REASON_RENAME_OLD_NAME.
                if r.directory && r.reason & (0x200 | 0x1000) != 0 {
                    removals.insert((*parent).to_owned());
                }
            }
            // Security changes may invalidate an entire subtree. Never accept
            // old descendants if a directory no longer grants listing access.
            if r.directory && r.reason & (0x800 | 0x10_0000 | 0x4000) != 0 {
                if let Some(p) = refs.get(&r.file) {
                    changed.insert((*p).to_owned());
                }
            }
            // A write through another hard-link name can have a parent outside
            // this scope. Compare full file references in saved pages once.
            if !r.directory && r.reason & (0x7 | 0x800 | 0x8000 | 0x1_0000) != 0 {
                content.insert(r.file);
            }
            !self.shared.cancel.load(Ordering::Relaxed)
                && count <= 500_000
                && changed.len() <= MAX_CHANGES
                && content.len() <= 100_000
        })?;
        Self::alias_parents(&self.db, self.shared, &scope.tree, &content, &mut changed)?;
        let mut tree = scope.tree.clone();
        let tx = self.db.transaction()?;
        let mut scan = store::Scan::new(&tx, self.shared, root, &mut tree);
        scan.verify = content;
        scan.refresh_parents(&changed, &removals)?;
        ensure!(
            safe(root)
                && identity(root) == Some(scope.tree.dirs[root].identity)
                && !pending.gap.load(Ordering::Acquire)
                && !self.shared.cancel.load(Ordering::Acquire),
            "Journal replay interrupted"
        );
        commit(&tx, root, fence)?;
        tx.commit()?;
        self.watches.insert(root.clone(), watcher);
        let mut roots = self.shared.roots();
        let old = roots.iter_mut().find(|r| &r.root == root).unwrap();
        *old = Arc::new(Scope {
            root: root.clone(),
            tree,
            watching: Some(pending),
        });
        self.shared.publish(roots);
        Ok(changed.len())
    }
}
