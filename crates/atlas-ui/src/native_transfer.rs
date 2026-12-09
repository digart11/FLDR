use super::{
    fast_recycle::{self, tree},
    transfer_sta, NativeTransfer,
};
use atlas_model::{
    app_state::BgResult,
    ops::{OpError, OpErrorKind, TransferKind, TransferReport},
};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};
use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{CreateDirectoryExW, SetFileTime},
    },
};

pub(super) fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_uppercase()
}

fn independent(items: &[NativeTransfer]) -> bool {
    let mut from = HashSet::new();
    let mut to = HashSet::new();
    if !items
        .iter()
        .all(|item| from.insert(path_key(&item.pair.src)) && to.insert(path_key(&item.pair.dst)))
    {
        return false;
    }
    let source_parents: HashSet<_> = items
        .iter()
        .filter_map(|item| item.pair.src.parent())
        .collect();
    let target_parents: HashSet<_> = items
        .iter()
        .filter_map(|item| item.pair.dst.parent())
        .collect();
    from.is_disjoint(&to)
        && source_parents
            .into_iter()
            .chain(target_parents)
            .all(|parent| {
                parent.ancestors().all(|path| {
                    let key = path_key(path);
                    !from.contains(&key) && !to.contains(&key)
                })
            })
}

#[derive(Default)]
struct Endpoints {
    volumes: HashMap<u8, bool>,
    parents: HashMap<PathBuf, Option<fast_recycle::DirectoryPins>>,
    canonical: HashMap<PathBuf, Option<PathBuf>>,
}

impl Endpoints {
    fn prepare(&mut self, item: &NativeTransfer, kind: TransferKind) -> Option<()> {
        let source = &item.pair.src;
        let target = &item.pair.dst;
        let (source_volume, source_parent) = fast_recycle::ordinary_path(source)?;
        let (target_volume, target_parent) = fast_recycle::ordinary_path(target)?;
        if (kind == TransferKind::Move && source_volume != target_volume)
            || atlas_core::vault::live::is_private(source)
            || atlas_core::vault::live::is_private(target)
        {
            return None;
        }
        for (volume, parent) in [
            (source_volume, source_parent),
            (target_volume, target_parent),
        ] {
            if !*self.volumes.entry(volume).or_insert_with_key(|letter| {
                fast_recycle::is_fixed_ntfs(&fast_recycle::drive_path(*letter))
            }) {
                return None;
            }
            if !self.parents.contains_key(parent) {
                let mut pins = fast_recycle::DirectoryPins::default();
                let prepared = pins.pin(parent).is_some();
                self.parents
                    .insert(parent.to_path_buf(), prepared.then_some(pins));
            }
            self.parents.get(parent)?.as_ref()?;
        }
        Some(())
    }

    fn actual_parent(&mut self, path: &Path) -> Option<&Path> {
        if !self.canonical.contains_key(path) {
            let resolved = self
                .parents
                .get_mut(path)?
                .as_mut()?
                .pin(path)
                .and_then(fast_recycle::canonical_directory);
            self.canonical.insert(path.to_path_buf(), resolved);
        }
        self.canonical.get(path)?.as_deref()
    }
}

struct CopyRoot {
    index: usize,
    tree: Option<tree::Tree>,
    size: u64,
    created: Vec<OnceLock<File>>,
    copied: AtomicUsize,
    failed: AtomicBool,
    failure: Mutex<Option<(PathBuf, io::Error)>>,
    shell: AtomicBool,
}

impl CopyRoot {
    fn prepare(
        index: usize,
        item: &NativeTransfer,
        endpoints: &mut Endpoints,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let source = &item.pair.src;
        let metadata = source.symlink_metadata().ok()?;
        if metadata.file_attributes() & fast_recycle::UNSAFE_ATTRIBUTES != 0
            || !absent(&item.pair.dst)
        {
            return None;
        }
        let tree = if metadata.is_dir() {
            let (directory, info) = fast_recycle::open_directory_info(source, false, 1).ok()?;
            let actual = fast_recycle::canonical_directory(&directory)?;
            if Path::new(&path_key(endpoints.actual_parent(item.pair.dst.parent()?)?))
                .starts_with(Path::new(&path_key(&actual)))
            {
                return None;
            }
            Some(tree::scan(source, directory, info, tree::Purpose::Copy, cancel).ok()?)
        } else {
            None
        };
        let created = tree.as_ref().map_or_else(Vec::new, |tree| {
            tree.folders.iter().map(|_| OnceLock::new()).collect()
        });
        Some(Self {
            index,
            tree,
            size: metadata.len(),
            created,
            copied: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
            failure: Mutex::new(None),
            shell: AtomicBool::new(false),
        })
    }

    fn failed(&self, path: PathBuf, error: io::Error) {
        if !self.failed.swap(true, Ordering::AcqRel) {
            *self.failure.lock().unwrap() = Some((path, error));
        }
    }

    fn available(&self) -> bool {
        !self.shell.load(Ordering::Relaxed) && !self.failed.load(Ordering::Acquire)
    }

    fn make_folder(&self, index: usize, item: &NativeTransfer, cancel: &AtomicBool) {
        let Some(tree) = &self.tree else {
            return;
        };
        if cancel.load(Ordering::Relaxed) || !self.available() {
            return;
        }
        let folder = &tree.folders[index];
        let src = join_relative(&item.pair.src, &folder.relative);
        let dst = join_relative(&item.pair.dst, &folder.relative);
        match make_folder(&src, &dst) {
            Ok(()) => match pin_created_folder(&dst) {
                Ok(handle) => {
                    let _ = self.created[index].set(handle);
                }
                Err(error) => self.failed(dst, error),
            },
            Err(error) => {
                if index == 0 && untouched_destination(&dst, &error) {
                    self.shell.store(true, Ordering::Relaxed);
                } else {
                    self.failed(dst, error);
                }
            }
        }
    }

    fn files(&self) -> usize {
        self.tree.as_ref().map_or(1, |tree| tree.leaves.len())
    }
}

fn join_relative(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    }
}

fn make_folder(source: &Path, destination: &Path) -> io::Result<()> {
    // A null security descriptor uses the actual destination parent's
    // inheritance. Windows copies template directory streams and attributes.
    let src = atlas_win_space::copy_path(source);
    let dst = atlas_win_space::copy_path(destination);
    unsafe { CreateDirectoryExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), None) }
        .map_err(fast_recycle::io_error)
}

fn pin_created_folder(path: &Path) -> io::Result<File> {
    let handle = OpenOptions::new()
        .access_mode(1 | 0x80 | 0x100)
        .share_mode(1)
        .custom_flags(0x02000000 | 0x00200000)
        .open(path)?;
    if fast_recycle::file_info(&handle)?.dwFileAttributes & (fast_recycle::UNSAFE_ATTRIBUTES | 0x10)
        != 0x10
    {
        return Err(io::Error::other(
            "Destination directory changed during creation",
        ));
    }
    Ok(handle)
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn untouched_destination(path: &Path, error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(80 | 183))
        || (error.kind() == io::ErrorKind::PermissionDenied && absent(path))
}

struct Progress {
    sink: Option<(u64, flume::Sender<BgResult>)>,
    start: Instant,
    next: AtomicU64,
    files: AtomicU64,
    bytes: AtomicU64,
    total: u64,
    bytes_total: u64,
}

impl Progress {
    fn new(sink: Option<(u64, flume::Sender<BgResult>)>, total: u64, bytes_total: u64) -> Self {
        Self {
            sink,
            start: Instant::now(),
            next: AtomicU64::new(0),
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            total,
            bytes_total,
        }
    }

    fn publish(&self, path: &Path, delta: u64) {
        self.bytes.fetch_add(delta, Ordering::Relaxed);
        let Some((id, tx)) = &self.sink else {
            return;
        };
        let elapsed = self.start.elapsed().as_millis() as u64;
        let next = self.next.load(Ordering::Relaxed);
        if elapsed >= next
            && self
                .next
                .compare_exchange(next, elapsed + 100, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let _ = tx.send(BgResult::OpProgress {
                id: *id,
                done: self.files.load(Ordering::Relaxed),
                total: self.total,
                bytes_done: self.bytes.load(Ordering::Relaxed).min(self.bytes_total),
                bytes_total: self.bytes_total,
                current_file: path.to_path_buf(),
            });
        }
    }
}

fn copy_file(
    root: &CopyRoot,
    item: &NativeTransfer,
    leaf: Option<&tree::Leaf>,
    cancel: &AtomicBool,
    progress: &Progress,
) {
    if cancel.load(Ordering::Relaxed) || !root.available() {
        return;
    }
    let (src, dst, size) = leaf.map_or_else(
        || (item.pair.src.clone(), item.pair.dst.clone(), root.size),
        |leaf| {
            (
                item.pair.src.join(&leaf.relative),
                item.pair.dst.join(&leaf.relative),
                leaf.size,
            )
        },
    );
    let mut published = 0;
    progress.publish(&src, 0);
    let result = (|| {
        let source = fast_recycle::open_entry(&src, false).map_err(|error| (error, false))?;
        let info = fast_recycle::file_info(&source).map_err(|error| (error, false))?;
        let same = leaf
            .map_or(Ok(true), |leaf| tree::same_id(&source, &info, &leaf.id))
            .map_err(|error| (error, false))?;
        if info.dwFileAttributes & (0x10 | fast_recycle::UNSAFE_ATTRIBUTES) != 0 || !same {
            return Err((
                io::Error::new(io::ErrorKind::Unsupported, "Copy source changed type"),
                false,
            ));
        }
        atlas_win_space::copy_file2_new(&src, &dst, cancel, size, |bytes, _| {
            let bytes = bytes.min(size);
            progress.publish(&src, bytes.saturating_sub(published));
            published = published.max(bytes);
        })
    })();
    match result {
        Ok(_) => {
            progress.files.fetch_add(1, Ordering::Relaxed);
            root.copied.fetch_add(1, Ordering::Relaxed);
        }
        Err((error, false)) if leaf.is_none() && untouched_destination(&dst, &error) => {
            root.shell.store(true, Ordering::Relaxed)
        }
        Err((error, _))
            if error.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {}
        Err((error, _)) => root.failed(dst, error),
    }
}

fn files_in_order(roots: &[CopyRoot]) -> Vec<(usize, Option<&tree::Leaf>)> {
    let mut jobs = Vec::new();
    for (at, root) in roots.iter().enumerate() {
        if !root.available() {
            continue;
        }
        match &root.tree {
            Some(tree) => jobs.extend(tree.leaves.iter().map(|leaf| (at, Some(leaf)))),
            None => jobs.push((at, None)),
        }
    }
    // Give large files an early worker while others drain small entries.
    jobs.sort_unstable_by_key(|&(at, leaf)| {
        std::cmp::Reverse(leaf.map_or(roots[at].size, |leaf| leaf.size))
    });
    jobs
}

fn copy_batch(
    items: &[NativeTransfer],
    endpoints: &mut Endpoints,
    cancel: &AtomicBool,
    sink: Option<(u64, flume::Sender<BgResult>)>,
    report: &mut TransferReport,
    changed: &mut HashSet<PathBuf>,
) -> Vec<usize> {
    let mut roots = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) || endpoints.prepare(item, TransferKind::Copy).is_none() {
            break;
        }
        let Some(root) = CopyRoot::prepare(index, item, endpoints, cancel) else {
            break;
        };
        roots.push(root);
    }
    let first_shell = roots.len();
    let mut levels: Vec<Vec<(usize, usize)>> = Vec::new();
    for (at, root) in roots.iter().enumerate() {
        if let Some(tree) = &root.tree {
            for (index, folder) in tree.folders.iter().enumerate() {
                if levels.len() <= folder.depth {
                    levels.resize_with(folder.depth + 1, Vec::new);
                }
                levels[folder.depth].push((at, index));
            }
        }
    }
    for level in levels {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        tree::parallel(level.len(), tree::workers(), |job| {
            let (at, folder) = level[job];
            let root = &roots[at];
            root.make_folder(folder, &items[root.index], cancel);
        });
    }
    let jobs = files_in_order(&roots);
    let bytes_total = jobs.iter().fold(0u64, |sum, (at, leaf)| {
        sum.saturating_add(leaf.map_or(roots[*at].size, |leaf| leaf.size))
    });
    let progress = Progress::new(sink, jobs.len() as u64, bytes_total);
    tree::parallel(jobs.len(), tree::workers(), |job| {
        let (at, leaf) = jobs[job];
        let root = &roots[at];
        copy_file(root, &items[root.index], leaf, cancel, &progress);
    });
    drop(jobs);
    let mut shell = Vec::new();
    for root in roots {
        let item = &items[root.index];
        if root.shell.load(Ordering::Relaxed) {
            shell.push(root.index);
            continue;
        }
        if root.available() && root.copied.load(Ordering::Relaxed) == root.files() {
            let complete = root.created.iter().all(|created| created.get().is_some());
            if complete {
                if let Some(tree) = &root.tree {
                    for (folder, handle) in tree.folders.iter().zip(&root.created).rev() {
                        let Some(handle) = handle.get() else {
                            continue;
                        };
                        if let Err(error) = unsafe {
                            SetFileTime(
                                HANDLE(handle.as_raw_handle()),
                                None,
                                None,
                                Some(&folder.modified),
                            )
                        } {
                            root.failed(
                                join_relative(&item.pair.dst, &folder.relative),
                                fast_recycle::io_error(error),
                            );
                            break;
                        }
                    }
                }
                if root.available() {
                    report
                        .completed
                        .push((item.pair.src.clone(), item.pair.dst.clone()));
                }
            }
        }
        mark_parent(changed, &item.pair.dst);
        if let Some((path, error)) = root.failure.into_inner().unwrap() {
            report.errors.push(OpError {
                path,
                kind: OpErrorKind::Msg(error.to_string()),
            });
        }
    }
    report.cancelled = cancel.load(Ordering::Relaxed);
    shell.extend(first_shell..items.len());
    shell
}

fn move_batch(
    items: &[NativeTransfer],
    endpoints: &mut Endpoints,
    cancel: &AtomicBool,
    sink: Option<(u64, flume::Sender<BgResult>)>,
    report: &mut TransferReport,
    changed: &mut HashSet<PathBuf>,
) -> Vec<usize> {
    let progress = Progress::new(sink, items.len() as u64, 0);
    for (index, item) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let (source, target) = (&item.pair.src, &item.pair.dst);
        progress.publish(source, 0);
        let moved = endpoints.prepare(item, TransferKind::Move).is_some()
            && fast_recycle::open_entry(source, true).is_ok_and(|handle| {
                fast_recycle::file_info(&handle)
                    .is_ok_and(|info| info.dwFileAttributes & fast_recycle::UNSAFE_ATTRIBUTES == 0)
                    && !cancel.load(Ordering::Relaxed)
                    && fast_recycle::rename_handle(&handle, target).is_ok()
            });
        if !moved {
            return (index..items.len()).collect();
        }
        progress.files.fetch_add(1, Ordering::Relaxed);
        mark_parent(changed, source);
        mark_parent(changed, target);
        report.completed.push((source.clone(), target.clone()));
    }
    Vec::new()
}

pub(super) fn transfer(
    items: Vec<NativeTransfer>,
    kind: TransferKind,
    owner: Option<isize>,
    cancel: Arc<AtomicBool>,
    progress: Option<(u64, flume::Sender<BgResult>)>,
) -> TransferReport {
    if !independent(&items) {
        return transfer_sta(items, kind, owner, cancel, true, progress);
    }
    let mut report = TransferReport::default();
    let mut endpoints = Endpoints::default();
    let mut changed = HashSet::new();
    let shell = if kind == TransferKind::Copy {
        copy_batch(
            &items,
            &mut endpoints,
            &cancel,
            progress.clone(),
            &mut report,
            &mut changed,
        )
    } else {
        move_batch(
            &items,
            &mut endpoints,
            &cancel,
            progress.clone(),
            &mut report,
            &mut changed,
        )
    };
    drop(endpoints);
    for path in changed {
        fast_recycle::notify_directory(&path);
    }
    if cancel.load(Ordering::Relaxed) && !shell.is_empty() {
        report.cancelled = true;
    }
    if !report.cancelled && !shell.is_empty() {
        let mut indexes = shell.into_iter().peekable();
        let remaining = items
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (indexes.peek() == Some(&index)).then(|| {
                    indexes.next();
                    item
                })
            })
            .collect();
        let fallback = transfer_sta(remaining, kind, owner, cancel, true, progress);
        report.completed.extend(fallback.completed);
        report.skipped.extend(fallback.skipped);
        report.errors.extend(fallback.errors);
        report.cancelled = fallback.cancelled;
    }
    report
}

fn mark_parent(changed: &mut HashSet<PathBuf>, path: &Path) {
    if let Some(parent) = path.parent().filter(|parent| !changed.contains(*parent)) {
        changed.insert(parent.to_path_buf());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_core::fs::transfer::TransferPair;
    use atlas_model::ops::Resolution;
    use std::fs;

    #[test]
    fn recursive_native_copy_keeps_empty_directories_and_named_streams() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("fldr-copy-tree-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let root = Fixture(root);
        let source = root.0.join("source");
        let target = root.0.join("copy");
        fs::create_dir_all(source.join("nested/empty")).unwrap();
        fs::write(source.join("nested/data.txt"), b"data").unwrap();
        fs::write(source.join("nested/data.txt:stream"), b"file stream").unwrap();
        let directory_stream = |directory: &Path| {
            let mut name = directory.as_os_str().to_os_string();
            name.push(":fldr");
            PathBuf::from(name)
        };
        fs::write(directory_stream(&source), b"directory stream").unwrap();
        let items = [NativeTransfer {
            pair: TransferPair {
                src: source.clone(),
                dst: target.clone(),
                on_conflict: Resolution::Rename,
            },
            ask: true,
        }];
        let mut report = TransferReport::default();
        let pending = copy_batch(
            &items,
            &mut Endpoints::default(),
            &AtomicBool::new(false),
            None,
            &mut report,
            &mut HashSet::new(),
        );
        assert!(pending.is_empty() && report.errors.is_empty(), "{report:?}");
        assert_eq!(report.completed, vec![(source.clone(), target.clone())]);
        assert!(target.join("nested/empty").is_dir());
        assert_eq!(fs::read(target.join("nested/data.txt")).unwrap(), b"data");
        assert_eq!(
            fs::read(target.join("nested/data.txt:stream")).unwrap(),
            b"file stream"
        );
        assert_eq!(
            fs::read(directory_stream(&target)).unwrap(),
            b"directory stream"
        );
        assert_eq!(fs::read(source.join("nested/data.txt")).unwrap(), b"data");
    }
}
