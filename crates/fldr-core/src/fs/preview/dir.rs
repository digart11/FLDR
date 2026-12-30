use std::{collections::BTreeSet, ffi::OsString, path::Path};

use fldr_model::preview_cache::{DirPreviewEntry, PreviewResult, DIR_PREVIEW_LIMIT};

/// The sequence preserves the old stable sort for equal folded names. Keep
/// native names until display so lossy labels never become filesystem paths.
#[derive(Default)]
struct Sample {
    first: BTreeSet<(bool, String, usize, OsString, u64)>,
    count: usize,
    bytes: u64,
}

impl Sample {
    fn add(&mut self, name: OsString, directory: bool, size: u64) {
        self.count += 1;
        if !directory {
            self.bytes = self.bytes.saturating_add(size);
        }
        if self.first.len() == DIR_PREVIEW_LIMIT
            && !directory
            && self.first.last().is_some_and(|last| !last.0)
        {
            return;
        }
        let entry = (!directory, name.to_string_lossy().to_lowercase(), self.count, name, size);
        if self.first.len() == DIR_PREVIEW_LIMIT {
            if self.first.last().is_some_and(|last| last <= &entry) {
                return;
            }
            self.first.pop_last();
        }
        self.first.insert(entry);
    }

    fn finish(self, root: &Path) -> PreviewResult {
        let entries = self.first.into_iter().map(|(file, _, _, name, bytes)| {
            let path = root.join(&name);
            DirPreviewEntry {
                name: name.to_string_lossy().into_owned(),
                extension: if file {
                    path.extension().and_then(|e| e.to_str()).map(str::to_lowercase)
                } else { None },
                path,
                is_dir: !file,
                size: file.then_some(bytes),
            }
        }).collect();
        PreviewResult::Dir { entries, total_count: self.count, total_size: self.bytes }
    }
}

fn sample(path: &Path, cancelled: impl Fn() -> bool) -> std::io::Result<PreviewResult> {
    let mut rows = Sample::default();
    #[cfg(windows)]
    {
        let result = fldr_win_space::directory::enumerate_while(path, |entry| {
            rows.add(entry.name, entry.attributes & 0x10 != 0, entry.size);
            !cancelled()
        });
        if result.is_ok() || rows.count != 0 {
            // Never publish incomplete counts following a failed page.
            result?;
            return Ok(rows.finish(path));
        }
    }
    // Some providers do not support the native record format. DirEntry
    // metadata describes the entry itself and does not follow a link.
    for entry in std::fs::read_dir(path)? {
        if cancelled() {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let entry = entry?;
        let meta = entry.metadata()?;
        rows.add(entry.file_name(), meta.is_dir(), meta.len());
    }
    Ok(rows.finish(path))
}

pub(super) async fn preview_dir(path: &Path) -> PreviewResult {
    let path = path.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let result = sample(&path, || tx.is_closed());
        let _ = tx.send(result);
    });
    match rx.await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => PreviewResult::Error(format!("Directory preview incomplete ({e})")),
        Err(e) => PreviewResult::Error(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_selection_matches_full_stable_sort_and_includes_all_direct_bytes() {
        let mut rows = Sample::default();
        let mut all = vec![];
        for n in (0..10_000).rev() {
            let name = format!("{}{:04}.TXT", if n % 2 == 0 { "B" } else { "b" }, n / 2);
            let dir = n % 151 == 0;
            all.push((dir, name.clone()));
            rows.add(name.into(), dir, 7);
            assert!(rows.first.len() <= DIR_PREVIEW_LIMIT);
        }
        all.sort_by_key(|(dir, name)| (!*dir, name.to_lowercase()));
        let PreviewResult::Dir { entries, total_count, total_size } = rows.finish(Path::new("p")) else {panic!()};
        assert_eq!(total_count, 10_000);
        assert_eq!(total_size, all.iter().filter(|(dir, _)| !dir).count() as u64 * 7);
        assert_eq!(entries.len(), DIR_PREVIEW_LIMIT);
        for (got, (dir, name)) in entries.iter().zip(all) {
            assert_eq!(got.is_dir, dir);
            assert_eq!(got.name, name);
            if !dir { assert_eq!(got.extension.as_deref(), Some("txt")); }
        }
    }

    #[tokio::test]
    async fn directory_summary_counts_only_immediate_children() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        std::fs::create_dir(path.join("child")).unwrap();
        std::fs::write(path.join("child/hidden.txt"), b"abcdef").unwrap();
        std::fs::write(path.join("example.txt"), b"abc").unwrap();
        let PreviewResult::Dir { entries, total_count, total_size } = preview_dir(path).await else { panic!() };
        assert_eq!((total_count, total_size), (2, 3));
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].size, Some(3));
    }
}
