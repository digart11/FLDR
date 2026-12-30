//! Shared helpers for all archive backends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fldr_model::file_entry::FileEntry;

use super::make_entry;

/// Keep one portable spelling throughout listing, preview and extraction.
/// Do not silently collapse traversal, device names or alternate streams.
pub(super) fn member_path(name: &str, directory: bool) -> Option<PathBuf> {
    let name = name.replace('\\', "/");
    let name = if directory { name.strip_suffix('/').unwrap_or(&name) } else { &name };
    if name.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return None;
    }
    let path = Path::new(name);
    if path.components().count() > super::bomb_guard::BombGuard::default().max_depth as usize
        || super::sanitize::sanitize_inner_path(path)?.as_path() != path
    {
        return None;
    }
    Some(path.to_path_buf())
}

// Only APIs that return an in-memory buffer need this ceiling. ZIP extraction
// streams separately under the planner's larger on-disk budget.
pub(super) const MAX_BUFFERED_BYTES: u64 = 256 * 1024 * 1024;

/// Convert a path to an index key: empty string for root, `"dir/"` otherwise.
pub(super) fn path_to_dir_key(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        String::new()
    } else {
        format!("{s}/")
    }
}

/// Ensure every ancestor directory of `inner` exists in `index` and has a
/// synthetic `Dir` entry in its parent's listing.
///
/// Required for archives that omit explicit directory entries (many ZIP
/// creators, Python zipfile, 7-Zip, etc.).
pub(super) fn build_synthetic_ancestors(
    archive_path: &Path,
    inner: &Path,
    index: &mut HashMap<String, Vec<FileEntry>>,
) {
    let mut cur = PathBuf::new();
    for comp in inner.parent().into_iter().flat_map(|p| p.components()) {
        let prev = cur.clone();
        cur.push(comp);
        let k = path_to_dir_key(&cur);
        if !index.contains_key(&k) {
            index.entry(k).or_default();
            let dir_name = cur
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !dir_name.is_empty() {
                let prev_key = path_to_dir_key(&prev);
                let synthetic = make_entry(archive_path, cur.clone(), dir_name.clone(), true, None);
                let parent_list = index.entry(prev_key).or_default();
                if !parent_list.iter().any(|e| e.name == dir_name) {
                    parent_list.push(synthetic);
                }
            }
        }
    }
}

/// Create `dest`'s parent directory tree (no-op if it already exists).
pub(super) fn ensure_parent_dir(dest: &Path) -> anyhow::Result<()> {
    if let Some(parent) = dest.parent() {
        #[allow(clippy::disallowed_methods)]
        // reason: trait is sync; runs under spawn_blocking
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// A failed decode leaves no visible destination and a raced-in file wins.
pub(super) fn write_new_member(
    dest: &Path, reader: &mut dyn std::io::Read, expected_size: Option<u64>,
) -> anyhow::Result<()> {
    ensure_parent_dir(dest)?;
    let parent = dest.parent().unwrap_or(Path::new("."));
    let mut out = tempfile::NamedTempFile::new_in(parent)?;
    let written = std::io::copy(reader, &mut out)?;
    anyhow::ensure!(expected_size.is_none_or(|size| size == written), "Member size mismatch");
    out.persist_noclobber(dest)?;
    Ok(())
}

/// Write `data` to `dest`, creating parent directories as needed.
#[cfg(any(feature = "rar", feature = "sevenz"))]
pub(super) fn write_to_dest(dest: &Path, data: &[u8]) -> anyhow::Result<()> {
    ensure_parent_dir(dest)?;
    #[allow(clippy::disallowed_methods)] // reason: trait is sync; runs under spawn_blocking
    std::fs::write(dest, data)?;
    Ok(())
}
