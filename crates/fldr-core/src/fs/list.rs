use fldr_model::pane::FolderOrder;
use fldr_model::file_entry::{FileEntry, FileKind, SortColumn, SortDir};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use unicode_casefold::UnicodeCaseFold;

fn cached_attributes(metadata: Option<&std::fs::Metadata>) -> u32 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.map_or(0, MetadataExt::file_attributes)
    }
    #[cfg(not(windows))]
    {
        u32::from(metadata.is_some_and(|metadata| metadata.permissions().readonly()))
    }
}

/// Unicode default case folding with unsigned natural numeric ordering. Runs
/// larger than u64 remain correctly ordered without overflowing or allocating.
pub fn natural_cmp(mut a: &str, mut b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    // Most comparisons resolve inside an ASCII prefix. Decode and fully fold
    // the remaining suffixes together as soon as either side needs Unicode.
    while let (Some(&x), Some(&y)) = (a.as_bytes().first(), b.as_bytes().first()) {
        if !x.is_ascii() || !y.is_ascii() {
            return folded_natural_cmp(a, b);
        }
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (left, rest_a) = a.split_at(a.bytes().take_while(u8::is_ascii_digit).count());
            let (right, rest_b) = b.split_at(b.bytes().take_while(u8::is_ascii_digit).count());
            let lhs = left.trim_start_matches('0');
            let rhs = right.trim_start_matches('0');
            // Compare magnitude, then digits, then the number of leading zeros.
            // This also handles arbitrarily long runs and all-zero runs.
            let ord = lhs.len().cmp(&rhs.len())
                .then_with(|| lhs.cmp(rhs))
                .then_with(|| left.len().cmp(&right.len()));
            if ord != Ordering::Equal { return ord; }
            a = rest_a;
            b = rest_b;
        } else {
            let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if ord != Ordering::Equal { return ord; }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

fn folded_natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut a = a.case_fold().peekable();
    let mut b = b.case_fold().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut az = 0;
                let mut bz = 0;
                while a.peek() == Some(&'0') {
                    a.next();
                    az += 1;
                }
                while b.peek() == Some(&'0') {
                    b.next();
                    bz += 1;
                }
                let ac = a.clone();
                let bc = b.clone();
                let (mut an, mut bn) = (0usize, 0usize);
                let (mut av, mut bv) = (Some(0u64), Some(0u64));
                while let Some(c) = a.peek().copied().filter(char::is_ascii_digit) {
                    an += 1;
                    av = av.and_then(|v| v.checked_mul(10)?.checked_add(u64::from(c as u8 - b'0')));
                    a.next();
                }
                while let Some(c) = b.peek().copied().filter(char::is_ascii_digit) {
                    bn += 1;
                    bv = bv.and_then(|v| v.checked_mul(10)?.checked_add(u64::from(c as u8 - b'0')));
                    b.next();
                }
                let ord = match (av, bv) {
                    (Some(av), Some(bv)) => av.cmp(&bv),
                    _ => an.cmp(&bn).then_with(|| ac.take(an).cmp(bc.take(bn))),
                }
                .then_with(|| az.cmp(&bz));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.cmp(&y);
                if ord != Ordering::Equal {
                    return ord;
                }
                a.next();
                b.next();
            }
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
        }
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "manual warm directory benchmark"]
async fn rc_listing_benchmark() {
    use std::time::Instant;
    let path = std::env::current_exe().unwrap().parent().unwrap().to_owned();
    let mut state = fldr_model::tab::TabState::default();
    for _ in 0..8 {
        state.begin_navigation();
        let start = Instant::now();
        let enabled = std::env::var_os("FLDR_BENCH_HEADER").is_some();
        let mut entries = list_dir(&path, enabled, SortColumn::Name, SortDir::Asc, FolderOrder::FoldersFirst).await.unwrap();
        if enabled { state.partition_hidden(&mut entries, false); }
        state.set_entries(entries.into());
        let listed = start.elapsed();
        if enabled { std::hint::black_box(state.folder_summary()); }
        let count = state.visible_indices().len();
        let first = start.elapsed();
        state.filter = "rs".into();
        std::hint::black_box(state.visible_indices());
        let filtered = start.elapsed();
        for _ in 0..1000 {
            if enabled { std::hint::black_box(state.folder_summary()); }
            std::hint::black_box(state.visible_indices());
        }
        let cached = start.elapsed();
        state.filter.clear();
        state.set_category(Some(8));
        std::hint::black_box(state.visible_indices());
        println!("rows={count} list={listed:?} first={first:?} filter={:?} cached1000={:?} category={:?}", filtered-first, cached-filtered, start.elapsed()-cached);
    }
    std::thread::sleep(std::time::Duration::from_secs(4));
}

pub async fn list_dir(
    path: &Path,
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    folder_order: impl Into<FolderOrder>,
) -> anyhow::Result<Vec<FileEntry>> {
    let folder_order = folder_order.into();
    list_dir_with_preview(path, show_hidden, sort_col, sort_dir, folder_order, |_| {}).await
}

pub async fn list_branch_dir_with_preview(
    path: &Path,
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    preview: impl Fn(Vec<FileEntry>) + Send + 'static,
) -> anyhow::Result<Vec<FileEntry>> {
    list_branch_cancellable(path, show_hidden, sort_col, sort_dir, Default::default(), preview, |_, _| {}).await
}

/// Send one small sorted preview. Later updates are counters only, even if
/// the UI cannot drain its queue during a long filesystem operation.
pub async fn list_branch_cancellable(
    path: &Path,
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    ticket: fldr_model::tab::ListingTicket,
    preview: impl FnOnce(Vec<FileEntry>) + Send + 'static,
    progress: impl Fn(usize, usize) + Send + 'static,
) -> anyhow::Result<Vec<FileEntry>> {
    let dir = crate::fs::paths::normalize_wsl_unc_path(path.to_path_buf());
    anyhow::ensure!(!crate::vault::is_private_path(&dir), "vault_access_denied");
    let entries = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<FileEntry>> {
        let mut preview = Some(preview);
        let mut folders = 0;
        let mut last = std::time::Instant::now();
        let mut entries = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back(dir);

        while let Some(current_dir) = queue.pop_front() {
            check_listing(&ticket)?;
            if last.elapsed().as_millis() >= 125 {
                progress(entries.len(), folders);
                last = std::time::Instant::now();
            }
            if super::scan_policy::is_scan_excluded(&current_dir)
                || super::preview::is_cloud_placeholder(&current_dir) { continue; }
            let directory = fldr_model::file_entry::EntryDirectory::new(current_dir.clone());
            let read_dir = match std::fs::read_dir(&current_dir) {
                Ok(rd) => rd,
                Err(_) => continue,
            };

            folders += 1;
            for raw in read_dir {
                check_listing(&ticket)?;
                if last.elapsed().as_millis() >= 125 {
                    progress(entries.len(), folders);
                    last = std::time::Instant::now();
                }
                let Ok(de) = raw else { continue };
                let path = de.path();
                let is_hidden = crate::util::display::is_hidden(&path);
                if !show_hidden && is_hidden {
                    continue;
                }
                let Ok(ft) = de.file_type() else { continue };
                if ft.is_dir() {
                    // Windows junctions can point to an ancestor without being symlinks.
                    if ft.is_symlink() { continue; }
                    #[cfg(windows)]
                    if de.metadata().map_or(true, |m| cached_attributes(Some(&m)) & 0x400 != 0) {
                        continue;
                    }
                    queue.push_back(path);
                    continue;
                }
                if ft.is_symlink() && path.is_dir() {
                    continue;
                }
                let is_symlink = ft.is_symlink();
                let kind = if is_symlink {
                    FileKind::Symlink
                } else {
                    FileKind::File
                };
                let meta = de.metadata().ok();
                let size = ft
                    .is_file()
                    .then(|| meta.as_ref().map(|m| m.len()))
                    .flatten();
                let modified = meta.as_ref().and_then(|m| m.modified().ok());
                let name = path.file_name().map_or_else(
                    || path.to_string_lossy().to_string(),
                    |n| n.to_string_lossy().to_string(),
                );

                // scan_policy already checked the parent. Exclude reserved leaf names
                // on the worker too, so no per-file private-path I/O is needed in render.
                if crate::vault::is_private_path(Path::new(&name))
                    || crate::vault::live::is_private(Path::new(&name)) { continue; }
                entries.push(FileEntry::in_directory(fldr_model::file_entry::FileEntryData {
                    name: name.into(),
                    path,
                    kind,
                    size,
                    modified,
                    _is_hidden: is_hidden,
                    _is_symlink: is_symlink,
                    archive_root: None,
                    recycle_info: None,
                }, directory.clone()).with_native_metadata(cached_attributes(meta.as_ref()), 0));
                if entries.len() == 256 {
                    if let Some(send) = preview.take() {
                        let mut snapshot = entries.clone();
                        sort_entries(&mut snapshot, &sort_col, &sort_dir, false);
                        send(snapshot);
                    }
                }
            }
        }
        check_listing(&ticket)?;
        progress(entries.len(), folders);
        sort_entries(&mut entries, &sort_col, &sort_dir, false);
        check_listing(&ticket)?;
        Ok(entries)
    })
    .await??;
    Ok(entries)
}

#[derive(Debug)]
pub struct ListingCancelled;

impl std::fmt::Display for ListingCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("directory listing cancelled")
    }
}
impl std::error::Error for ListingCancelled {}

fn check_listing(ticket: &fldr_model::tab::ListingTicket) -> anyhow::Result<()> {
    if ticket.cancelled() { return Err(ListingCancelled.into()); }
    Ok(())
}

pub async fn list_dir_with_preview(
    path: &Path,
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    folder_order: impl Into<FolderOrder>,
    preview: impl FnOnce(Vec<FileEntry>) + Send + 'static,
) -> anyhow::Result<Vec<FileEntry>> {
    list_dir_with_preview_cancellable(path, show_hidden, sort_col, sort_dir, folder_order, Default::default(), preview).await
}

pub async fn list_dir_with_preview_cancellable(
    path: &Path,
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    folder_order: impl Into<FolderOrder>,
    ticket: fldr_model::tab::ListingTicket,
    preview: impl FnOnce(Vec<FileEntry>) + Send + 'static,
) -> anyhow::Result<Vec<FileEntry>> {
    let folder_order = folder_order.into();
    check_listing(&ticket)?;
    let dir = crate::fs::paths::normalize_wsl_unc_path(path.to_path_buf());
    anyhow::ensure!(!crate::vault::is_private_path(&dir), "vault_access_denied");
    // Native Windows queries return a 64 KiB page of cached metadata per syscall.
    // Other platforms and unsupported providers retain the portable enumerator.
    let entries = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<FileEntry>> {
        #[cfg(windows)]
        {
            let directory = fldr_model::file_entry::EntryDirectory::new(dir.clone());
            let mut entries = Vec::new();
            let mut preview = Some(preview);
            // Unsupported filesystems/providers transparently retain read_dir.
            check_listing(&ticket)?;
            let native = fldr_win_space::directory::enumerate_while(&dir, |raw| {
                if ticket.cancelled() { return false; }
                let name = raw.name.to_string_lossy();
                let hidden = raw.attributes & (0x2 | 0x4) != 0
                    || name.starts_with('.');
                if !show_hidden && hidden && !name.starts_with(crate::vault::PREFIX) {
                    return true;
                }
                entries.push(native_entry(raw, &directory, hidden));
                if entries.len() == 256 {
                    if ticket.cancelled() { return false; }
                    let mut first = entries.clone();
                    sort_entries(&mut first, &sort_col, &sort_dir, folder_order);
                    if let Some(preview) = preview.take() {
                        if ticket.cancelled() { return false; }
                        preview(first);
                    }
                }
                !ticket.cancelled()
            });
            // A cooperative stop is a successful short read, never a portable fallback.
            check_listing(&ticket)?;
            if native.is_ok() {
                sort_entries(&mut entries, &sort_col, &sort_dir, folder_order);
                check_listing(&ticket)?;
                return Ok(entries);
            }
            return list_dir_portable(
                &dir,
                show_hidden,
                &sort_col,
                &sort_dir,
                folder_order,
                &ticket,
                preview,
            );
        }
        #[cfg(not(windows))]
        list_dir_portable(
            &dir,
            show_hidden,
            &sort_col,
            &sort_dir,
            folder_order,
            &ticket,
            Some(preview),
        )
    })
    .await??;
    Ok(entries)
}

#[cfg(windows)]
fn native_entry(
    raw: fldr_win_space::directory::DirectoryEntry,
    directory: &std::sync::Arc<fldr_model::file_entry::EntryDirectory>,
    hidden: bool,
) -> FileEntry {
    let is_dir = raw.attributes & 0x10 != 0;
    let symlink = matches!(raw.reparse_tag, 0xA000000C | 0xA0000003);
    let modified = raw.modified.checked_sub(116_444_736_000_000_000).and_then(|ticks| {
        let magnitude = ticks.unsigned_abs();
        let duration = std::time::Duration::new(magnitude / 10_000_000, ((magnitude % 10_000_000) * 100) as u32);
        if ticks >= 0 { std::time::UNIX_EPOCH.checked_add(duration) }
        else { std::time::UNIX_EPOCH.checked_sub(duration) }
    });
    let kind = if symlink { FileKind::Symlink } else if is_dir { FileKind::Dir } else { FileKind::File };
    FileEntry::from_directory_child(&raw.name, directory.clone(), kind,
        (!is_dir && !symlink).then_some(raw.size), modified, hidden)
        .with_native_reparse_metadata(raw.attributes, u128::from_le_bytes(raw.file_id), raw.reparse_tag)
}

/// Reuse one native metadata enumeration for a large set of changed siblings.
/// An unavailable provider or a missing spelling leaves the caller's individual
/// lookup in charge.
#[cfg(windows)]
pub(super) fn watcher_entries(dir: &Path, names: &std::collections::HashSet<&std::ffi::OsStr>)
    -> std::io::Result<std::collections::HashMap<std::ffi::OsString, FileEntry>>
{
    let directory = fldr_model::file_entry::EntryDirectory::new(dir.to_path_buf());
    let mut entries = std::collections::HashMap::with_capacity(names.len());
    fldr_win_space::directory::enumerate_while(dir, |raw| {
        if names.contains(raw.name.as_os_str()) {
            let name = raw.name.clone();
            let hidden = raw.attributes & 0x6 != 0 || raw.name.to_string_lossy().starts_with('.');
            entries.insert(name, native_entry(raw, &directory, hidden));
        }
        entries.len() < names.len()
    })?;
    Ok(entries)
}

fn list_dir_portable(
    dir: &Path,
    show_hidden: bool,
    sort_col: &SortColumn,
    sort_dir: &SortDir,
    folder_order: FolderOrder,
    ticket: &fldr_model::tab::ListingTicket,
    mut preview: Option<impl FnOnce(Vec<FileEntry>)>,
) -> anyhow::Result<Vec<FileEntry>> {
    let directory = fldr_model::file_entry::EntryDirectory::new(dir.to_path_buf());
    let mut entries = Vec::new();
    check_listing(ticket)?;
    for raw in std::fs::read_dir(&dir)? {
        check_listing(ticket)?;
        let Ok(de) = raw else { continue };
        let path = de.path();
        if !show_hidden && crate::util::display::is_hidden(&path) && !crate::vault::is_private_path(&path) {
            continue;
        }
        let Ok(ft) = de.file_type() else { continue };
        let is_symlink = ft.is_symlink();
        let kind = if ft.is_dir() {
            FileKind::Dir
        } else if is_symlink {
            FileKind::Symlink
        } else {
            FileKind::File
        };
        let meta = de.metadata().ok();
        let size = ft
            .is_file()
            .then(|| meta.as_ref().map(|m| m.len()))
            .flatten();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        let name = path.file_name().map_or_else(
            || path.to_string_lossy().to_string(),
            |n| n.to_string_lossy().to_string(),
        );

        let is_hidden = crate::util::display::is_hidden(&path) || {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.as_ref()
                    .is_some_and(|meta| meta.file_attributes() & (0x2 | 0x4) != 0)
            }
            #[cfg(not(windows))]
            {
                false
            }
        };
        if !show_hidden && is_hidden && !crate::vault::is_private_path(&path) {
            continue;
        }
        entries.push(FileEntry::in_directory(fldr_model::file_entry::FileEntryData {
            name: name.into(),
            path,
            kind,
            size,
            modified,
            _is_hidden: is_hidden,
            _is_symlink: is_symlink,
            archive_root: None,
            recycle_info: None,
        }, directory.clone()).with_native_metadata(cached_attributes(meta.as_ref()), 0));
        if entries.len() == 256 {
            check_listing(ticket)?;
            let mut first = entries.clone();
            sort_entries(&mut first, &sort_col, &sort_dir, folder_order);
            if let Some(preview) = preview.take() {
                check_listing(ticket)?;
                preview(first);
            }
        }
    }
    check_listing(ticket)?;
    sort_entries(&mut entries, &sort_col, &sort_dir, folder_order);
    check_listing(ticket)?;
    Ok(entries)
}

/// Build a sorted listing from an explicit set of paths (used by virtual tabs such as
/// tag results, where entries come from many different directories rather than one
/// `read_dir`). Missing/unreadable paths are silently skipped.
pub async fn entries_for_paths(
    paths: &[PathBuf],
    show_hidden: bool,
    sort_col: SortColumn,
    sort_dir: SortDir,
    folder_order: impl Into<FolderOrder>,
) -> Vec<FileEntry> {
    let folder_order = folder_order.into();
    let mut entries = Vec::with_capacity(paths.len());
    for path in paths {
        if !show_hidden && crate::util::display::is_hidden(path) {
            continue;
        }
        if let Some(file_entry) = entry_for_path(path).await {
            if !show_hidden && file_entry.is_hidden() {
                continue;
            }
            entries.push(file_entry);
        }
    }
    sort_entries(&mut entries, &sort_col, &sort_dir, folder_order);
    entries
}

/// Stat a single path and build its [`FileEntry`]. Returns `None` if it can't be read.
/// Mirrors the per-entry logic of [`list_dir`]: metadata is read without following
/// symlinks, so a symlink is classified as `Symlink` even when it points at a dir.
pub async fn entry_for_path(path: &Path) -> Option<FileEntry> {
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    let is_symlink = meta.file_type().is_symlink();

    let name = path.file_name().map_or_else(
        || path.to_string_lossy().to_string(),
        |n| n.to_string_lossy().to_string(),
    );

    let kind = if meta.is_dir() {
        FileKind::Dir
    } else if is_symlink {
        FileKind::Symlink
    } else {
        FileKind::File
    };

    let size = meta.is_file().then_some(meta.len());
    let modified = meta.modified().ok();


    // Watcher deltas must never invoke shell extensions or hydrate placeholders.

    Some(FileEntry::from(fldr_model::file_entry::FileEntryData {
        name: name.into(),
        path: path.to_path_buf(),
        kind,
        size,
        modified,
        _is_hidden: {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.file_attributes() & (0x2 | 0x4) != 0 || crate::util::display::is_hidden(path)
            }
            #[cfg(not(windows))]
            {
                crate::util::display::is_hidden(path)
            }
        },
        _is_symlink: is_symlink,
        archive_root: None,
        recycle_info: None,
    }).with_native_metadata(cached_attributes(Some(&meta)), 0))
}

/// Quick, non-recursive stats for a folder-hover tooltip (Explorer-style): immediate
/// children only, no descent into subfolders. Fast enough to run synchronously from
/// the tooltip closure, on demand, only while actually hovering.
pub struct FolderHoverStats {
    pub created: Option<std::time::SystemTime>,
    pub subfolders: usize,
    pub subfiles: usize,
    pub size: u64,
}

pub fn folder_hover_stats(path: &Path) -> Option<FolderHoverStats> {
    let created = std::fs::metadata(path).ok().and_then(|m| m.created().ok());
    let mut subfolders = 0usize;
    let mut subfiles = 0usize;
    let mut size = 0u64;
    for entry in std::fs::read_dir(path).ok()?.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            subfolders += 1;
        } else if ft.is_file() {
            subfiles += 1;
            size += entry.metadata().map_or(0, |m| m.len());
        }
    }
    Some(FolderHoverStats {
        created,
        subfolders,
        subfiles,
        size,
    })
}

pub fn sort_entries(
    entries: &mut [FileEntry],
    col: &SortColumn,
    dir: &SortDir,
    folder_order: impl Into<FolderOrder>,
) {
    sort_entries_with_sizes(entries, col, dir, folder_order, |entry| {
        if matches!(col, SortColumn::Folders | SortColumn::Files) { None } else { entry.size() }
    });
}

/// Same sort contract, with a read-only folder-size snapshot supplied by the UI.
pub fn sort_entries_with_sizes(
    entries: &mut [FileEntry], col: &SortColumn, dir: &SortDir,
    folder_order: impl Into<FolderOrder>, size: impl Fn(&FileEntry) -> Option<u64>,
) {
    let folder_order = folder_order.into();
    entries.sort_by(|a, b| {
        if folder_order != FolderOrder::Mixed {
            let kind_ord = match (&a.kind(), &b.kind()) {
                (FileKind::Dir, FileKind::Dir) => std::cmp::Ordering::Equal,
                (FileKind::Dir, _) => std::cmp::Ordering::Less,
                (_, FileKind::Dir) => std::cmp::Ordering::Greater,
                _ => std::cmp::Ordering::Equal,
            };
            let kind_ord = if folder_order == FolderOrder::FoldersLast { kind_ord.reverse() } else { kind_ord };
            if kind_ord != std::cmp::Ordering::Equal {
                return kind_ord;
            }
        }

        let ord = match col {
            SortColumn::Name | SortColumn::Kind => std::cmp::Ordering::Equal,
            SortColumn::Size | SortColumn::Folders | SortColumn::Files => size(a).cmp(&size(b)),
            SortColumn::Modified => a.modified.cmp(&b.modified),
            SortColumn::Extension => a.extension().cmp(&b.extension()),
        }
        .then_with(|| natural_cmp(&a.name, &b.name))
        .then_with(|| a.name.cmp(&b.name))
        // Flat View can receive the same basename from several directories in
        // arbitrary worker order. Avoid rebuilding ordinary paths in the sort.
        .then_with(|| match (a.ordinary_child(), b.ordinary_child()) {
            (Some((left, _)), Some((right, _))) => left.cmp(right),
            _ => {
                let (left, right) = (a.path(), b.path());
                left.parent().cmp(&right.parent()).then_with(|| left.cmp(&right))
            }
        });

        if *dir == SortDir::Desc {
            ord.reverse()
        } else {
            ord
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_child_construction_preserves_listing_fields_and_every_sort_order() {
        let fixture = tempfile::tempdir().unwrap();
        for i in 0..270 {
            std::fs::write(fixture.path().join(format!("item-{}.txt", (i * 17) % 270)), [1, 2, 3]).unwrap();
        }
        for name in ["résumé-Σ10", "short", ".hidden-dir"] {
            std::fs::create_dir(fixture.path().join(name)).unwrap();
        }
        for name in [".hidden-file", "Straße2.txt", "STRASSE10.txt", "x9999999999999999999999999", "x10000000000000000000000000"] {
            std::fs::write(fixture.path().join(name), [4]).unwrap();
        }
        let mut reference = Vec::new();
        for item in std::fs::read_dir(fixture.path()).unwrap() {
            reference.push(entry_for_path(&item.unwrap().path()).await.unwrap());
        }
        for hidden in [false, true] {
            for order in FolderOrder::ALL {
                for column in [SortColumn::Name, SortColumn::Kind, SortColumn::Size, SortColumn::Modified, SortColumn::Extension, SortColumn::Folders, SortColumn::Files] {
                    for direction in [SortDir::Asc, SortDir::Desc] {
                        let mut expected: Vec<_> = reference.iter().filter(|entry| hidden || !entry.is_hidden()).cloned().collect();
                        sort_entries(&mut expected, &column, &direction, order);
                        let actual = list_dir(fixture.path(), hidden, column.clone(), direction.clone(), order).await.unwrap();
                        assert_eq!(actual.len(), expected.len());
                        for (actual, expected) in actual.iter().zip(&expected) {
                            assert_eq!(actual.path().as_os_str(), expected.path().as_os_str());
                            assert_eq!(actual.name, expected.name);
                            assert_eq!(actual.kind(), expected.kind());
                            assert_eq!(actual.size(), expected.size());
                            assert_eq!(actual.modified, expected.modified);
                            assert_eq!(actual.is_hidden(), expected.is_hidden());
                            assert_eq!(actual.is_readonly(), expected.is_readonly());
                            assert_eq!(actual.is_cloud_placeholder(), expected.is_cloud_placeholder());
                        }
                    }
                }
            }
        }
        assert!(list_dir(&fixture.path().join("missing"), true, SortColumn::Name, SortDir::Asc, true).await.is_err());
    }

    #[test]
    fn three_folder_orders_respect_ascending_and_descending_sort() {
        use FolderOrder::{FoldersFirst, FoldersLast, Mixed};
        for (order, direction, expected) in [
            (FoldersFirst, SortDir::Asc, ["b-dir", "d-dir", "a-file", "c-file"]),
            (FoldersLast, SortDir::Asc, ["a-file", "c-file", "b-dir", "d-dir"]),
            (Mixed, SortDir::Asc, ["a-file", "b-dir", "c-file", "d-dir"]),
            (FoldersFirst, SortDir::Desc, ["d-dir", "b-dir", "c-file", "a-file"]),
            (FoldersLast, SortDir::Desc, ["c-file", "a-file", "d-dir", "b-dir"]),
            (Mixed, SortDir::Desc, ["d-dir", "c-file", "b-dir", "a-file"]),
        ] {
            let mut entries = vec![entry("c-file", FileKind::File), entry("d-dir", FileKind::Dir),
                entry("a-file", FileKind::File), entry("b-dir", FileKind::Dir)];
            sort_entries(&mut entries, &SortColumn::Name, &direction, order);
            assert_eq!(entries.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(), expected);
        }
    }

    #[tokio::test]
    async fn native_listing_applies_folder_order_to_preview_and_final_batches() {
        let fixture = tempfile::tempdir().unwrap();
        std::fs::create_dir(fixture.path().join("z-folder")).unwrap();
        for index in 0..260 {
            std::fs::write(fixture.path().join(format!("file-{index:03}")), []).unwrap();
        }
        for order in FolderOrder::ALL {
            let preview = std::sync::Arc::new(std::sync::Mutex::new(None));
            let output = preview.clone();
            let final_batch = list_dir_with_preview(fixture.path(), true, SortColumn::Name, SortDir::Asc,
                order, move |batch| *output.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(batch)).await.unwrap();
            let first_batch = preview.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().unwrap();
            assert_eq!(first_batch.len(), 256);
            assert_eq!(final_batch.len(), 261);
            for batch in [&first_batch, &final_batch] {
                let mut sorted = batch.clone();
                sort_entries(&mut sorted, &SortColumn::Name, &SortDir::Asc, order);
                assert_eq!(batch.iter().map(|e| e.path()).collect::<Vec<_>>(), sorted.iter().map(|e| e.path()).collect::<Vec<_>>());
            }
            assert_eq!(final_batch.iter().position(|entry| entry.kind() == FileKind::Dir),
                Some(if order == FolderOrder::FoldersFirst { 0 } else { 260 }));
        }
    }

    #[test]
    fn natural_prefix_matches_full_case_folding_across_digit_and_unicode_boundaries() {
        let names = [
            "", "0", "00", "000", "01", "1", "a", "A", "a1", "A01", "a1z", "a1Z", "a1\u{df}",
            "A1ss", "a01ss", "A1\u{130}", "a1i\u{307}", "a1\u{212a}", "A1k", "A2s",
            "photo.00.001", "photo.0.1", "photo.00.10", "photo.00.2", "Photo.00.02",
            "x18446744073709551616", "X18446744073709551615", "x00018446744073709551616",
            "\u{3a3}2", "\u{3c2}02", "x\u{30a2}10", "x\u{30a2}2", "cafe", "caf\u{e9}",
        ];
        for a in names {
            for b in names {
                assert_eq!(natural_cmp(a, b), folded_natural_cmp(a, b), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn natural_order_handles_u64_overflow_zeros_and_unicode_casefold() {
        use std::cmp::Ordering::{Equal, Less};
        assert_eq!(natural_cmp("file2.txt", "file10.txt"), Less);
        assert_eq!(natural_cmp("file2", "file02"), Less);
        assert_eq!(
            natural_cmp("x18446744073709551615", "x18446744073709551616"),
            Less
        );
        assert_eq!(
            natural_cmp("x9999999999999999999999", "x10000000000000000000000"),
            Less
        );
        assert_eq!(natural_cmp("Straße2", "STRASSE2"), Equal);
        assert_eq!(natural_cmp("Σ1", "ς1"), Equal);
    }

    #[test]
    fn flat_view_equal_names_sort_by_parent_independent_of_arrival_order() {
        let row = |parent: &str| FileEntry::from_directory_child(
            std::ffi::OsStr::new("same.ext"),
            fldr_model::file_entry::EntryDirectory::new(parent.into()),
            FileKind::File, Some(7), None, false,
        );
        for col in [SortColumn::Name, SortColumn::Extension, SortColumn::Size,
                    SortColumn::Modified, SortColumn::Kind, SortColumn::Files, SortColumn::Folders] {
            let mut rows = vec![row("z"), row("a"), row("b")];
            let order = |rows: &[FileEntry]| rows.iter().map(|e| e.path().parent().unwrap().to_owned()).collect::<Vec<_>>();
            let expected = ["a", "b", "z"].map(PathBuf::from);
            sort_entries(&mut rows, &col, &SortDir::Asc, true);
            assert_eq!(order(&rows), expected);
            rows.rotate_left(1);
            sort_entries(&mut rows, &col, &SortDir::Asc, true);
            assert_eq!(order(&rows), expected);
            sort_entries(&mut rows, &col, &SortDir::Desc, true);
            assert_eq!(order(&rows), ["z", "b", "a"].map(PathBuf::from));
        }
    }

    #[test]
    fn descending_natural_sort_keeps_folder_order() {
        let mut entries = vec![
            entry("file2", FileKind::File),
            entry("folder3", FileKind::Dir),
            entry("file10", FileKind::File),
        ];
        sort_entries(&mut entries, &SortColumn::Name, &SortDir::Desc, true);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["folder3", "file10", "file2"]
        );
    }

    fn entry(name: &str, kind: FileKind) -> FileEntry {
        FileEntry::from(fldr_model::file_entry::FileEntryData {
            name: name.into(),
            path: PathBuf::from(name),
            kind,
            size: None,
            modified: None,
            _is_hidden: false,
            _is_symlink: false,
            archive_root: None,
            recycle_info: None,
        })
    }

    #[test]
    fn folder_order_toggle_controls_dir_grouping() {
        let mut entries = vec![
            entry("zeta", FileKind::File),
            entry("alpha", FileKind::File),
            entry("midway", FileKind::Dir),
        ];
        sort_entries(&mut entries, &SortColumn::Name, &SortDir::Asc, true);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["midway", "alpha", "zeta"]);

        sort_entries(&mut entries, &SortColumn::Name, &SortDir::Asc, false);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "midway", "zeta"]);
    }

    #[tokio::test]
    async fn rc2_overlapping_local_requests_and_delayed_offline_provider() {
        use fldr_model::{location::Location, tab::TabState};
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("old.txt"), b"old").unwrap();
        std::fs::write(b.path().join("new.png"), b"new").unwrap();
        let old = Location::Directory(a.path().into());
        let current = Location::Directory(b.path().into());
        let offline = Location::Directory(r"\\offline\share".into());
        let mut pane = TabState::default();
        let mut split = TabState::default();
        split.last_nav_op_id = 9;
        split.listing_origin = Some((9, old.clone()));
        let (release, gate) = tokio::sync::oneshot::channel();
        let path = a.path().to_owned();
        let delayed = tokio::spawn(async move {
            let rows = list_dir(&path, false, SortColumn::Name, SortDir::Asc, true).await.unwrap();
            gate.await.unwrap();
            rows
        });
        pane.last_nav_op_id = 1;
        pane.listing_origin = Some((1, old.clone()));
        tokio::task::yield_now().await;
        pane.begin_navigation();
        pane.last_nav_op_id = 2;
        pane.listing_origin = Some((2, offline.clone()));
        // Hold an unavailable provider's completion until local enumeration finishes.
        let (fail, unavailable) = tokio::sync::oneshot::channel();
        pane.begin_navigation();
        pane.last_nav_op_id = 3;
        pane.listing_origin = Some((3, current.clone()));
        let rows = list_dir(b.path(), false, SortColumn::Name, SortDir::Asc, true).await.unwrap();
        assert!(pane.accepts_listing(3, &current));
        pane.set_entries(rows.into());
        release.send(()).unwrap();
        fail.send((2, std::io::ErrorKind::TimedOut)).unwrap();
        let stale = delayed.await.unwrap();
        assert!(!pane.accepts_listing(1, &current));
        assert!(!pane.accepts_listing(unavailable.await.unwrap().0, &current));
        assert!(split.accepts_listing(9, &old));
        split.set_entries(stale.into());
        pane.selection.selected.insert(0);
        assert_eq!(pane.selected_entries(&fldr_model::settings::ViewMode::Details)[0].path(), b.path().join("new.png"));
        assert_eq!(split.entries[0].path(), a.path().join("old.txt"));
    }

    #[tokio::test]
    async fn listing_cancellation_does_not_publish_partial_success() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..300 {
            std::fs::File::create(dir.path().join(format!("{i}.txt"))).unwrap();
        }
        let mut tab = fldr_model::tab::TabState::default();
        let ticket = tab.start_listing();
        let result = list_dir_with_preview_cancellable(
            dir.path(), true, SortColumn::Name, SortDir::Asc, true, ticket,
            move |first| { assert_eq!(first.len(), 256); tab.cancel_listing(); },
        ).await;
        assert!(result.unwrap_err().is::<ListingCancelled>());
        let mut closed = fldr_model::tab::TabState::default();
        let ticket = closed.start_listing();
        drop(closed);
        let missing = dir.path().join("missing");
        let cancelled = list_dir_with_preview_cancellable(
            &missing, true, SortColumn::Name, SortDir::Asc, true, ticket,
            |_| panic!("cancelled preview"),
        ).await;
        assert!(cancelled.unwrap_err().is::<ListingCancelled>());
        assert!(!list_dir_with_preview(&missing, true, SortColumn::Name, SortDir::Asc,
            true, |_| {}).await.unwrap_err().is::<ListingCancelled>());

        let mut portable = fldr_model::tab::TabState::default();
        let ticket = portable.start_listing();
        let result = list_dir_portable(dir.path(), true, &SortColumn::Name, &SortDir::Asc,
            true.into(), &ticket, Some(move |_: Vec<FileEntry>| portable.cancel_listing()));
        assert!(result.unwrap_err().is::<ListingCancelled>());
    }

    #[tokio::test]
    async fn large_directory_emits_preview_before_full_listing() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..300 {
            std::fs::File::create(dir.path().join(format!("{i:03}.txt"))).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let entries = list_dir_with_preview(
            dir.path(),
            true,
            SortColumn::Name,
            SortDir::Asc,
            true,
            move |preview| tx.send(preview.len()).unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(rx.recv().unwrap(), 256);
        assert_eq!(entries.len(), 300);
    }

    #[tokio::test]
    async fn branch_view_flattens_tree_and_ignores_dir_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub1/sub2")).unwrap();
        std::fs::File::create(root.join("root_file.txt")).unwrap();
        std::fs::File::create(root.join("sub1/file_b.txt")).unwrap();
        std::fs::File::create(root.join("sub1/sub2/file_c.txt")).unwrap();

        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(root, root.join("sub1/loop_link"));
        }

        let entries =
            list_branch_dir_with_preview(root, true, SortColumn::Name, SortDir::Asc, |_| {})
                .await
                .unwrap();

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["file_b.txt", "file_c.txt", "root_file.txt"]);
        assert!(entries.iter().all(|e| !matches!(e.kind(), FileKind::Dir)));
    }

    #[tokio::test]
    async fn branch_view_bounds_previews_and_cancels_mid_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        for i in 0..768 {
            std::fs::File::create(root.join("sub").join(format!("item_{i:03}.txt"))).unwrap();
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let entries = list_branch_dir_with_preview(
            root,
            true,
            SortColumn::Name,
            SortDir::Asc,
            move |preview| {
                let _ = tx.send(preview.len());
            },
        )
        .await
        .unwrap();

        assert_eq!(entries.len(), 768);
        let preview_len = rx.recv().unwrap();
        assert_eq!(preview_len, 256);
        assert!(rx.try_recv().is_err());

        let mut tab = fldr_model::tab::TabState::default();
        let ticket = tab.start_listing();
        let cancelled = list_branch_cancellable(
            root, true, SortColumn::Name, SortDir::Desc, ticket,
            move |_| tab.begin_navigation(), |_, _| {},
        ).await.unwrap_err();
        assert!(cancelled.is::<ListingCancelled>());
    }

    #[tokio::test]
    async fn branch_progress_counts_folders_and_filtered_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        for name in ["a", "sub/b", "sub/.hidden"] {
            std::fs::File::create(root.join(name)).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let rows = list_branch_cancellable(root, false, SortColumn::Name, SortDir::Desc,
            Default::default(), |_| panic!("small listing"), move |n, d| tx.send((n, d)).unwrap()
        ).await.unwrap();
        assert_eq!(rx.iter().last(), Some((2, 2)));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name.as_str(), "b");
    }
}
