//! Explicit, cancellable logical-size scan. Never opened from a render/selection change.
use fldr_model::folder_size::SizeReport;
use std::fs::{self, Metadata, ReadDir};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn skip(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Same conservative reparse/offline/recall policy as cleanup::scan.
        fldr_win_space::directory::skip_statistics_entry(metadata.file_attributes())
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
    }
}

// Portable enumeration remains strict. Only a verified Cloud Files directory
// may pass the initial size request and enter the no-follow native cursor.
fn skip_requested(path: &Path, meta: &Metadata) -> bool {
    if !skip(meta) { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use fldr_win_space::directory::{attributes_require_hydration, local_cloud_directory};
        if meta.is_dir() && !meta.is_symlink() && !attributes_require_hydration(meta.file_attributes())
            && local_cloud_directory(path) { return false; }
    }
    #[cfg(not(windows))]
    let _ = path;
    true
}

#[derive(Clone, Copy)]
struct EntryInfo { size: u64, file: bool, dir: bool, skip: bool }
impl EntryInfo {
    fn from_metadata(meta: &Metadata) -> Self {
        Self { size: meta.len(), file: meta.is_file(), dir: meta.is_dir(), skip: skip(meta) }
    }
    #[cfg(windows)]
    fn native(attributes: u32, size: u64, tag: u32) -> Self {
        use fldr_win_space::directory::{local_cloud_record, skip_statistics_entry};
        // A file contributes only its listed logical EOF. No file data handle
        // is opened. A directory must also pass the native handle check.
        Self { size, file: attributes & 0x10 == 0, dir: attributes & 0x10 != 0,
            skip: skip_statistics_entry(attributes) && !local_cloud_record(attributes, tag) }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Policy { Custom, Manual, Automatic }

#[cfg(windows)]
pub(crate) fn ordinary_file(name: &[u8]) -> bool {
    // The native cursor has already ruled out directories, reparse points and
    // recall/offline records. Dot names (including vaults), the private mount
    // namespace and unpaired UTF-16 surrogates still take the full path policy.
    if name.is_empty() || !name.len().is_multiple_of(2) || name.starts_with(&[b'.', 0]) {
        return false;
    }
    let units = name.chunks_exact(2);
    if name.len() == 2 * crate::vault::live::NAMESPACE.len()
        && units.clone().zip(crate::vault::live::NAMESPACE.bytes())
            .all(|(c, b)| c[1] == 0 && c[0].eq_ignore_ascii_case(&b))
    {
        return false;
    }
    // ASCII and BMP-only names need no scalar decoding.
    !units.clone().any(|c| matches!(c[1], 0xd8..=0xdf))
        || char::decode_utf16(units.map(|c| u16::from_le_bytes([c[0], c[1]]))).all(|c| c.is_ok())
}

#[cfg(windows)]
mod ssd;

/// Use the compact folder-size engine by default on Windows. An explicit
/// FLDR_SIZE_ENGINE=parallel retains the previous SSD implementation.
pub fn rc2_enabled() -> bool {
    cfg!(windows) && std::env::var_os("FLDR_SIZE_ENGINE").is_none_or(|value| value == "rc2")
}

#[cfg(windows)]
pub(crate) fn pilot_enabled() -> bool {
    std::env::var_os("FLDR_SIZE_ENGINE").is_none_or(|value| value == "parallel" || value == "rc2")
}

enum Visit {
    Path(PathBuf, Option<EntryInfo>),
    #[cfg(windows)]
    Files(u64, u64),
}

enum Entries {
    Portable(ReadDir),
    #[cfg(windows)]
    Native { cursor: fldr_win_space::directory::StatisticsCursor, path: PathBuf, started: bool },
}
#[cfg(windows)]
fn unsupported(error: &std::io::Error) -> bool {
    // Unsupported information class/provider only. Access, sharing, network and
    // malformed/partial enumeration failures remain errors, never a second walk.
    matches!(error.raw_os_error(), Some(1 | 50 | 87 | 124))
}
impl Entries {
    fn portable(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        if skip(&fs::symlink_metadata(path)?) {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "Directory became a reparse/offline entry"));
        }
        fs::read_dir(path).map(Self::Portable)
    }
    fn open(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        match fldr_win_space::directory::StatisticsCursor::open_for_sizes(path) {
            Ok(cursor) => return Ok(Self::Native { cursor, path: path.to_path_buf(), started: false }),
            Err(error) if unsupported(&error) => {},
            Err(error) => return Err(error),
        }
        Self::portable(path)
    }

    #[cfg(test)]
    fn next(&mut self, scratch: &mut Option<Vec<u64>>)
        -> Option<std::io::Result<(PathBuf, Option<EntryInfo>)>> {
        self.visit(scratch, false).map(|r| r.map(|v| match v {
            Visit::Path(path, info) => (path, info),
            #[cfg(windows)]
            Visit::Files(..) => unreachable!(),
        }))
    }

    #[allow(unused_variables)]
    fn visit(&mut self, scratch: &mut Option<Vec<u64>>, fold: bool)
        -> Option<std::io::Result<Visit>> {
        match self {
            Self::Portable(entries) => entries.next().map(|entry| entry.map(|entry| Visit::Path(entry.path(), None))),
            #[cfg(windows)]
            Self::Native { cursor, path, started } => {
                use fldr_win_space::directory::StatisticsItem;
                match cursor.next_item(scratch.get_or_insert_with(|| vec![0; 64 * 1024 / 8]),
                    |name, _| fold && ordinary_file(name)) {
                    Some(Ok(StatisticsItem::Files { files, bytes })) => {
                        *started = true;
                        Some(Ok(Visit::Files(files, bytes)))
                    }
                    Some(Ok(StatisticsItem::Entry(entry))) => {
                        *started = true;
                        Some(Ok(Visit::Path(path.join(entry.name), Some(EntryInfo::native(entry.attributes, entry.size, entry.reparse_tag)))))
                    }
                    Some(Err(error)) if !*started && unsupported(&error) => {
                        match Self::portable(&*path) {
                            Ok(entries) => { *self = entries; self.visit(scratch, false) }
                            Err(error) => Some(Err(error)),
                        }
                    }
                    Some(Err(error)) => Some(Err(error)),
                    None => None,
                }
            }
        }
    }
}

fn error(report: &mut SizeReport, path: &Path, why: &std::io::Error) {
    report.errors += 1;
    if report.first_error.is_none() {
        report.first_error = Some(format!("{}: {why}", path.display()));
    }
}

/// Compatibility selected-total API, backed by the same traversal as directory statistics.
pub fn scan(paths: Vec<PathBuf>, cancel: &AtomicBool, excluded: impl Fn(&Path) -> bool,
    publish: impl FnMut(SizeReport)) -> SizeReport {
    scan_with_stats(paths, cancel, excluded, publish, |_| {})
}

/// One depth-bounded post-order traversal. Each finished directory publishes its
/// independent recursive totals, excluding itself from its subfolder count.
/// Selected ancestors cover descendants; a descendant still gets its own result.
pub fn scan_with_stats(
    paths: Vec<PathBuf>, cancel: &AtomicBool, excluded: impl Fn(&Path) -> bool,
    publish: impl FnMut(SizeReport),
    directory_ready: impl FnMut(fldr_model::folder_stats::DirectoryStats),
) -> SizeReport {
    walk(paths, cancel, Policy::Custom, None, excluded, publish, directory_ready)
}

/// User-initiated statistics. Never bypass a caller-supplied exclusion function.
pub fn scan_manual(
    paths: Vec<PathBuf>, cancel: &AtomicBool, publish: impl FnMut(SizeReport),
    directory_ready: impl FnMut(fldr_model::folder_stats::DirectoryStats),
) -> SizeReport {
    walk(paths, cancel, Policy::Manual, None,
        |p| crate::vault::is_private_path(p) || crate::vault::live::is_private(p),
        publish, directory_ready)
}

pub(super) struct Reuse {
    pub eco_background: bool,
    pub index: std::sync::Arc<std::sync::Mutex<super::statistics::Index>>,
}
pub(super) fn calculate(paths: Vec<PathBuf>, cancel: &AtomicBool, reuse: &Reuse,
    publish: impl FnMut(SizeReport),
    directory_ready: impl FnMut(fldr_model::folder_stats::DirectoryStats),
) -> SizeReport {
    walk(paths, cancel, Policy::Manual, Some(reuse),
        |p| crate::vault::is_private_path(p) || crate::vault::live::is_private(p),
        publish, directory_ready)
}

fn walk(
    paths: Vec<PathBuf>, cancel: &AtomicBool, policy: Policy, reuse: Option<&Reuse>, excluded: impl Fn(&Path) -> bool,
    mut publish: impl FnMut(SizeReport),
    mut directory_ready: impl FnMut(fldr_model::folder_stats::DirectoryStats),
) -> SizeReport {
    use fldr_model::folder_stats::DirectoryStats;
    struct Frame { path: PathBuf, entries: Entries, before: SizeReport, fold: bool }
    fn delta(report: &SizeReport, before: &SizeReport, cancelled: bool) -> SizeReport {
        SizeReport { bytes: report.bytes.saturating_sub(before.bytes), files: report.files.saturating_sub(before.files),
            folders: report.folders.saturating_sub(before.folders), skipped: report.skipped.saturating_sub(before.skipped),
            errors: report.errors.saturating_sub(before.errors), first_error: if report.errors > before.errors && before.errors == 0 { report.first_error.clone() } else { None },
            cancelled, done: true }
    }
    let mut report = SizeReport::default();
    let mut roots = Vec::new();
    // Canonicalize only on this worker and only after refusing the link itself.
    for original in paths {
        if cancel.load(Ordering::Relaxed) { break; }
        let before = report.clone();
        let mut reason = None;
        if excluded(&original) { report.skipped += 1; }
        else {
            match fs::symlink_metadata(&original) {
                Ok(meta) if skip_requested(&original, &meta) => report.skipped += 1,
                Ok(meta) => match fs::canonicalize(&original) {
                    Ok(canonical) => { roots.push((canonical, original, meta.is_dir())); continue; }
                    Err(why) => {
                        reason = Some(why.to_string());
                        error(&mut report, &original, &why);
                    }
                },
                Err(why) => {
                    reason = Some(why.to_string());
                    error(&mut report, &original, &why);
                }
            }
        }
        let mut failed = delta(&report, &before, false);
        failed.first_error = reason;
        directory_ready(DirectoryStats::new(original, failed));
    }
    let mut requested_aliases: std::collections::HashMap<PathBuf, Vec<PathBuf>> = std::collections::HashMap::new();
    for (canonical, original, is_dir) in &roots {
        if *is_dir { requested_aliases.entry(canonical.clone()).or_default().push(original.clone()); }
    }
    roots.sort_by_key(|(path, _, _)| path.components().count());
    let mut unique: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut covered = std::collections::HashSet::new();
    for root in roots {
        if !root.0.ancestors().any(|path| covered.contains(path)) {
            covered.insert(root.0.clone()); unique.push(root);
        }
    }
    // An aggregate cannot stand in for a requested descendant. Only skip
    // subtrees with no outstanding request strictly below them.
    let required: std::collections::HashSet<_> = requested_aliases.keys()
        .flat_map(|p| p.ancestors().skip(1).map(Path::to_path_buf)).collect();
    let mut last = Instant::now();
    let mut directory_scratch = None;
    let mut paced = Instant::now();
    for (root, original, _is_directory) in unique {
        if cancel.load(Ordering::Relaxed) { break; }
        let mut pending = Some((root.clone(), None));
        let mut stack: Vec<Frame> = Vec::new();
        let public_path = |path: &Path| original.join(path.strip_prefix(&root).unwrap_or(Path::new("")));
        let mut emit = |path: &Path, result: SizeReport| {
            let primary = public_path(path);
            directory_ready(DirectoryStats::new(primary.clone(), result.clone()));
            if let Some(aliases) = requested_aliases.get(path) {
                for alias in aliases {
                    if fldr_model::folder_stats::key(alias) != fldr_model::folder_stats::key(&primary) {
                        directory_ready(DirectoryStats::new(alias.clone(), result.clone()));
                    }
                }
            }
        };
        #[cfg(windows)]
        if _is_directory && !excluded(&root) && !required.contains(&root) {
            if let Some(session) = reuse {
                let saved = session.index.lock().unwrap().lookup(&root, policy == Policy::Automatic);
                let saved = saved.or_else(|| crate::search::native::folder_size(&root, policy == Policy::Automatic));
                if let Some(saved) = saved {
                    report.bytes = report.bytes.saturating_add(saved.bytes);
                    report.files = report.files.saturating_add(saved.files);
                    report.folders = report.folders.saturating_add(saved.folders);
                    emit(&root, saved);
                    continue;
                }
            }
        }
        #[cfg(windows)]
        let local = policy != Policy::Custom && _is_directory
            && fldr_win_space::storage::local_statistics_ntfs(&root);
        loop {
            if cancel.load(Ordering::Relaxed) { break; }
            if policy == Policy::Automatic && paced.elapsed() >= Duration::from_millis(8) {
                std::thread::sleep(Duration::from_millis(2));
                paced = Instant::now();
            }
            let (path, cached) = if let Some(entry) = pending.take() { entry }
            else if let Some(frame) = stack.last_mut() {
                match frame.entries.visit(&mut directory_scratch, frame.fold) {
                    Some(Ok(Visit::Path(path, cached))) => (path, cached),
                    #[cfg(windows)]
                    Some(Ok(Visit::Files(files, bytes))) => {
                        report.files = report.files.saturating_add(files);
                        report.bytes = report.bytes.saturating_add(bytes);
                        if last.elapsed() >= Duration::from_millis(150) {
                            publish(report.clone());
                            last = Instant::now();
                        }
                        continue;
                    }
                    Some(Err(why)) => {
                        // A provider can repeat an enumeration error indefinitely.
                        // End this frame once and continue with its siblings.
                        let frame = stack.pop().unwrap();
                        error(&mut report, &frame.path, &why);
                        let mut failed = delta(&report, &frame.before, false);
                        failed.first_error = Some(why.to_string());
                        emit(&frame.path, failed);
                        continue;
                    }
                    None => {
                        let frame = stack.pop().unwrap();
                        let result = delta(&report, &frame.before, false);
                        #[cfg(windows)]
                        if local && result.errors == 0 && result.skipped == 0 {
                            if let (Some(index), Entries::Native { cursor, .. }) =
                                (reuse.map(|r| &r.index), &frame.entries) {
                                index.lock().unwrap().record(&frame.path, cursor, &result, policy == Policy::Automatic);
                            }
                        }
                        emit(&frame.path, result);
                        continue;
                    }
                }
            } else { break; };
            let before = report.clone();
            let mut terminal_directory = false;
            let mut reason = None;
            if excluded(&path) { report.skipped += 1; terminal_directory = true; }
            else {
                match cached.map(Ok).unwrap_or_else(|| fs::symlink_metadata(&path).map(|meta| {
                    let mut info = EntryInfo::from_metadata(&meta);
                    if path == root && info.skip { info.skip = skip_requested(&path, &meta); }
                    info
                })) {
                    Ok(meta) if meta.skip => { report.skipped += 1; terminal_directory = true; }
                    Ok(meta) if meta.file => {
                        report.bytes = report.bytes.saturating_add(meta.size);
                        report.files = report.files.saturating_add(1);
                    }
                    Ok(meta) if meta.dir => {
                        if path != root { report.folders = report.folders.saturating_add(1); }
                        let own_start = report.clone();
                        if stack.len() >= 256 { report.skipped += 1; terminal_directory = true; }
                        else {
                            #[cfg(windows)]
                            if let Some(session) = reuse.filter(|_| local && path != root && !required.contains(&path)) {
                                let saved = session.index.lock().unwrap().lookup(&path, policy == Policy::Automatic);
                                if let Some(saved) = saved {
                                    report.bytes = report.bytes.saturating_add(saved.bytes);
                                    report.files = report.files.saturating_add(saved.files);
                                    report.folders = report.folders.saturating_add(saved.folders);
                                    emit(&path, saved);
                                    continue;
                                }
                            }
                            match Entries::open(&path) {
                                Ok(entries) => {
                                    #[cfg(windows)]
                                    let fold = local && (policy == Policy::Manual
                                        || super::scan_policy::children_inherit_statistics_policy(&path));
                                    #[cfg(not(windows))]
                                    let fold = false;
                                    stack.push(Frame { path: path.clone(), entries, before: own_start, fold });
                                }
                                Err(why) => { reason = Some(why.to_string()); error(&mut report, &path, &why); terminal_directory = true; }
                            }
                        }
                    }
                    Ok(_) => { report.skipped += 1; }
                    Err(why) => { reason = Some(why.to_string()); error(&mut report, &path, &why); terminal_directory = true; }
                }
            }
            if terminal_directory {
                let mut result = delta(&report, &before, false);
                result.folders = 0; // This directory is not its own descendant.
                // Distinguish the requested folder itself being excluded from
                // a readable directory containing only skipped placeholders.
                result.first_error = reason.or_else(|| (path == root && result.skipped > 0)
                    .then(|| "This folder is excluded, offline or requires recall.".to_string()));
                emit(&path, result);
            }
            if last.elapsed() >= Duration::from_millis(150) { publish(report.clone()); last = Instant::now(); }
        }
        if cancel.load(Ordering::Relaxed) {
            for frame in stack.into_iter().rev() {
                emit(&frame.path, delta(&report, &frame.before, true));
            }
            break;
        }
    }
    report.cancelled = cancel.load(Ordering::Relaxed);
    report.done = true;
    publish(report.clone());
    report
}

/// Bounded automatic batch wrapper around the existing traversal, not a second
/// scanner. Callers supply visible sibling roots; cancellation is shared and the
/// only terminal progress message is emitted after every worker has returned.
pub fn scan_automatic(
    paths: Vec<PathBuf>, cancel: &AtomicBool, concurrency: usize,
    publish: impl Fn(SizeReport) + Sync,
    directory_ready: impl Fn(fldr_model::folder_stats::DirectoryStats) + Sync,
) -> SizeReport {
    calculate_automatic(paths, cancel, concurrency, None, publish, directory_ready)
}

pub(super) fn calculate_automatic(
    mut paths: Vec<PathBuf>, cancel: &AtomicBool, concurrency: usize, reuse: Option<&Reuse>,
    publish: impl Fn(SizeReport) + Sync,
    directory_ready: impl Fn(fldr_model::folder_stats::DirectoryStats) + Sync,
) -> SizeReport {
    paths.sort_by_key(|p| p.components().count());
    // Keep overlapping requests together. The traversal suppresses duplicate
    // accounting but still emits every requested child. The public one-batch
    // helper keeps its existing admission limit.
    let limit = concurrency.clamp(1,2);
    let mut unique: Vec<Vec<PathBuf>> = Vec::new();
    for path in paths {
        let key = fldr_model::folder_stats::key(&path);
        if let Some(group) = unique.iter_mut().find(|group|
            group.iter().any(|p| key.starts_with(fldr_model::folder_stats::key(p)))) {
            group.push(path);
        } else if unique.len() < limit || reuse.is_some() {
            unique.push(vec![path]);
        }
    }
    // For an uncached, local SSD viewport, prioritize shallow siblings. Read at
    // most one short sample per top-level row, never recurse for scheduling.
    // The catalog batch has already removed rows with validated totals.
    #[cfg(windows)]
    if limit > 1 && unique.len() > limit {
        let mut scratch = vec![0u64; 8192];
        unique.sort_by_cached_key(|paths| {
            let p = &paths[0];
            if cancel.load(Ordering::Relaxed) || p.parent().is_none()
                || super::scan_policy::is_statistics_excluded(p) {
                return (0,0);
            }
            let Ok(mut cursor) = fldr_win_space::directory::StatisticsCursor::open(p) else {
                return (0,0);
            };
            let mut dirs = 0;
            let mut entries = 0;
            while entries < 64 {
                let Some(Ok(entry)) = cursor.next_entry(&mut scratch) else { break };
                entries += 1;
                if entry.attributes & 0x10 != 0 { dirs += 1; }
            }
            (dirs, entries)
        });
    }
    // Only the coordinator's SSD viewport is eligible. Manual, overlapping,
    // unsupported and opted-out batches keep the original traversal.
    #[cfg(windows)]
    if limit == 2 && pilot_enabled() {
        if let Some(session) = reuse {
            if let Some(report) = ssd::run(&unique, cancel, session, &directory_ready, &publish) {
                publish(report.clone());
                return report;
            }
        }
    }
    let reports = std::sync::Mutex::new(vec![SizeReport::default(); unique.len()]);
    fn aggregate(reports: &[SizeReport], done: bool, cancelled: bool) -> SizeReport {
        let mut total = SizeReport { done, cancelled, ..Default::default() };
        for r in reports {
            total.bytes = total.bytes.saturating_add(r.bytes);
            total.files = total.files.saturating_add(r.files);
            total.folders = total.folders.saturating_add(r.folders);
            total.errors = total.errors.saturating_add(r.errors);
            total.skipped = total.skipped.saturating_add(r.skipped);
            total.cancelled |= r.cancelled;
            if total.first_error.is_none() { total.first_error = r.first_error.clone(); }
        }
        total
    }
    let run = |index, path: Vec<PathBuf>| {
        #[cfg(windows)]
        let _priority = fldr_win_space::storage::BackgroundStatisticsPriority::enter();
        walk(path, cancel, Policy::Automatic, reuse, |path| {
            path.parent().is_none() || super::scan_policy::is_statistics_excluded(path)
        }, |report| {
            let mut reports = reports.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            reports[index] = report;
            // Hold this lock through publication to preserve progress ordering.
            publish(aggregate(&reports, false, cancel.load(Ordering::Relaxed)));
        }, &directory_ready);
    };
    if unique.len() < 2 || limit == 1 {
        for (index, path) in unique.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) { break; }
            run(index, path);
        }
    } else {
        // A slow directory must not hold one worker idle behind the other.
        let queue = std::sync::Mutex::new(unique.into_iter().enumerate());
        std::thread::scope(|scope| {
            for _ in 0..limit {
                scope.spawn(|| {
                    while !cancel.load(Ordering::Relaxed) {
                        let next = queue.lock().unwrap().next();
                        let Some((index, path)) = next else { break };
                        run(index, path);
                    }
                });
            }
        });
    }
    let total = aggregate(&reports.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner), true, cancel.load(Ordering::Relaxed));
    publish(total.clone());
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn native_cloud_sizes_use_only_local_records() {
        let pinned = EntryInfo::native(0x80431, 0, 0x9000_f01a);
        assert!(pinned.dir && !pinned.skip);
        let file = EntryInfo::native(0x420, 371, 0x9000_201a);
        assert!(file.file && !file.skip && file.size == 371);
        for flag in [0x1000, 0x40000, 0x400000] {
            assert!(EntryInfo::native(0x80431 | flag, 0, 0x9000_f01a).skip);
            assert!(EntryInfo::native(0x420 | flag, 371, 0x9000_201a).skip);
        }
        for tag in [0x8000_0021, 0xa000_0003, 0xa000_000c] {
            assert!(EntryInfo::native(0x410, 0, tag).skip);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cached_attributes_keep_all_existing_reparse_and_cloud_exclusions() {
        for flags in [0x400, 0x1000, 0x40000, 0x400000, 0x410, 0x1010] {
            assert!(EntryInfo::native(flags, 123, 0).skip);
        }
        assert!(!EntryInfo::native(0x20, 123, 0).skip);
        assert!(EntryInfo::native(0x10, 0, 0).dir);
        assert!(EntryInfo::native(0x20, 123, 0).file);
        assert_eq!(EntryInfo::native(0x20, 123, 0).size, 123);
        for code in [1, 50, 87, 124] { assert!(unsupported(&std::io::Error::from_raw_os_error(code))); }
        for code in [2, 3, 5, 32, 53, 64] { assert!(!unsupported(&std::io::Error::from_raw_os_error(code))); }
        assert!(!unsupported(&std::io::Error::new(std::io::ErrorKind::InvalidData, "partial page")));
    }

    #[cfg(windows)]
    #[test]
    #[allow(unsafe_code)] // Disposable attribute fixture only; scanner consumers stay safe.
    fn native_offline_record_remains_partial_without_reading_file_content() {
        use std::os::windows::ffi::OsStrExt;
        use windows::{core::PCWSTR, Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE}};
        let fixture = Fixture::new(); let file = fixture.0.join("offline-\u{96ea}");
        fs::write(&file, [0; 11]).unwrap();
        let name: Vec<_> = file.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { SetFileAttributesW(PCWSTR(name.as_ptr()), FILE_ATTRIBUTE_OFFLINE).unwrap(); }
        let mut entries = Vec::new();
        let report = scan_with_stats(vec![fixture.0.clone()], &AtomicBool::new(false), |_| false, |_| {}, |entry| entries.push(entry));
        let optimized = scan_manual(vec![fixture.0.clone()], &AtomicBool::new(false), |_| {}, |_| {});
        if fldr_win_space::storage::local_statistics_ntfs(&fixture.0) {
            let reuse = crate::fs::statistics::test_index(std::slice::from_ref(&fixture.0));
            let auto = calculate_automatic(vec![fixture.0.clone()], &AtomicBool::new(false), 2,
                Some(&reuse), |_| {}, |_| {});
            assert_eq!((auto.files, auto.bytes, auto.skipped), (0, 0, 1));
        }
        unsafe { SetFileAttributesW(PCWSTR(name.as_ptr()), FILE_ATTRIBUTE_NORMAL).unwrap(); }
        assert_eq!((report.files, report.bytes, report.skipped), (0, 0, 1));
        assert_eq!((optimized.files, optimized.bytes, optimized.skipped), (0, 0, 1));
        assert!(entries.iter().any(|entry| entry.path == fixture.0 && entry.state == fldr_model::folder_stats::State::Partial));
    }

    #[test]
    fn original_depth_limit_still_marks_the_root_incomplete() {
        let fixture = Fixture::new();
        let mut path = fixture.0.canonicalize().unwrap();
        for _ in 0..258 { path.push("d"); fs::create_dir(&path).unwrap(); }
        fs::write(path.join("beyond-limit"), [0; 23]).unwrap();
        let report = scan(vec![fixture.0.clone()], &AtomicBool::new(false), |_| false, |_| {});
        assert_eq!((report.files, report.bytes, report.folders, report.skipped), (0, 0, 256, 1));
    }

    #[cfg(windows)]
    #[test]
    fn paged_native_and_portable_entries_agree_and_cancel_inside_a_page() {
        let fixture = Fixture::new();
        for index in 0..2048 { fs::write(fixture.0.join(format!("{index:04}")), [0; 3]).unwrap(); }
        let mut native = Entries::open(&fixture.0).unwrap();
        assert!(matches!(native, Entries::Native { .. }));
        let mut portable = Entries::Portable(fs::read_dir(&fixture.0).unwrap());
        let mut scratch = None;
        let mut left = Vec::new();
        while let Some(entry) = native.next(&mut scratch) {
            let (path, meta) = entry.unwrap();
            let meta = meta.expect("native record lost cached metadata");
            left.push((path, meta.size, meta.file, meta.dir, meta.skip));
        }
        let mut right = Vec::new();
        while let Some(entry) = portable.next(&mut scratch) {
            let (path, cached) = entry.unwrap(); assert!(cached.is_none());
            let meta = EntryInfo::from_metadata(&fs::symlink_metadata(&path).unwrap());
            right.push((path, meta.size, meta.file, meta.dir, meta.skip));
        }
        left.sort(); right.sort(); assert_eq!(left, right);
        let cancel = AtomicBool::new(false);
        let visited = std::cell::Cell::new(0);
        let mut descendants = Vec::new();
        let report = scan_with_stats(vec![fixture.0.clone()], &cancel, |_| {
            visited.set(visited.get() + 1);
            if visited.get() == 17 { cancel.store(true, Ordering::Relaxed); }
            false
        }, |_| {}, |entry| descendants.push(entry));
        assert!(report.cancelled && report.files > 0 && report.files < 2048);
        assert!(descendants.iter().any(|entry| entry.path == fixture.0 && entry.state == fldr_model::folder_stats::State::Cancelled));
    }

    #[cfg(windows)]
    #[test]
    fn directory_removed_after_enumeration_is_an_error_not_a_completed_subtree() {
        let fixture = Fixture::new();
        let child = fixture.0.join("child"); fs::create_dir(&child).unwrap();
        let mut entries = Vec::new();
        let report = scan_with_stats(vec![fixture.0.clone()], &AtomicBool::new(false), |path| {
            if path.ends_with("child") { fs::remove_dir(path).unwrap(); }
            false
        }, |_| {}, |entry| entries.push(entry));
        assert_eq!(report.errors, 1);
        assert!(entries.iter().any(|entry| entry.path == child && entry.state == fldr_model::folder_stats::State::Failed));
        assert!(entries.iter().any(|entry| entry.path == fixture.0 && entry.state == fldr_model::folder_stats::State::Partial));
    }

    #[cfg(windows)]
    #[test]
    fn replaced_directory_junction_is_not_entered_even_on_unsupported_fallback() {
        let fixture = Fixture::new();
        let target = Fixture::new();
        fs::write(target.0.join("sentinel"), [0; 91]).unwrap();
        let child = fixture.0.join("child"); fs::create_dir(&child).unwrap();
        let report = scan(vec![fixture.0.clone()], &AtomicBool::new(false), |path| {
            if path.ends_with("child") {
                fs::remove_dir(path).unwrap();
                assert!(std::process::Command::new("cmd.exe").args(["/d", "/c", "mklink", "/J"])
                    .arg(path).arg(&target.0).output().unwrap().status.success());
            }
            false
        }, |_| {});
        fs::remove_dir(&child).unwrap();
        assert_eq!((report.bytes, report.files), (0, 0));
        assert!(report.errors > 0 || report.skipped > 0);
        assert_eq!(fs::read(target.0.join("sentinel")).unwrap().len(), 91);
    }

    #[cfg(windows)]
    #[test]
    fn inaccessible_child_retains_partial_root_and_error_accounting() {
        let fixture = Fixture::new();
        let child = fixture.0.join("denied"); fs::create_dir(&child).unwrap();
        fs::write(child.join("hidden"), [0; 9]).unwrap();
        fs::write(fixture.0.join("visible"), [0; 4]).unwrap();
        let who = std::process::Command::new("whoami.exe").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
        assert!(who.status.success());
        let text = String::from_utf8(who.stdout).unwrap();
        let sid = text.trim().split(',').nth(1).unwrap().trim_matches('"');
        assert!(sid.starts_with("S-1-"));
        let deny = std::process::Command::new("icacls.exe").arg(&child).arg("/deny").arg(format!("*{sid}:(RD)")).output().unwrap();
        assert!(deny.status.success());
        let mut entries = Vec::new();
        let report = scan_with_stats(vec![fixture.0.clone()], &AtomicBool::new(false), |_| false, |_| {}, |e| entries.push(e));
        let restore = std::process::Command::new("icacls.exe").arg(&child).arg("/remove:d").arg(format!("*{sid}")).output().unwrap();
        assert!(restore.status.success());
        assert!(entries.iter().any(|s| s.path == child && s.report.done
            && s.report.first_error.is_some() && s.state == fldr_model::folder_stats::State::Failed));
        assert_eq!((report.bytes, report.files, report.errors), (4, 1, 1));
        assert!(report.first_error.is_some());
    }

    #[cfg(windows)]
    #[test]
    fn file_size_changes_use_enumeration_snapshot_and_next_scan_observes_new_size() {
        let fixture = Fixture::new(); let file = fixture.0.join("file");
        fs::write(&file, [0; 3]).unwrap();
        let first = scan(vec![fixture.0.clone()], &AtomicBool::new(false), |path| {
            if path.ends_with("file") { fs::write(path, [0; 19]).unwrap(); }
            false
        }, |_| {});
        assert_eq!(first.bytes, 3); // Captured in the parent enumeration, before the callback.
        let second = scan(vec![fixture.0.clone()], &AtomicBool::new(false), |_| false, |_| {});
        assert_eq!(second.bytes, 19);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires existing Windows symlink privilege or Developer Mode"]
    fn file_directory_and_broken_symbolic_links_remain_skipped() {
        let fixture = Fixture::new(); let target = Fixture::new();
        let file = target.0.join("file"); fs::write(&file, [0; 9]).unwrap();
        std::os::windows::fs::symlink_file(&file, fixture.0.join("file-link")).unwrap();
        std::os::windows::fs::symlink_dir(&target.0, fixture.0.join("dir-link")).unwrap();
        std::os::windows::fs::symlink_file(target.0.join("absent"), fixture.0.join("broken")).unwrap();
        let report = scan(vec![fixture.0.clone()], &AtomicBool::new(false), |_| false, |_| {});
        assert_eq!((report.files, report.bytes, report.skipped), (0, 0, 3));
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "fileop-size-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[cfg(windows)]
    #[test]
    fn accelerated_mutations_and_cache_match_reference() {
        use fldr_model::folder_stats::{Cache, SizeCell};
        let fixture = Fixture::new();
        let root = fixture.0.clone();
        let left = root.join("left");
        let right = root.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let mut cache = Cache::default();
        let cancel = AtomicBool::new(false);
        let mut check = |changed: &Path, files, bytes, left_bytes, right_bytes| {
            let now = Instant::now();
            cache.invalidate(Some(changed));
            assert!(!matches!(cache.cell(&root, now), SizeCell::Exact(_)));
            let paths = vec![root.clone()];
            let ticket = cache.begin(&paths, now).unwrap();
            let report = scan_manual(paths.clone(), &cancel, |_| {}, |stats| {
                assert!(cache.publish(ticket, stats, Instant::now()));
            });
            cache.finish_missing(ticket, false, Instant::now());
            assert_eq!((report.files, report.bytes, report.folders, report.skipped, report.errors),
                (files, bytes, 2, 0, 0));
            for (path, expected) in [(&root, bytes), (&left, left_bytes), (&right, right_bytes)] {
                assert_eq!(cache.cell(path, Instant::now()), SizeCell::Exact(expected));
            }
            let reference = scan_with_stats(paths, &cancel, |_| false, |_| {}, |_| {});
            assert_eq!((report.bytes, report.files, report.folders),
                (reference.bytes, reference.files, reference.folders));
        };
        let a = left.join("a");
        fs::write(&a, b"abc").unwrap();
        check(&a, 1, 3, 3, 0);
        fs::write(&a, [0; 4097]).unwrap();
        check(&a, 1, 4097, 4097, 0);
        fs::write(&a, b"ab").unwrap();
        check(&a, 1, 2, 2, 0);
        let b = left.join("renamed");
        fs::rename(&a, &b).unwrap();
        check(&a, 1, 2, 2, 0);
        let c = right.join("moved");
        fs::rename(&b, &c).unwrap();
        check(&b, 1, 2, 0, 2);
        fs::hard_link(&c, &a).unwrap();
        check(&a, 2, 4, 2, 2);
        fs::remove_file(&c).unwrap();
        check(&c, 1, 2, 2, 0);
        fs::remove_file(&a).unwrap();
        check(&a, 0, 0, 0, 0);
    }

    #[cfg(windows)]
    #[test]
    fn unicode_folding_preserves_vault_names_and_malformed_utf16() {
        let eligible = |name: &str| {
            let bytes: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            ordinary_file(&bytes)
        };
        for name in ["file.txt", "r\u{e9}sum\u{e9}", "\u{6587}\u{6863}", "\u{1f4c2}.txt"] {
            assert!(eligible(name), "{name}");
        }
        for name in ["", ".", "..", ".hidden", ".ATLAS-vault-\u{96ea}", "ATLAS-private-MOUNTS"] {
            assert!(!eligible(name), "{name}");
        }
        for bytes in [&[0x41][..], &[0, 0xd8], &[0, 0xdc], &[0, 0xd8, 0x41, 0]] {
            assert!(!ordinary_file(bytes));
        }
    }

    #[cfg(windows)]
    #[test]
    fn accelerated_pages_preserve_exclusions_and_cancellation() {
        use fldr_model::folder_stats::{State, Cache, SizeCell};
        let fixture = Fixture::new();
        let root = fixture.0.clone();
        let dir = root.join("sub");
        fs::create_dir(&dir).unwrap();
        for i in 0..700 { fs::write(dir.join(format!("f{i}")), b"x").unwrap(); }
        fs::write(dir.join("雪"), b"ab").unwrap();
        fs::write(dir.join("\u{1f4c2}.txt"), b"abc").unwrap();
        for name in [".ATLAS-vault-test", "ATLAS-private-MOUNTS"] {
            fs::write(dir.join(name), b"private").unwrap();
        }
        let cancel = AtomicBool::new(false);
        let paths = vec![root.clone()];
        let mut cache = Cache::default();
        let ticket = cache.begin(&paths, Instant::now()).unwrap();
        let report = scan_manual(paths.clone(), &cancel, |_| {}, |stats| {
            assert_eq!(stats.state, State::Partial);
            cache.publish(ticket, stats, Instant::now());
        });
        assert_eq!((report.files, report.bytes, report.skipped), (702, 705, 2));
        assert_eq!(cache.cell(&root, Instant::now()), SizeCell::Partial(705));
        let auto = scan_automatic(paths.clone(), &cancel, 1, |_| {}, |_| {});
        assert_eq!((auto.files, auto.bytes, auto.skipped), (702, 705, 2));
        let mut cancelled_root = false;
        let cancelled = scan_manual(paths, &cancel, |_| {}, |stats| {
            if stats.path == dir { cancel.store(true, Ordering::Relaxed); }
            if stats.path == root { cancelled_root = stats.state == State::Cancelled; }
        });
        assert!(cancelled.cancelled && cancelled_root);
    }

    #[test]
    fn recursive_statistics_are_independent_and_overlaps_walk_once() {
        let fixture = Fixture::new(); let root = &fixture.0;
        fs::create_dir(root.join("child")).unwrap(); fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("a"), [0; 5]).unwrap(); fs::write(root.join("child/b"), [0; 7]).unwrap();
        let mut entries = Vec::new();
        let result = scan_with_stats(vec![root.clone(), root.join("child")], &AtomicBool::new(false), |_| false, |_| {}, |stats| entries.push(stats));
        let entry = |path: &Path| entries.iter().find(|e| fldr_model::folder_stats::key(&e.path) == fldr_model::folder_stats::key(path)).unwrap();
        assert_eq!((result.bytes, result.files, result.folders), (12, 2, 2));
        assert_eq!((entry(root).report.bytes, entry(root).report.files, entry(root).report.folders), (12, 2, 2));
        assert_eq!((entry(&root.join("child")).report.bytes, entry(&root.join("child")).report.files, entry(&root.join("child")).report.folders), (7, 1, 0));
        assert_eq!(entry(&root.join("empty")).report.bytes, 0);
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|e| e.state == fldr_model::folder_stats::State::Completed));
    }
    #[test]
    fn sibling_roots_have_separate_results_and_cancelled_parent_is_not_exact() {
        let fixture = Fixture::new(); let root = &fixture.0;
        fs::create_dir(root.join("a")).unwrap(); fs::create_dir(root.join("b")).unwrap();
        fs::write(root.join("a/file"), [0; 3]).unwrap(); fs::write(root.join("b/file"), [0; 8]).unwrap();
        let mut results = Vec::new();
        scan_with_stats(vec![root.join("a"), root.join("b")], &AtomicBool::new(false), |_| false, |_| {}, |e| results.push(e));
        assert_eq!(results.iter().map(|e| e.report.bytes).collect::<Vec<_>>(), [3, 8]);
        let cancel = AtomicBool::new(false); let mut results = Vec::new();
        let report = scan_with_stats(vec![root.clone()], &cancel, |_| false, |_| {}, |e| { cancel.store(true, Ordering::Relaxed); results.push(e); });
        assert!(report.cancelled);
        assert!(results.iter().any(|e| e.path == *root && e.state == fldr_model::folder_stats::State::Cancelled));
    }
    #[test]
    fn overlaps_duplicates_and_empty_folders_do_not_inflate_totals() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        fs::create_dir(root.join("child")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("a"), [0; 5]).unwrap();
        fs::write(root.join("child/b"), [0; 7]).unwrap();
        let result = scan(
            vec![
                root.join("child/b"),
                root.clone(),
                root.join("child"),
                root.clone(),
            ],
            &AtomicBool::new(false),
            |_| false,
            |_| {},
        );
        assert_eq!(
            (result.bytes, result.files, result.errors, result.skipped),
            (12, 2, 0, 0)
        );
    }
    #[test]
    fn every_inaccessible_root_has_a_terminal_reason() {
        let fixture = Fixture::new();
        let mut entries = vec![];
        let report = scan_with_stats(
            vec![fixture.0.join("missing-a"), fixture.0.join("missing-b")],
            &AtomicBool::new(false), |_| false, |_| {}, |e| entries.push(e),
        );
        assert_eq!(report.errors, 2);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|s| s.state == fldr_model::folder_stats::State::Failed
            && s.report.done && s.report.first_error.is_some()));
    }

    #[test]
    fn cancellation_and_missing_roots_are_explicit_partial_results() {
        let fixture = Fixture::new();
        let result = scan(
            vec![fixture.0.clone()],
            &AtomicBool::new(true),
            |_| false,
            |_| {},
        );
        assert!(result.cancelled && result.done);
        assert_eq!(result.bytes, 0);
        let result = scan(
            vec![fixture.0.join("missing")],
            &AtomicBool::new(false),
            |_| false,
            |_| {},
        );
        assert_eq!(result.errors, 1);
        assert!(result.first_error.is_some());
    }
    #[test]
    fn protected_subtrees_are_skipped_without_entering_them() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("private")).unwrap();
        fs::write(fixture.0.join("private/hidden"), [0; 10]).unwrap();
        fs::write(fixture.0.join("visible"), [0; 3]).unwrap();
        let report = scan(
            vec![fixture.0.clone()],
            &AtomicBool::new(false),
            |path| path.ends_with("private"),
            |_| {},
        );
        assert_eq!((report.bytes, report.files, report.skipped), (3, 1, 1));
    }
    #[test]
    fn multiple_regular_files_are_summed_without_reading_content() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), [0; 3]).unwrap();
        fs::write(fixture.0.join("b"), [0; 4]).unwrap();
        let mut updates = 0;
        let result = scan(
            vec![fixture.0.join("a"), fixture.0.join("b")],
            &AtomicBool::new(false),
            |_| false,
            |_| updates += 1,
        );
        assert_eq!((result.bytes, result.files, updates), (7, 2, 1));
    }
    #[cfg(windows)]
    #[test]
    fn junction_cycle_is_skipped_instead_of_followed() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), [0; 3]).unwrap();
        let junction = fixture.0.join("loop");
        let result = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&fixture.0)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let report = scan(
            vec![fixture.0.clone()],
            &AtomicBool::new(false),
            |_| false,
            |_| {},
        );
        assert_eq!((report.bytes, report.files, report.skipped), (3, 1, 1));
        let optimized = scan_manual(vec![fixture.0.clone()], &AtomicBool::new(false), |_| {}, |_| {});
        assert_eq!((optimized.bytes, optimized.files, optimized.skipped), (3, 1, 1));
        let report = scan(
            vec![junction.clone()],
            &AtomicBool::new(false),
            |_| false,
            |_| {},
        );
        assert_eq!((report.bytes, report.skipped), (0, 1));
        fs::remove_dir(junction).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn symlink_cycle_and_link_to_external_tree_are_skipped() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("a"), [0; 3]).unwrap();
        std::os::unix::fs::symlink(&fixture.0, fixture.0.join("loop")).unwrap();
        let result = scan(
            vec![fixture.0.clone()],
            &AtomicBool::new(false),
            |_| false,
            |_| {},
        );
        assert_eq!((result.bytes, result.files, result.skipped), (3, 1, 1));
    }
}
