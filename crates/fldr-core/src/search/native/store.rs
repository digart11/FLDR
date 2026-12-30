//! SQLite is the sole durable catalog. A file page belongs to one directory.
//! The index key is a directory identity and a name, never just a file ID.
use super::*;
use std::io::ErrorKind;

#[derive(Debug)]
pub(super) struct DirectoryLimit;
impl std::fmt::Display for DirectoryLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Directory limit ({MAX_DIRECTORIES} per root)")
    }
}
impl std::error::Error for DirectoryLimit {}

const PAGE: usize = 256 * 1024;
const DIRECTORY: u32 = 0x10;

pub(super) fn open(path: &Path) -> Result<(Connection, std::fs::File)> {
    let folder = path.parent().unwrap();
    std::fs::create_dir_all(folder)?;
    ensure!(safe(folder), "Unsafe local index directory");
    let lease = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    fs2::FileExt::try_lock_exclusive(&lease)
        .map_err(|_| anyhow::anyhow!("Another instance has the index open"))?;
    ensure!(!path.exists() || safe(path), "Invalid index location");
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_millis(750))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
        PRAGMA cache_size=-16384; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
        CREATE TABLE IF NOT EXISTS settings(paused INTEGER NOT NULL);
        INSERT INTO settings SELECT 0 WHERE NOT EXISTS(SELECT 1 FROM settings);
        CREATE TABLE IF NOT EXISTS roots(path TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS dir(
          id INTEGER PRIMARY KEY AUTOINCREMENT, root TEXT NOT NULL REFERENCES roots(path) ON DELETE CASCADE,
          parent INTEGER NOT NULL, name TEXT NOT NULL, serial BLOB NOT NULL, fid BLOB NOT NULL,
          hidden INTEGER NOT NULL, partial INTEGER NOT NULL DEFAULT 1,
          rules INTEGER DEFAULT 0, files INTEGER DEFAULT 0, logical INTEGER DEFAULT 0,
          UNIQUE(root,parent,name));
        CREATE INDEX IF NOT EXISTS by_parent ON dir(parent);
        CREATE TABLE IF NOT EXISTS subtotal(
          dir INTEGER PRIMARY KEY REFERENCES dir(id) ON DELETE CASCADE,
          bytes INTEGER NOT NULL, files INTEGER NOT NULL, folders INTEGER NOT NULL,
          missing INTEGER NOT NULL, excluded INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS checkpoint(
          root TEXT PRIMARY KEY REFERENCES roots(path) ON DELETE CASCADE,
          journal BLOB NOT NULL, usn INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS page(
          dir INTEGER REFERENCES dir(id) ON DELETE CASCADE,seq INTEGER,data BLOB NOT NULL,
          PRIMARY KEY(dir,seq)) WITHOUT ROWID;")?;
    Ok((db, lease))
}

pub(super) fn remove(db: &Connection, root: &Path) -> Result<()> {
    db.execute("DELETE FROM roots WHERE path=?", [root.to_str().unwrap()])?;
    Ok(())
}

fn component(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['\\', '/', ':', '\0'])
}
fn budget(shared: &Shared, root: &Path) -> usize {
    if crate::fs::folder_size::rc2_enabled() {
        return 0;
    }
    shared
        .roots()
        .iter()
        .filter(|s| s.root != root)
        .fold(HOT_BYTES, |left, s| left.saturating_sub(s.tree.memory))
}

pub(super) fn restore(db: &Connection) -> Result<Vec<Arc<Scope>>> {
    restore_inner(
        db,
        crate::fs::folder_size::pilot_enabled(),
        crate::fs::folder_size::rc2_enabled(),
    )
}

#[cfg(test)]
pub(super) fn restore_mode(db: &Connection, bulk: bool) -> Result<Vec<Arc<Scope>>> {
    restore_inner(db, bulk, false)
}

pub(super) fn restore_inner(db: &Connection, bulk: bool, compact: bool) -> Result<Vec<Arc<Scope>>> {
    let mut scopes: Vec<Arc<Scope>> = vec![];
    let mut remaining = HOT_BYTES;
    let mut roots = db.prepare("SELECT path FROM roots LIMIT 17")?;
    // The rowid is parent-first even when a later refresh interleaves roots.
    // Stream both tables once. A per-root ORDER BY via (root,parent,name)
    // otherwise sorts full directory records into a temporary file.
    let mut by_name = HashMap::new();
    let mut loading = Vec::new();
    for row in roots.query_map([], |row| row.get::<_, String>(0))? {
        let name = row?;
        let root = PathBuf::from(&name);
        ensure!(
            loading.len() < MAX_ROOTS && root == key(&root) && local(&root),
            "Bad scope"
        );
        by_name.insert(name, loading.len());
        let tree = Tree {
            dirs: directories::Directories::new(compact),
            memory: 0,
        };
        loading.push((root, tree, HashMap::<i64, Arc<Path>>::new()));
    }
    let ordered = bulk || compact;
    let mut dirs = db.prepare(
        "SELECT d.id,parent,name,serial,fid,hidden,partial,rules,d.files,logical,
                s.bytes,s.files,s.folders,s.missing,s.excluded,d.root
         FROM dir d NOT INDEXED LEFT JOIN subtotal s ON s.dir=d.id ORDER BY d.id",
    )?;
    let mut source = if ordered {
        Some(db.prepare("SELECT dir,seq,data FROM page ORDER BY dir,seq")?)
    } else {
        None
    };
    let mut stream = source.as_mut().map(|stmt| stmt.query([])).transpose()?;
    let mut advance = || -> Result<Option<(i64, i64, Vec<u8>)>> {
        let Some(rows) = &mut stream else {
            return Ok(None);
        };
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let data = row.get_ref(2)?.as_blob()?;
        ensure!(data.len() <= PAGE + 2048, "Oversized page");
        Ok(Some((row.get(0)?, row.get(1)?, data.to_vec())))
    };
    let mut next = advance()?;
    let mut cursor = dirs.query([])?;
    while let Some(row) = cursor.next()? {
        let slot = by_name
            .get(row.get_ref(15)?.as_str()?)
            .ok_or_else(|| anyhow::anyhow!("Unknown directory scope"))?;
        let (root, tree, paths) = &mut loading[*slot];
        let id: i64 = row.get(0)?;
        let parent: i64 = row.get(1)?;
        let name: String = row.get(2)?;
        let path = if parent == 0 {
            ensure!(paths.is_empty() && name.is_empty(), "Invalid root");
            root.clone()
        } else {
            ensure!(component(&name), "Invalid directory name");
            let p: &Arc<Path> = paths
                .get(&parent)
                .ok_or_else(|| anyhow::anyhow!("Missing parent"))?;
            p.join(name)
        };
        ensure!(paths.len() < MAX_DIRECTORIES, DirectoryLimit);
        ensure!(path.components().count() <= 260, "Directory depth limit");
        let serial: [u8; 8] = row.get(3)?;
        let identity = (u64::from_le_bytes(serial), row.get(4)?);
        let mut dir = Directory {
            id,
            parent,
            identity,
            name_mask: u64::MAX,
            hidden: row.get(5)?,
            partial: row.get(6)?,
            ignore_rules: row.get(7)?,
            // Dev.1 databases have no totals or cursor. Rebuild only on use.
            summary: if let Some(bytes) = row.get::<_, Option<u64>>(10)? {
                Summary {
                    bytes,
                    files: row.get(11)?,
                    folders: row.get(12)?,
                    missing: row.get(13)?,
                    excluded: row.get(14)?,
                }
            } else {
                Summary {
                    missing: 1,
                    ..Default::default()
                }
            },
            own: LocalTotals {
                files: row.get(8)?,
                bytes: row.get(9)?,
            },
            pages: None,
        };
        // Empty directories have no name pages. Do not issue a SQLite
        // statement per empty Windows component while restoring totals.
        if dir.own.files == 0 {
            dir.name_mask = 0;
            if !compact {
                dir.pages = Some(Arc::new(Vec::new()));
            }
        } else if remaining > 0 {
            let mut pages = vec![];
            let mut memory = 0;
            let mut too_large = false;
            let mut files = 0;
            let mut name_mask = 0;
            let mut visit = |page: std::borrow::Cow<'_, [u8]>| -> Result<bool> {
                memory += page.len();
                if !compact && memory > remaining {
                    too_large = true;
                    return Ok(false);
                }
                records(&page, 0, |_, bits, _, _| {
                    name_mask |= bits;
                    files += 1;
                    Ok(true)
                })?;
                if !compact {
                    pages.push(page.into_owned());
                }
                Ok(true)
            };
            if ordered {
                let mut seq = 0_i64;
                let mut visiting = true;
                while let Some((owner, _, _)) = &next {
                    ensure!(*owner >= id, "Orphan page");
                    if *owner != id {
                        break;
                    }
                    let (_, index, data) = next.take().unwrap();
                    ensure!(index == seq, "Out of order page");
                    if visiting {
                        visiting = visit(std::borrow::Cow::Owned(data))?;
                    }
                    seq += 1;
                    next = advance()?;
                }
            } else {
                read_pages(db, id, |page| visit(std::borrow::Cow::Borrowed(page)))?;
            }
            if !too_large {
                ensure!(files == dir.own.files, "Missing file page");
                dir.name_mask = name_mask;
                if !compact {
                    remaining -= memory;
                    tree.memory += memory;
                    dir.pages = Some(Arc::new(pages));
                }
            }
        }
        let path: Arc<Path> = path.into();
        paths.insert(id, path.clone());
        ensure!(tree.dirs.insert(path, dir).is_none(), "Duplicate directory");
    }
    if ordered && remaining > 0 {
        ensure!(next.is_none(), "Orphan page");
    }
    for (root, mut tree, paths) in loading {
        drop(paths);
        ensure!(tree.dirs.contains_key(&root), "Empty root");
        tree.dirs.finish_load();
        scopes.push(Arc::new(Scope {
            root,
            tree,
            watching: None,
        }));
    }
    Ok(scopes)
}

pub(super) fn reader(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(100))?;
    db.execute_batch("PRAGMA trusted_schema=OFF; BEGIN")?;
    Ok(db)
}

// Inspect only record boundaries and the full NTFS reference. Name
// decoding belongs to search, not alias replay or file-count verification.
pub(super) fn file_references(
    mut bytes: &[u8],
    mut matches: impl FnMut(u64) -> bool,
) -> Result<(bool, u64)> {
    ensure!(bytes.len() <= PAGE + 2048, "Oversized page");
    let mut count = 0_u64;
    let mut hit = false;
    while !bytes.is_empty() {
        ensure!(bytes.len() >= 43, "Truncated name record");
        let len = u16::from_le_bytes([bytes[41], bytes[42]]) as usize;
        hit |= matches(u64::from_le_bytes(bytes[17..25].try_into()?));
        bytes = bytes
            .get(43 + len..)
            .ok_or_else(|| anyhow::anyhow!("Short name"))?;
        count += 1;
    }
    Ok((hit, count))
}

// A gap must invalidate a disk-backed result, never silently drop names.
pub(super) fn checked_pages(
    db: &Connection,
    dir: &Directory,
    mut visit: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<bool> {
    let mut complete = true;
    let mut count = 0_u64;
    read_pages(db, dir.id, |page| {
        count += file_references(page, |_| false)?.1;
        complete = visit(page)?;
        Ok(complete)
    })?;
    ensure!(!complete || count == dir.own.files, "Missing file records");
    Ok(complete)
}

pub(super) fn read_pages(
    db: &Connection,
    id: i64,
    mut visit: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<()> {
    let mut sql = db.prepare_cached("SELECT seq,data FROM page WHERE dir=? ORDER BY seq")?;
    let mut seq = 0_i64;
    let mut rows = sql.query([id])?;
    while let Some(row) = rows.next()? {
        ensure!(row.get::<_, i64>(0)? == seq, "Missing file page");
        seq += 1;
        let bytes = row.get_ref(1)?.as_blob()?;
        ensure!(bytes.len() <= PAGE + 2048, "Oversized page");
        if !visit(bytes)? {
            break;
        }
    }
    Ok(())
}

pub(super) fn mask(s: &str) -> u64 {
    let mut bits = 0;
    for c in s.bytes() {
        match c.to_ascii_lowercase() {
            b'a'..=b'z' => bits |= 1 << (c.to_ascii_lowercase() - b'a'),
            b'0'..=b'9' => bits |= 1 << (26 + c - b'0'),
            128..=255 => return u64::MAX,
            _ => {}
        }
    }
    bits
}

// mask, flags, logical bytes, file ID, mtime, length, UTF-8 component
pub(super) fn records(
    mut bytes: &[u8],
    required: u64,
    mut f: impl FnMut(&str, u64, bool, u64) -> Result<bool>,
) -> Result<bool> {
    while !bytes.is_empty() {
        ensure!(bytes.len() >= 43, "Short name record");
        let len = u16::from_le_bytes(bytes[41..43].try_into()?) as usize;
        ensure!(bytes.len() >= 43 + len, "Truncated name");
        let mask = u64::from_le_bytes(bytes[..8].try_into()?);
        if mask & required != required {
            bytes = &bytes[43 + len..];
            continue;
        }
        let name = std::str::from_utf8(&bytes[43..43 + len])?;
        ensure!(component(name), "Bad name");
        if !f(
            name,
            mask,
            bytes[8] != 0,
            u64::from_le_bytes(bytes[9..17].try_into()?),
        )? {
            return Ok(false);
        }
        bytes = &bytes[43 + len..];
    }
    Ok(true)
}

pub(super) struct Scan<'a> {
    db: &'a Connection,
    state: &'a Shared,
    root: &'a Path,
    pub tree: &'a mut Tree,
    pub verify: std::collections::HashSet<u64>,
    pub initial: Option<Vec<(u64, u64)>>,
    scratch: Vec<u64>,
    budget: usize,
    progress: u64,
    cache: PathBuf,
}
impl<'a> Scan<'a> {
    pub fn new(db: &'a Connection, state: &'a Shared, root: &'a Path, tree: &'a mut Tree) -> Self {
        Self {
            db,
            state,
            root,
            tree,
            initial: None,
            verify: Default::default(),
            scratch: vec![0; 8192],
            budget: budget(state, root),
            progress: 0,
            cache: state.db.parent().unwrap().to_path_buf(),
        }
    }
    // At capacity, a cross-parent move must free the old branch before
    // inserting its new name, regardless of lexical directory order.
    pub fn refresh_parents(
        &mut self,
        changed: &BTreeSet<PathBuf>,
        removals: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        for p in removals.iter().chain(changed.difference(removals)) {
            self.refresh(p)?;
        }
        Ok(())
    }

    pub fn refresh(&mut self, path: &Path) -> Result<()> {
        let Some(d) = self.tree.dirs.get(path) else {
            return Ok(());
        };
        let id = d.id;
        let hidden = d.hidden;
        ensure!(
            safe(path) && identity(path) == Some(d.identity),
            "Changed directory identity"
        );
        let old = d.summary;
        let mut expected_parent = d.parent;
        self.branch(path.to_owned(), 0, hidden, id)?;
        let new = self.tree.dirs[path].summary;
        if new != old {
            for p in path.ancestors().skip(1) {
                if expected_parent == 0 {
                    break;
                }
                let item = self
                    .tree
                    .dirs
                    .get_mut(p)
                    .ok_or_else(|| anyhow::anyhow!("Missing ancestor"))?;
                ensure!(item.id == expected_parent, "Mismatched parent");
                expected_parent = item.parent;
                item.summary.replace(old, new)?;
                item.summary.save(self.db, item.id)?;
            }
        }
        Ok(())
    }
    fn detach(&mut self, path: &Path) -> Result<()> {
        let remove: Vec<_> = self
            .tree
            .dirs
            .range(path.to_owned()..)
            .take_while(|(p, _)| p.starts_with(path))
            .map(|(p, _)| p.to_owned())
            .collect();
        for p in remove {
            let d = self.tree.dirs.remove(&p).unwrap();
            if let Some(pages) = d.pages {
                self.tree.memory -= pages.iter().map(Vec::len).sum::<usize>();
            }
            self.db.execute("DELETE FROM dir WHERE id=?", [d.id])?;
        }
        Ok(())
    }
    pub fn branch(
        &mut self,
        path: PathBuf,
        parent: i64,
        hidden: bool,
        existing: i64,
    ) -> Result<()> {
        ensure!(!self.state.cancel.load(Ordering::Acquire), "Cancelled");
        ensure!(
            can_refresh_or_insert(self.tree.dirs.len(), existing),
            DirectoryLimit
        );
        ensure!(path.components().count() < 256, "Directory depth limit");
        let mut cursor = StatisticsCursor::open(&path)?;
        let identity = cursor
            .identity()
            .ok_or_else(|| anyhow::anyhow!("No stable directory ID"))?;
        let mut previous = None;
        let id = if existing == 0 {
            let name = if parent == 0 {
                ""
            } else {
                path.file_name().unwrap().to_str().unwrap()
            };
            self.db
                .prepare_cached(
                    "INSERT INTO dir(root,parent,name,serial,fid,hidden) VALUES(?,?,?,?,?,?)",
                )?
                .execute(params![
                    self.root.to_str().unwrap(),
                    parent,
                    name,
                    identity.0.to_le_bytes(),
                    identity.1,
                    hidden
                ])?;
            self.db.last_insert_rowid()
        } else {
            let old = &self.tree.dirs[&path];
            ensure!(old.identity == identity, "Replaced directory");
            if let Some(pages) = &old.pages {
                self.tree.memory -= pages.iter().map(Vec::len).sum::<usize>();
            }
            previous = Some((old.summary, old.partial, old.ignore_rules, old.own));
            existing
        };
        let mut d = Directory {
            id,
            parent: if existing == 0 {
                parent
            } else {
                self.tree.dirs[&path].parent
            },
            identity,
            hidden,
            partial: false,
            summary: Summary::default(),
            name_mask: 0,
            ignore_rules: false,
            own: LocalTotals::default(),
            pages: None,
        };
        let mut entries = Vec::new();
        let mut page = Vec::new();
        let mut pages = (self.budget != 0).then(Vec::new);
        let mut seq = 0;
        let mut size = 0;
        // Keep byte-identical pages, including file identities and timestamps.
        // A rename can shift later page boundaries even if the total is unchanged.
        let sql = if existing == 0 {
            "INSERT INTO page(dir,seq,data) VALUES(?,?,?)"
        } else {
            "INSERT INTO page(dir,seq,data) VALUES(?,?,?)
             ON CONFLICT(dir,seq) DO UPDATE SET data=excluded.data
             WHERE page.data <> excluded.data"
        };
        let mut writer = self.db.prepare_cached(sql)?;
        let remaining = self.budget.saturating_sub(self.tree.memory);
        let mut flush = |page: &mut Vec<u8>| -> Result<()> {
            if !page.is_empty() {
                writer.execute(params![id, seq, page.as_slice()])?;
                seq += 1;
                size += page.len();
                if size > remaining {
                    pages = None
                }
                if let Some(v) = &mut pages {
                    v.push(std::mem::take(page));
                } else {
                    page.clear();
                }
            }
            Ok(())
        };
        while let Some(item) = cursor.next_entry(&mut self.scratch) {
            if self.state.cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Cancelled")
            }
            let mut entry = item?;
            self.progress += 1;
            if self.progress % 8192 == 0 {
                self.state
                    .set_status(format!("Indexing · {} items", self.progress));
            }
            let Some(name) = entry.name.to_str() else {
                d.partial = true;
                continue;
            };
            let flags = entry.attributes;
            let is_dir = flags & DIRECTORY != 0;
            if !component(name) || fldr_win_space::directory::skip_statistics_entry(flags) {
                d.partial = true;
                continue;
            }
            let hidden_entry = name.starts_with('.') || flags & 6 != 0;
            if is_dir
                || name.starts_with('.')
                || name.eq_ignore_ascii_case(crate::vault::live::NAMESPACE)
            {
                let child = path.join(name);
                if under_cache(&child, &self.cache)
                    || crate::fs::scan_policy::is_scan_excluded(&child)
                    || name.eq_ignore_ascii_case("$Recycle.Bin")
                    || name.eq_ignore_ascii_case("System Volume Information")
                {
                    d.partial = true;
                    continue;
                }
                if is_dir {
                    entries.push((child, hidden_entry, entry.file_id));
                    continue;
                }
                if matches!(name, ".ignore" | ".gitignore") {
                    d.ignore_rules = true;
                }
            }
            let reference = u64::from_le_bytes(entry.file_id[..8].try_into()?);
            let mut verify = self.verify.contains(&reference);
            if let Some(ids) = &mut self.initial {
                // Bound the alias scratch without dropping all verification
                // beyond it. Extra names get no-recall attribute checks. If
                // an earlier name disagrees, recheck that parent as well.
                verify |= !sample_reference(ids, reference, entry.size, 2_000_000);
            }
            if verify {
                match fldr_win_space::directory::link_metadata(&path.join(name)) {
                    Some((id, links, bytes)) if id == reference => {
                        entry.size = bytes;
                        if let Some(ids) = self.initial.as_ref().filter(|_| links > 1) {
                            if let Ok(i) = ids.binary_search_by_key(&id, |key| key.0) {
                                if ids[i].1 != bytes {
                                    self.verify.insert(id);
                                }
                            }
                        }
                    }
                    _ => {
                        d.partial = true;
                        continue;
                    }
                }
            }
            d.own.files += 1;
            d.own.bytes = d
                .own
                .bytes
                .checked_add(entry.size)
                .ok_or_else(|| anyhow::anyhow!("Size overflow"))?;
            let bits = mask(name);
            d.name_mask |= bits;
            page.extend(bits.to_le_bytes());
            page.push(u8::from(hidden_entry));
            page.extend(entry.size.to_le_bytes());
            page.extend(entry.file_id);
            page.extend(entry.modified.to_le_bytes());
            page.extend(u16::try_from(name.len())?.to_le_bytes());
            page.extend(name.as_bytes());
            if page.len() >= PAGE {
                flush(&mut page)?;
            }
        }
        flush(&mut page)?;
        drop(writer);
        drop(cursor);
        if existing != 0 {
            self.db
                .prepare_cached("DELETE FROM page WHERE dir=? AND seq>=?")?
                .execute(params![id, seq])?;
        }
        if let Some(pages) = pages {
            self.tree.memory += size;
            d.pages = Some(Arc::new(pages));
        }
        if existing != 0 {
            let mut seen = HashMap::new();
            for (p, h, fid) in &entries {
                seen.insert(p.clone(), (*h, *fid));
            }
            let mut removed = Vec::new();
            // Identity replacement must drop the old branch, but a parent event
            // should not iterate hundreds of thousands of unrelated descendants.
            let mut sql = self
                .db
                .prepare_cached("SELECT name FROM dir WHERE parent=?")?;
            for name in sql.query_map([id], |row| row.get::<_, String>(0))? {
                let p = path.join(name?);
                let child = &self.tree.dirs[&p];
                if seen.get(&p) != Some(&(child.hidden, child.identity.1)) {
                    removed.push(p)
                }
            }
            drop(sql);
            for p in removed {
                self.detach(&p)?;
            }
        }
        self.tree.dirs.insert(Arc::from(path.as_path()), d);
        let mut children = Summary::default();
        for (child, h, _) in entries {
            if let Some(d) = self.tree.dirs.get(&child) {
                children.replace(Summary::default(), d.summary)?;
                children.folders += 1;
                continue;
            }
            if child.components().count() >= 256 {
                self.tree.dirs.get_mut(&path).unwrap().partial = true;
                continue;
            }
            if let Err(err) = self.branch(child.clone(), id, h, 0) {
                if err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        ErrorKind::PermissionDenied | ErrorKind::NotFound | ErrorKind::Unsupported
                    )
                }) && !self.tree.dirs.contains_key(&child)
                {
                    // An enumerated child may disappear or reject a listing. It
                    // cannot contribute a verified zero to its parent.
                    self.db.execute(
                        "DELETE FROM dir WHERE parent=? AND name=?",
                        params![id, child.file_name().unwrap().to_str().unwrap()],
                    )?;
                    self.tree.dirs.get_mut(&path).unwrap().partial = true;
                } else {
                    return Err(err);
                }
            } else {
                children.replace(Summary::default(), self.tree.dirs[&child].summary)?;
                children.folders += 1;
            }
        }
        let d = self.tree.dirs.get_mut(&path).unwrap();
        d.summary = Summary::own(&path, d);
        d.summary.replace(Summary::default(), children)?;
        if previous.is_none_or(|(summary, ..)| summary != d.summary) {
            d.summary.save(self.db, d.id)?;
        }
        if previous.is_none_or(|(_, partial, rules, own)| {
            (partial, rules, own) != (d.partial, d.ignore_rules, d.own)
        }) {
            self.db
                .prepare_cached("UPDATE dir SET partial=?,rules=?,files=?,logical=? WHERE id=?")?
                .execute(params![
                    d.partial,
                    d.ignore_rules,
                    d.own.files,
                    d.own.bytes,
                    id
                ])?;
        }
        Ok(())
    }
}

fn sample_reference(ids: &mut Vec<(u64, u64)>, id: u64, size: u64, limit: usize) -> bool {
    if id == 0 {
        return true;
    }
    if ids.len() >= limit {
        return false;
    }
    ids.push((id, size));
    if ids.len() == limit {
        ids.sort_unstable();
    }
    true
}

#[test]
fn references_beyond_the_scratch_budget_require_direct_verification() {
    let mut ids = Vec::new();
    assert!(sample_reference(&mut ids, 7, 64, 2));
    assert!(sample_reference(&mut ids, 3, 32, 2));
    assert!(!sample_reference(&mut ids, 7, 128, 2));
    assert!(!sample_reference(&mut ids, 8, 16, 2));
    assert_eq!(ids, [(3, 32), (7, 64)]);
}

// Refreshing an existing ID replaces its pages in place, even at capacity.
// Any newly discovered child still has to pass the insertion limit itself.
fn can_refresh_or_insert(count: usize, existing: i64) -> bool {
    existing != 0 || count < MAX_DIRECTORIES
}

#[test]
fn catalog_limit_blocks_new_directories_but_allows_refresh() {
    assert!(can_refresh_or_insert(MAX_DIRECTORIES - 1, 0));
    assert!(!can_refresh_or_insert(MAX_DIRECTORIES, 0));
    assert!(can_refresh_or_insert(MAX_DIRECTORIES, 42));
}

#[cfg(test)]
mod persistence_tests {
    use super::super::tests::{fixture, test_owner};
    use super::*;
    use std::fs;

    #[test]
    fn refresh_skips_identical_rows_but_replaces_renames_and_drops_old_pages() {
        let temp = tempfile::tempdir().unwrap();
        let root = fixture(temp.path());
        let (state, _rx) = test_owner(temp.path());
        let (db, _lease) = open(&state.db).unwrap();
        let mut owner = Worker {
            shared: &state,
            db,
            watches: HashMap::new(),
        };
        owner.build(root.clone()).unwrap();
        owner.watches.clear();
        let mut tree = state.roots()[0].tree.clone();
        let child = root.join("A");
        let id = tree.dirs[&child].id;
        let refresh = |tree: &mut Tree| {
            let tx = owner.db.unchecked_transaction().unwrap();
            Scan::new(&tx, &state, &root, tree).refresh(&child).unwrap();
            tx.commit().unwrap();
        };
        let before = owner.db.total_changes();
        refresh(&mut tree);
        assert_eq!(owner.db.total_changes(), before);
        fs::rename(child.join("b.txt"), child.join("c.txt")).unwrap();
        refresh(&mut tree);
        assert_eq!(owner.db.total_changes() - before, 1);
        let restored = restore_inner(&owner.db, true, false).unwrap();
        let mut names = Vec::new();
        for p in restored[0].tree.dirs[&child].pages.as_ref().unwrap().iter() {
            records(p, 0, |name, _, _, _| {
                names.push(name.to_owned());
                Ok(true)
            })
            .unwrap();
        }
        assert_eq!(names, ["c.txt"]);
        fs::remove_file(child.join("c.txt")).unwrap();
        refresh(&mut tree);
        let remaining: i64 = owner
            .db
            .query_row("SELECT count(*) FROM page WHERE dir=?", [id], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        let scopes = restore_inner(&owner.db, true, true).unwrap();
        assert_eq!(scopes[0].tree.dirs[&root].summary.bytes, 5);
    }

    #[test]
    fn interleaved_scopes_restore_in_one_pass_and_reject_cross_root_parents() {
        let temp = tempfile::tempdir().unwrap();
        let a = fixture(&temp.path().join("one"));
        let b = fixture(&temp.path().join("two"));
        let (state, _rx) = test_owner(temp.path());
        let (db, _lease) = open(&state.db).unwrap();
        let mut worker = Worker {
            shared: &state,
            db,
            watches: HashMap::new(),
        };
        worker.build(a.clone()).unwrap();
        worker.build(b.clone()).unwrap();
        worker.watches.clear();
        let mut tree = state.roots()[0].tree.clone();
        let added = a.join("after");
        fs::create_dir(&added).unwrap();
        fs::write(added.join("more.bin"), b"extra").unwrap();
        Scan::new(&worker.db, &state, &a, &mut tree)
            .refresh(&a)
            .unwrap();
        let restored = restore_inner(&worker.db, true, true).unwrap();
        let ra = restored.iter().find(|s| s.root == a).unwrap();
        let rb = restored.iter().find(|s| s.root == b).unwrap();
        assert_eq!(ra.tree.dirs[&a].summary.bytes, 13);
        assert_eq!(ra.tree.dirs[&added].name_mask, mask("more.bin"));
        assert_eq!(rb.tree.dirs[&b].summary.bytes, 8);
        worker
            .db
            .execute(
                "UPDATE dir SET parent=? WHERE id=?",
                params![rb.tree.dirs[&b].id, ra.tree.dirs[&added].id],
            )
            .unwrap();
        assert!(restore_inner(&worker.db, true, true).is_err());
    }
}
