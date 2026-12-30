//! ZIP archive provider.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::common::{build_synthetic_ancestors, write_new_member, member_path, path_to_dir_key, MAX_BUFFERED_BYTES};
use super::{check_cancel, make_entry, ArchiveProvider, CancelReader, FileVisitor};
use fldr_model::file_entry::FileEntry;

/// Pre-indexed, read-only view of a `.zip` file.
///
/// The central directory is parsed once at construction; subsequent `list()`
/// calls are O(entries in directory) with no disk I/O.
pub struct ZipProvider {
    path: PathBuf,
    /// `inner_dir` (with trailing '/') → direct children entries
    index: HashMap<String, Vec<FileEntry>>,
    members: HashMap<PathBuf, Member>,
}

struct Member {
    index: usize,
    raw: Vec<u8>,
    size: u64,
    crc: u32,
}

fn checked_name<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> Option<PathBuf> {
    entry.enclosed_name()?;
    if entry.is_symlink() || entry.unix_mode().is_some_and(|m| !matches!(m & 0o170000, 0 | 0o040000 | 0o100000)) {
        return None;
    }
    let name = entry.name().ok()?;
    member_path(&name, entry.is_dir())
}

impl ZipProvider {
    pub fn new(path: &Path) -> anyhow::Result<Self> {
        Self::new_cancellable(path, &AtomicBool::new(false))
    }

    pub(super) fn new_cancellable(path: &Path, cancel: &AtomicBool) -> anyhow::Result<Self> {
        check_cancel(cancel)?;
        let file = std::fs::File::open(path)?;
        let mut zip = zip::ZipArchive::new(CancelReader(file, cancel))?;
        let mut index: HashMap<String, Vec<FileEntry>> = HashMap::new();

        anyhow::ensure!(!zip.has_duplicate_names(), "Duplicate ZIP member");
        let mut members = HashMap::new();
        let mut seen = HashSet::new();
        index.entry(String::new()).or_default();

        for i in 0..zip.len() {
            check_cancel(cancel)?;
            let entry = zip.by_index_with_options(i, zip::ZipReadOptions::new().enforce_header_consistency(true))?;
            let Some(inner) = checked_name(&entry) else { continue };
            let key = inner.to_string_lossy().replace('\\', "/");
            if key.starts_with("__MACOSX/") || key.ends_with(".DS_Store") {
                continue;
            }
            anyhow::ensure!(seen.insert(key.to_lowercase()), "Ambiguous ZIP member");
            if !entry.is_dir() {
                members.insert(inner.clone(), Member {
                    index: i, raw: entry.name_raw().to_vec(), size: entry.size(), crc: entry.crc32(),
                });
            }
            let is_dir = entry.is_dir();
            let size = if is_dir { None } else { Some(entry.size()) };
            let name = inner
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }

            let parent_key = inner.parent().map(path_to_dir_key).unwrap_or_default();
            build_synthetic_ancestors(path, &inner, &mut index);

            let file_entry = make_entry(path, inner.clone(), name, is_dir, size);
            let children = index.entry(parent_key).or_default();
            if !is_dir || !children.iter().any(|e| e.path() == inner) {
                children.push(file_entry);
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            index,
            members,
        })
    }

    fn open_member<'a, R: Read + Seek>(
        &self, zip: &'a mut zip::ZipArchive<R>, path: &Path,
    ) -> anyhow::Result<zip::read::ZipFile<'a, R>> {
        let key = path.to_str().and_then(|s| member_path(s, false))
            .ok_or_else(|| anyhow::anyhow!("Invalid ZIP path"))?;
        let member = self.members.get(&key).ok_or_else(|| anyhow::anyhow!("Missing ZIP member"))?;
        let entry = zip.by_index_with_options(
            member.index, zip::ZipReadOptions::new().enforce_header_consistency(true),
        )?;
        anyhow::ensure!(
            !entry.is_dir() && entry.name_raw() == member.raw.as_slice()
                && checked_name(&entry).as_ref() == Some(&key)
                && entry.size() == member.size && entry.crc32() == member.crc,
            "ZIP member changed since listing"
        );
        Ok(entry)
    }
}

impl ArchiveProvider for ZipProvider {
    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>> {
        let key = path_to_dir_key(inner_dir);
        Ok(self.index.get(&key).cloned().unwrap_or_default())
    }

    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&self.path)?)?;
        let entry = self.open_member(&mut zip, inner_path)?;
        let size = entry.size();
        anyhow::ensure!(size <= MAX_BUFFERED_BYTES, "ZIP preview exceeds memory limit");
        let mut buf = Vec::new();
        entry.take(size + 1).read_to_end(&mut buf)?;
        anyhow::ensure!(buf.len() as u64 == size, "ZIP member size mismatch");
        Ok(Box::new(Cursor::new(buf)))
    }

    fn visit_files(
        &self,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        visit: &mut FileVisitor<'_>,
    ) -> anyhow::Result<()> {
        check_cancel(cancel)?;
        let file = std::fs::File::open(&self.path)?;
        let archive = zip::ZipArchive::new(CancelReader(file, cancel));
        check_cancel(cancel)?;
        let mut zip = archive?;
        for path in paths {
            check_cancel(cancel)?;
            let entry = self.open_member(&mut zip, path)?;
            let size = entry.size();
            anyhow::ensure!(size <= super::bomb_guard::BombGuard::default().max_total_bytes, "ZIP entry too large");
            let mut bounded = entry.take(size + 1);
            let result = visit(path, &mut bounded);
            check_cancel(cancel)?;
            result?;
            anyhow::ensure!(bounded.limit() == 1, "ZIP member size mismatch");
        }
        check_cancel(cancel)
    }

    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&self.path)?)?;
        let entry = self.open_member(&mut zip, inner_path)?;
        let size = entry.size();
        anyhow::ensure!(size <= super::bomb_guard::BombGuard::default().max_total_bytes, "ZIP entry too large");
        let mut bounded = entry.take(size + 1);
        write_new_member(dest, &mut bounded, Some(size))
    }

    fn archive_path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn make_test_zip(entries: &[(&str, Option<&str>)]) -> tempfile::NamedTempFile {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let file = std::fs::File::create(tmp.path()).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in entries {
            if let Some(data) = content {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(data.as_bytes()).unwrap();
            } else {
                zip.add_directory(*name, opts).unwrap();
            }
        }
        zip.finish().unwrap();
        tmp
    }

    #[test]
    fn zip_rejects_aliases_links_and_changed_members_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("invalid");
        assert!(write_new_member(&output, &mut &b"too long"[..], Some(2)).is_err());
        assert!(!output.exists());
        let duplicate = make_test_zip(&[("a.txt", Some("a")), ("A.txt", Some("b"))]);
        assert!(ZipProvider::new(duplicate.path()).is_err());
        let tmp = make_test_zip(&[("café.txt", Some("old"))]);
        let provider = ZipProvider::new(tmp.path()).unwrap();
        let dest = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(dest.path(), b"keep").unwrap();
        assert!(provider.extract_to(Path::new("café.txt"), dest.path()).is_err());
        assert_eq!(std::fs::read(dest.path()).unwrap(), b"keep");
        let changed = make_test_zip(&[("café.txt", Some("new"))]);
        std::fs::copy(changed.path(), tmp.path()).unwrap();
        assert!(provider.read_bytes(Path::new("café.txt")).is_err());
        let mut writer = zip::ZipWriter::new(std::fs::File::create(tmp.path()).unwrap());
        writer.add_symlink("link", "other", zip::write::SimpleFileOptions::default()).unwrap();
        drop(writer.finish().unwrap());
        let provider = ZipProvider::new(tmp.path()).unwrap();
        assert!(provider.list(Path::new("")).unwrap().is_empty());
        assert!(provider.read_bytes(Path::new("link")).is_err());
        for bad in ["../x", "a/../x", "a//b", "x:ads", "LPT¹.ext", "CON.txt", "x."] {
            assert!(member_path(bad, false).is_none(), "{bad}");
        }
    }

    #[test]
    fn visit_zip_selection_stops_on_cancel_or_missing_entry() {
        let tmp = make_test_zip(&[("skip", Some("a")), ("sub/b", Some("b")), ("c", Some(""))]);
        let provider = ZipProvider::new(tmp.path()).unwrap();
        let cancel = AtomicBool::new(false);
        let paths = [PathBuf::from("sub/b"), PathBuf::from("c")];
        let mut output = Vec::new();
        let result = provider.visit_files(&paths, &cancel, &mut |path, reader| {
            assert_eq!(path, paths[0]);
            reader.read_to_end(&mut output)?;
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(output, b"b");
        let missing = [PathBuf::from("missing")];
        assert!(provider
            .visit_files(&missing, &AtomicBool::new(false), &mut |_, _| Ok(()))
            .is_err());
    }

    #[test]
    fn subdir_implicit_listed() {
        // Zip created with only files (no explicit dir entries).
        let tmp = make_test_zip(&[
            ("top.txt", Some("hello")),
            ("sub/a.txt", Some("aaa")),
            ("sub/b.txt", Some("bbb")),
            ("sub/deep/c.txt", Some("ccc")),
        ]);
        let prov = ZipProvider::new(tmp.path()).unwrap();

        // Root should show top.txt + sub/
        let root = prov.list(Path::new("")).unwrap();
        let names: Vec<_> = root.iter().map(|e| e.name.as_str()).collect();
        assert!(
            names.contains(&"top.txt"),
            "root missing top.txt: {names:?}"
        );
        assert!(names.contains(&"sub"), "root missing sub/: {names:?}");

        // sub/ should show a.txt, b.txt, deep/
        let sub = prov.list(Path::new("sub")).unwrap();
        let sub_names: Vec<_> = sub.iter().map(|e| e.name.as_str()).collect();
        assert!(
            sub_names.contains(&"a.txt"),
            "sub missing a.txt: {sub_names:?}"
        );
        assert!(
            sub_names.contains(&"b.txt"),
            "sub missing b.txt: {sub_names:?}"
        );
        assert!(
            sub_names.contains(&"deep"),
            "sub missing deep/: {sub_names:?}"
        );

        // sub/deep/ should show c.txt
        let deep = prov.list(Path::new("sub/deep")).unwrap();
        let deep_names: Vec<_> = deep.iter().map(|e| e.name.as_str()).collect();
        assert!(
            deep_names.contains(&"c.txt"),
            "deep missing c.txt: {deep_names:?}"
        );
    }

    #[test]
    fn subdir_explicit_listed() {
        // Zip with explicit directory entries.
        let tmp = make_test_zip(&[
            ("sub/", None),
            ("sub/deep/", None),
            ("sub/a.txt", Some("aaa")),
            ("sub/deep/c.txt", Some("ccc")),
        ]);
        let prov = ZipProvider::new(tmp.path()).unwrap();

        let root = prov.list(Path::new("")).unwrap();
        let root_names: Vec<_> = root.iter().map(|e| e.name.as_str()).collect();
        assert!(
            root_names.contains(&"sub"),
            "root missing sub: {root_names:?}"
        );

        let sub = prov.list(Path::new("sub")).unwrap();
        let sub_names: Vec<_> = sub.iter().map(|e| e.name.as_str()).collect();
        assert!(
            sub_names.contains(&"a.txt"),
            "sub missing a.txt: {sub_names:?}"
        );
        assert!(
            sub_names.contains(&"deep"),
            "sub missing deep: {sub_names:?}"
        );

        let deep = prov.list(Path::new("sub/deep")).unwrap();
        let deep_names: Vec<_> = deep.iter().map(|e| e.name.as_str()).collect();
        assert!(
            deep_names.contains(&"c.txt"),
            "deep missing c.txt: {deep_names:?}"
        );
    }
}
