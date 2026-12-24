//! Extraction planning and streaming. This module runs on a blocking worker.
//! The archive defines read order. Only the planner chooses output names.
use anyhow::{anyhow, bail, Context as _, Result};
use fldr_core::fs::archive::{
    bomb_guard::BombGuard, open_for_extraction_cancellable, sanitize::sanitize_inner_path,
    ArchiveError, ArchiveProvider,
};
use fldr_core::fs::transfer::unique_target;
use fldr_model::app_state::BgResult;
use fldr_model::file_entry::{FileEntry, FileKind};
use fldr_model::ops::{OpError, OpErrorKind};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) fn title(archive: &Path) -> String {
    let mut stem = archive
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if stem.len() > 4 && stem.to_ascii_lowercase().ends_with(".tar") {
        stem.truncate(stem.len() - 4);
    }
    stem
}

fn checkpoint(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ArchiveError::Cancelled.into());
    }
    Ok(())
}

struct Progress<'a> {
    sink: Option<(&'a flume::Sender<BgResult>, u64)>,
    archive: String,
    total: Option<u64>,
    bytes_total: Option<u64>,
    done: u64,
    bytes_done: u64,
    last: Instant,
}

impl<'a> Progress<'a> {
    fn new(archive: String, sink: Option<(&'a flume::Sender<BgResult>, u64)>) -> Self {
        Self {
            archive,
            sink,
            total: None,
            bytes_total: None,
            done: 0,
            bytes_done: 0,
            last: Instant::now(),
        }
    }

    fn publish(&mut self, current: &Path, force: bool) {
        let Some((tx, id)) = self.sink else { return };
        if !force && self.last.elapsed() < Duration::from_millis(80) {
            return;
        }
        self.last = Instant::now();
        let _ = tx.send(BgResult::ExtractionProgress {
            id,
            archive: self.archive.clone(),
            preparing: self.total.is_none(),
            done: self.done,
            total: self.total,
            bytes_done: self.bytes_done,
            bytes_total: self.bytes_total,
            current_file: PathBuf::from(current.file_name().unwrap_or_default()),
        });
    }
}

pub(super) fn run(
    items: Vec<(PathBuf, PathBuf)>,
    dest: &Path,
    to_folder: bool,
    cancel: &AtomicBool,
    id: u64,
    tx: &flume::Sender<BgResult>,
) -> Result<(), Vec<OpError>> {
    // Preserve selection order and open each archive only once. Totals are for
    // the named archive so the first can start before inspecting the next.
    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut indexes = HashMap::new();
    for (archive, inner) in items {
        let index = *indexes.entry(archive.clone()).or_insert_with(|| {
            groups.push((archive, Vec::new()));
            groups.len() - 1
        });
        groups[index].1.push(inner);
    }
    let mut failures = Vec::new();
    let mut completed_files = 0u64;
    let mut processed_bytes = 0u64;
    let multiple = groups.len() > 1;
    for (path, selected) in groups {
        let mut progress = Progress::new(title(&path), Some((tx, id)));
        progress.publish(Path::new(""), true);
        let result = (|| -> Result<()> {
            checkpoint(cancel)?;
            let provider = open_for_extraction_cancellable(&path, cancel)?;
            let mut plan = Plan::new(dest);
            plan.inspect(
                provider.as_ref(),
                &selected,
                to_folder,
                None,
                cancel,
                &mut progress,
            )?;
            plan.extract(provider.as_ref(), cancel, &mut progress)
        })();
        completed_files = completed_files.saturating_add(progress.done);
        processed_bytes = processed_bytes.saturating_add(progress.bytes_done);
        if let Err(error) = result {
            if matches!(
                error.downcast_ref::<ArchiveError>(),
                Some(ArchiveError::Cancelled)
            ) {
                progress.done = completed_files;
                progress.bytes_done = processed_bytes;
                if multiple {
                    progress.total = None;
                }
                progress.bytes_total = None;
                progress.publish(Path::new(""), true);
                failures.push(OpError {
                    path,
                    kind: OpErrorKind::Cancelled,
                });
                break;
            }
            tracing::error!(
                id,
                files = progress.done,
                bytes = progress.bytes_done,
                "Extraction failed: {error:#}"
            );
            if failures.len() < 3 {
                failures.push(OpError {
                    path,
                    kind: OpErrorKind::Msg(if error.to_string() == "PasswordRequired" {
                        "This archive requires a password. Open it with an extractor that supports password entry.".into()
                    } else {
                        format!("{error:#}")
                    }),
                });
            }
        } else {
            tracing::info!(
                id,
                files = progress.done,
                bytes = progress.bytes_done,
                "Extraction complete"
            );
        }
    }
    if failures.is_empty() {
        if multiple {
            // The final notice summarizes the selection, not just its last archive.
            let _ = tx.send(BgResult::ExtractionProgress {
                id,
                archive: String::new(),
                preparing: false,
                done: completed_files,
                total: Some(completed_files),
                bytes_done: processed_bytes,
                bytes_total: Some(processed_bytes),
                current_file: PathBuf::new(),
            });
        }
        Ok(())
    } else {
        Err(failures)
    }
}

fn safe_name(inner: &Path) -> Result<OsString> {
    if inner.components().count() > BombGuard::default().max_depth as usize {
        bail!(
            "{}",
            rust_i18n::t!("fs_sync_zip_bomb", path = inner.display())
        );
    }
    sanitize_inner_path(inner)
        .and_then(|p| p.file_name().map(OsString::from))
        .ok_or_else(|| {
            anyhow!(
                "{}",
                rust_i18n::t!("archive_unsafe_path", path = inner.display())
            )
        })
}

pub(crate) fn archive_target(
    dest: &Path,
    inner: &Path,
    errors: &mut Vec<String>,
) -> Option<PathBuf> {
    match safe_name(inner) {
        Ok(name) => Some(unique_target(dest, &name)),
        Err(e) => {
            errors.push(e.to_string());
            None
        }
    }
}

// Parent indices refer only to directories we create ourselves. Do not join a
// raw archive path to the destination, merge with an existing tree or overwrite.
struct Target {
    parent: usize,
    name: OsString,
    exact: bool,
}

impl Target {
    fn resolve(&self, directories: &[PathBuf]) -> PathBuf {
        let dir = &directories[self.parent];
        if self.exact {
            dir.join(&self.name)
        } else {
            unique_target(dir, &self.name)
        }
    }
}

struct Plan {
    root: PathBuf,
    directories: Vec<Target>,
    paths: Vec<PathBuf>,
    files: HashMap<PathBuf, (Target, Option<u64>)>,
    guard: BombGuard,
}

impl Plan {
    fn new(dest: &Path) -> Self {
        Self {
            root: dest.into(),
            directories: Vec::new(),
            paths: Vec::new(),
            files: HashMap::new(),
            guard: BombGuard::default(),
        }
    }

    fn inspect(
        &mut self,
        provider: &dyn ArchiveProvider,
        selected: &[PathBuf],
        to_folder: bool,
        exact: Option<&Path>,
        cancel: &AtomicBool,
        progress: &mut Progress<'_>,
    ) -> Result<()> {
        let mut parents = HashMap::new();
        let mut pending = Vec::new();
        for inner in selected {
            checkpoint(cancel)?;
            let root = inner.as_os_str().is_empty();
            if root && !to_folder && exact.is_none() {
                pending.push((inner.clone(), 0));
                continue;
            }
            let name = if root {
                safe_name(Path::new(&progress.archive))?
            } else {
                safe_name(inner)?
            };
            let target = Target {
                parent: 0,
                name: exact.and_then(Path::file_name).map_or(name, OsString::from),
                exact: exact.is_some(),
            };
            if root {
                self.directories.push(target);
                pending.push((inner.clone(), self.directories.len()));
                continue;
            }
            let parent = inner.parent().context("Missing archive parent")?;
            if !parents.contains_key(parent) {
                let mut entries = HashMap::<PathBuf, Option<FileEntry>>::new();
                for child in provider.list(parent)? {
                    checkpoint(cancel)?;
                    let key = child.path();
                    entries
                        .entry(key)
                        .and_modify(|previous| {
                            // A provider may synthesize a directory before listing its
                            // explicit record. Only repeated directories are unambiguous.
                            if child.kind() != FileKind::Dir
                                || !previous.as_ref().is_some_and(|e| e.kind() == FileKind::Dir)
                            {
                                *previous = None;
                            }
                        })
                        .or_insert(Some(child));
                }
                parents.insert(parent.to_owned(), entries);
            }
            let entry = parents[parent]
                .get(inner)
                .with_context(|| format!("Archive entry missing: {}", inner.display()))?
                .as_ref()
                .with_context(|| format!("Ambiguous duplicate entry: {}", inner.display()))?;
            self.add(entry, inner.clone(), target, &mut pending)?;
        }
        let mut listed = HashSet::new();
        while let Some((inner, parent)) = pending.pop() {
            checkpoint(cancel)?;
            if !listed.insert(inner.clone()) {
                continue;
            }
            let children = provider
                .list(&inner)
                .with_context(|| format!("Could not inspect {}", inner.display()))?;
            let mut kinds = HashMap::new();
            for child in children {
                checkpoint(cancel)?;
                let path = child.path();
                if path.parent() != Some(&inner) {
                    bail!(
                        "{}",
                        rust_i18n::t!("archive_unsafe_path", path = path.display())
                    );
                }
                if let Some(previous) = kinds.insert(path.clone(), child.kind()) {
                    if previous == FileKind::Dir && child.kind() == FileKind::Dir {
                        continue;
                    }
                    bail!("Ambiguous duplicate entry: {}", path.display());
                }
                progress.publish(&path, false);
                let target = Target {
                    parent,
                    name: safe_name(&path)?,
                    exact: false,
                };
                self.add(&child, path, target, &mut pending)?;
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        entry: &FileEntry,
        path: PathBuf,
        target: Target,
        pending: &mut Vec<(PathBuf, usize)>,
    ) -> Result<()> {
        self.guard
            .check_entry(0, path.components().count() as u32)?;
        if entry.kind() == FileKind::Dir {
            self.directories.push(target);
            pending.push((path, self.directories.len()));
        } else {
            if self
                .files
                .insert(path.clone(), (target, entry.size()))
                .is_some()
            {
                bail!("Ambiguous duplicate entry: {}", path.display());
            }
            self.paths.push(path);
        }
        Ok(())
    }

    fn extract(
        mut self,
        provider: &dyn ArchiveProvider,
        cancel: &AtomicBool,
        progress: &mut Progress<'_>,
    ) -> Result<()> {
        checkpoint(cancel)?;
        let mut dirs = vec![self.root];
        for target in self.directories {
            checkpoint(cancel)?;
            let output = target.resolve(&dirs);
            std::fs::create_dir(&output).map_err(|e| {
                anyhow!(
                    "{}",
                    rust_i18n::t!("fs_sync_create_err", path = output.display(), e = e)
                )
            })?;
            progress.publish(&output, false);
            dirs.push(output);
        }

        checkpoint(cancel)?;
        progress.total = Some(self.paths.len() as u64);
        progress.bytes_total = self
            .files
            .values()
            .try_fold(0u64, |sum, (_, n)| sum.checked_add((*n)?));
        // The decoder may need to skip a substantial solid prefix before
        // delivering the first selected member. Keep the preparation indicator
        // active until that visitor actually runs.
        let mut buffer = vec![0u8; 64 * 1024];
        provider.visit_files(&self.paths, cancel, &mut |inner, reader| {
            checkpoint(cancel)?;
            let (target, size) = self
                .files
                .remove(inner)
                .with_context(|| format!("Unexpected archive member: {}", inner.display()))?;
            let output = target.resolve(&dirs);
            progress.publish(inner, progress.done == 0);
            let mut partial = PartialOutput::create(&output)?;
            let mut written = 0u64;
            loop {
                checkpoint(cancel)?;
                let read = reader.read(&mut buffer);
                checkpoint(cancel)?;
                let count = read.map_err(|e| {
                    anyhow!(
                        "{}",
                        rust_i18n::t!("fs_sync_read_err", path = inner.display(), e = e)
                    )
                })?;
                if count == 0 {
                    break;
                }
                written += count as u64;
                if size.is_some_and(|expected| written > expected) {
                    bail!("Archive size mismatch for {}", inner.display());
                }
                self.guard.check_chunk(count as u64).map_err(|_| {
                    anyhow!(
                        "{}",
                        rust_i18n::t!("fs_sync_zip_bomb", path = inner.display())
                    )
                })?;
                partial.write(&buffer[..count])?;
                progress.bytes_done += count as u64;
                progress.publish(inner, false);
            }
            if let Some(expected) = size {
                if written != expected {
                    bail!(
                        "Incomplete {} ({} of {} bytes)",
                        inner.display(),
                        written,
                        expected
                    );
                }
            }
            checkpoint(cancel)?;
            partial.finish();
            progress.done += 1;
            progress.publish(inner, false);
            Ok(())
        })?;
        checkpoint(cancel)?;
        if let Some(path) = self.files.keys().next() {
            bail!("Archive did not return {}", path.display());
        }
        progress.publish(Path::new(""), true);
        Ok(())
    }
}

// Cleanup is armed only after exclusive creation. A read or write error,
// cancellation or unwind removes the unfinished member, never completed files.
struct PartialOutput<'a> {
    path: &'a Path,
    file: Option<std::fs::File>,
}

impl<'a> PartialOutput<'a> {
    fn create(path: &'a Path) -> Result<Self> {
        let file = std::fs::File::create_new(path).map_err(|e| {
            anyhow!(
                "{}",
                rust_i18n::t!("fs_sync_create_err", path = path.display(), e = e)
            )
        })?;
        Ok(Self {
            path,
            file: Some(file),
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .as_mut()
            .context("Output is closed")?
            .write_all(bytes)
            .map_err(|e| {
                anyhow!(
                    "{}",
                    rust_i18n::t!("fs_sync_write_err", path = self.path.display(), e = e)
                )
            })
    }

    fn finish(mut self) {
        drop(self.file.take());
    }
}

impl Drop for PartialOutput<'_> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            drop(file);
            #[allow(clippy::disallowed_methods)]
            if let Err(e) = std::fs::remove_file(self.path) {
                tracing::warn!(path = %self.path.display(), "Cannot remove incomplete member: {e}");
            }
        }
    }
}

/// External drag staging uses the same strict extraction path without a popup.
pub(crate) fn extract_entry_recursive(
    provider: &dyn ArchiveProvider,
    inner: &Path,
    dest_path: &Path,
    cancel: &AtomicBool,
    errors: &mut Vec<String>,
) -> u64 {
    let mut progress = Progress::new(title(provider.archive_path()), None);
    let result = (|| -> Result<()> {
        let mut plan = Plan::new(
            dest_path
                .parent()
                .context("Missing extraction destination")?,
        );
        plan.inspect(
            provider,
            &[inner.to_path_buf()],
            false,
            Some(dest_path),
            cancel,
            &mut progress,
        )?;
        plan.extract(provider, cancel, &mut progress)
    })();
    if let Err(e) = result {
        errors.push(format!("{e:#}"));
    }
    progress.bytes_done
}

#[cfg(test)]
mod tests {
    use super::*;
    use fldr_model::file_entry::FileEntryData;
    use std::io::{Cursor, Read};

    struct Fixture {
        cancel: std::sync::Arc<AtomicBool>,
        interrupt: bool,
        size: Option<u64>,
        duplicate: Option<FileKind>,
    }

    struct Interrupt<'a>(&'a AtomicBool);
    impl Read for Interrupt<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.store(true, Ordering::Relaxed);
            buffer[0] = 1;
            Ok(1)
        }
    }

    impl ArchiveProvider for Fixture {
        fn list(&self, inner: &Path) -> Result<Vec<FileEntry>> {
            if !inner.as_os_str().is_empty() {
                return Ok(Vec::new());
            }
            let entry = |name: &str, kind, size| {
                FileEntry::from(FileEntryData {
                    name: name.into(),
                    path: name.into(),
                    kind,
                    size,
                    modified: None,
                    _is_hidden: false,
                    _is_symlink: false,
                    archive_root: Some(self.archive_path().into()),
                    recycle_info: None,
                })
            };
            let mut entries = vec![
                entry("empty", FileKind::Dir, None),
                entry("empty", FileKind::Dir, None),
                entry("sample", FileKind::File, self.size),
            ];
            if let Some(kind) = self.duplicate.clone() {
                entries.push(entry("sample", kind, self.size));
            }
            Ok(entries)
        }
        fn read_bytes(&self, _: &Path) -> Result<Box<dyn Read + Send>> {
            Ok(Box::new(Cursor::new(b"abc")))
        }
        fn visit_files(
            &self,
            paths: &[PathBuf],
            _: &AtomicBool,
            visit: &mut fldr_core::fs::archive::FileVisitor<'_>,
        ) -> Result<()> {
            assert_eq!(paths, &[PathBuf::from("sample")]);
            if self.interrupt {
                visit(&paths[0], &mut Interrupt(&self.cancel))
            } else {
                let mut reader = self.read_bytes(&paths[0])?;
                visit(&paths[0], reader.as_mut())
            }
        }
        fn extract_to(&self, _: &Path, _: &Path) -> Result<()> {
            unreachable!()
        }
        fn archive_path(&self) -> &Path {
            Path::new("test.7z")
        }
    }

    #[test]
    fn rejects_ambiguous_members_before_creating_any_output() {
        for kind in [FileKind::Dir, FileKind::File] {
            let mock = Fixture {
                size: Some(3),
                interrupt: false,
                duplicate: Some(kind),
                cancel: std::sync::Arc::new(AtomicBool::new(false)),
            };
            for selected in [PathBuf::new(), PathBuf::from("sample")] {
                let mut progress = Progress::new(title(mock.archive_path()), None);
                let mut plan = Plan::new(Path::new("."));
                let error = plan
                    .inspect(&mock, &[selected], false, None, &mock.cancel, &mut progress)
                    .unwrap_err();
                assert!(error.to_string().contains("Ambiguous duplicate"));
            }
        }
    }

    #[test]
    fn totals_cleanup_and_collisions_are_based_on_completed_members() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("fldr-extraction-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sample"), b"existing").unwrap();
        for (i, (size, interrupt)) in [
            (Some(3), false),
            (None, false),
            (Some(4), false),
            (Some(3), true),
        ]
        .into_iter()
        .enumerate()
        {
            let mock = Fixture {
                size,
                interrupt,
                duplicate: None,
                cancel: std::sync::Arc::new(AtomicBool::new(false)),
            };
            let (tx, rx) = flume::unbounded();
            let mut progress = Progress::new(title(mock.archive_path()), Some((&tx, 9)));
            let mut plan = Plan::new(&root);
            plan.inspect(
                &mock,
                &[PathBuf::new()],
                false,
                None,
                &mock.cancel,
                &mut progress,
            )
            .unwrap();
            let result = plan.extract(&mock, &mock.cancel, &mut progress);
            assert_eq!(progress.total, Some(1));
            assert_eq!(progress.bytes_total, size);
            assert_eq!(std::fs::read(root.join("sample")).unwrap(), b"existing");
            if i < 2 {
                result.unwrap();
                assert!(matches!(
                    rx.try_iter().last(),
                    Some(BgResult::ExtractionProgress {
                        done: 1,
                        total: Some(1),
                        bytes_done: 3,
                        preparing: false,
                        ..
                    })
                ));
                let name = root.join("sample (1)");
                assert_eq!(std::fs::read(&name).unwrap(), b"abc");
                std::fs::remove_file(name).unwrap();
            } else {
                let error = result.unwrap_err();
                assert_eq!(progress.done, 0);
                assert!(!root.join("sample (1)").exists());
                if interrupt {
                    assert!(matches!(
                        error.downcast_ref::<ArchiveError>(),
                        Some(ArchiveError::Cancelled)
                    ));
                } else {
                    assert!(error.to_string().contains("Incomplete"));
                }
            }
            std::fs::remove_dir(root.join("empty")).unwrap();
        }
        assert!(safe_name(Path::new("../escape")).is_err());
        assert!(safe_name(Path::new("C:/escape")).is_err());
        assert_eq!(title(Path::new("photos.tar.gz")), "photos");
        std::fs::remove_file(root.join("sample")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
