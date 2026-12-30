//! Zip creation: compress a selection of files/folders into a new archive.
//! Follows the `ops.rs` contract — progress via `OpProgress`, per-item failures
//! as typed [`OpError`]s in the final `OpComplete`.

use fldr_model::app_state::BgResult;
use fldr_model::ops::{OpError, OpErrorKind};
use fldr_model::pane::TabId;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Compress `sources` (files and/or directories, recursively) into `dest_zip`.
/// Entry names are relative to each source's parent, so extracting reproduces
/// the selected items side by side.
pub async fn compress_to_zip(
    sources: Vec<PathBuf>,
    dest_zip: PathBuf,
    op_id: u64,
    tx: flume::Sender<BgResult>,
    cancel: Arc<AtomicBool>,
    affected_tabs: Vec<TabId>,
) {
    let result = tokio::task::spawn_blocking(move || {
        compress_sync(&sources, &dest_zip, op_id, &tx, &cancel, affected_tabs);
    })
    .await;
    if result.is_err() {
        tracing::error!("compress worker panicked");
    }
}

fn compress_sync(
    sources: &[PathBuf],
    dest_zip: &Path,
    op_id: u64,
    tx: &flume::Sender<BgResult>,
    cancel: &AtomicBool,
    affected_tabs: Vec<TabId>,
) {
    let mut errors: Vec<OpError> = Vec::new();

    // Collect the full file list first so progress has a real total.
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new(); // (abs path, zip entry name)
    let mut dirs: Vec<PathBuf> = Vec::new(); // zip dir entries (keep empty dirs)
    for src in sources {
        let base = src.parent().unwrap_or(Path::new(""));
        collect(src, base, &mut files, &mut dirs, &mut errors, cancel);
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(BgResult::OpComplete {
                id: op_id,
                result: Err(vec![OpError { path: src.clone(), kind: OpErrorKind::Cancelled }]),
                affected_tabs,
            });
            return;
        }
    }
    let total = files.len() as u64;

    // Publish only completed data. A concurrent creator must win and
    // cancellation must never unlink an unrelated file by destination name.
    let parent = dest_zip.parent().unwrap_or(Path::new("."));
    let mut out = match tempfile::NamedTempFile::new_in(parent) {
        Ok(f) => f,
        Err(e) => {
            let _ = tx.send(BgResult::OpComplete {
                id: op_id,
                result: Err(vec![OpError {
                    path: dest_zip.to_path_buf(),
                    kind: super::transfer::io_error_kind(&e),
                }]),
                affected_tabs,
            });
            return;
        }
    };
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(&mut out));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .large_file(true);

    for dir in dirs {
        let name = zip_entry_name(&dir);
        if let Err(error) = zip.add_directory(name, options) {
            errors.push(OpError { path: dir, kind: OpErrorKind::Msg(error.to_string()) });
        }
    }

    let mut cancelled = false;
    let mut buf = vec![0u8; 1 << 20];
    for (i, (abs, rel)) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let _ = tx.send(BgResult::OpProgress {
            id: op_id,
            done: i as u64,
            total,
            bytes_done: 0,
            bytes_total: 0,
            current_file: abs.clone(),
        });
        let mut reader = match open_source(abs) {
            Ok(f) => f,
            Err(e) => {
                errors.push(OpError {
                    path: abs.clone(),
                    kind: super::transfer::io_error_kind(&e),
                });
                continue;
            }
        };
        if let Err(e) = zip.start_file(zip_entry_name(rel), options) {
            errors.push(OpError {
                path: abs.clone(),
                kind: OpErrorKind::Msg(e.to_string()),
            });
            continue;
        }
        loop {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = zip.write_all(&buf[..n]) {
                        errors.push(OpError {
                            path: abs.clone(),
                            kind: OpErrorKind::Msg(e.to_string()),
                        });
                        break;
                    }
                }
                Err(e) => {
                    errors.push(OpError {
                        path: abs.clone(),
                        kind: super::transfer::io_error_kind(&e),
                    });
                    break;
                }
            }
        }
    }

    if let Err(e) = zip.finish().and_then(|mut writer| Ok(writer.flush()?)) {
        errors.push(OpError {
            path: dest_zip.to_path_buf(),
            kind: OpErrorKind::Msg(e.to_string()),
        });
    }
    if cancelled || cancel.load(Ordering::Relaxed) {
        errors.push(OpError { path: PathBuf::new(), kind: OpErrorKind::Cancelled });
    } else if errors.is_empty() {
        if let Err(error) = out.persist_noclobber(dest_zip) {
            errors.push(OpError {
                path: dest_zip.to_path_buf(),
                kind: super::transfer::io_error_kind(&error.error),
            });
        }
    }
    let result = if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    };
    let _ = tx.send(BgResult::OpComplete {
        id: op_id,
        result,
        affected_tabs,
    });
}

fn open_source(path: &Path) -> std::io::Result<std::fs::File> {
    super::transfer_safety::inspect(path)?;
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    super::transfer_safety::ordinary(&file.metadata()?)?;
    Ok(file)
}

/// Recursively gather files (and empty dirs) under `src`, with entry names
/// relative to `base`.
fn collect(
    src: &Path,
    base: &Path,
    files: &mut Vec<(PathBuf, PathBuf)>,
    dirs: &mut Vec<PathBuf>,
    errors: &mut Vec<OpError>,
    cancel: &AtomicBool,
) {
    if cancel.load(Ordering::Relaxed) { return; }
    let rel = src.strip_prefix(base).unwrap_or(src).to_path_buf();
    if rel.components().count() > super::archive::bomb_guard::BombGuard::default().max_depth as usize {
        errors.push(OpError { path: src.to_path_buf(), kind: OpErrorKind::Msg("ZIP nesting limit exceeded".into()) });
        return;
    }
    let metadata = match std::fs::symlink_metadata(src).and_then(|meta| {
        super::transfer_safety::ordinary(&meta)?;
        Ok(meta)
    }) {
        Ok(meta) => meta,
        Err(e) => {
            errors.push(OpError { path: src.to_path_buf(), kind: super::transfer::io_error_kind(&e) });
            return;
        }
    };
    if metadata.is_dir() {
        let rd = match std::fs::read_dir(src) {
            Ok(rd) => rd,
            Err(e) => {
                errors.push(OpError {
                    path: src.to_path_buf(),
                    kind: super::transfer::io_error_kind(&e),
                });
                return;
            }
        };
        let mut any = false;
        for entry in rd {
            if cancel.load(Ordering::Relaxed) { return; }
            any = true;
            match entry {
                Ok(entry) => collect(&entry.path(), base, files, dirs, errors, cancel),
                Err(error) => errors.push(OpError {
                    path: src.to_path_buf(), kind: super::transfer::io_error_kind(&error),
                }),
            }
        }
        if !any {
            dirs.push(rel);
        }
    } else {
        files.push((src.to_path_buf(), rel));
    }
}

/// Zip entry names always use forward slashes.
fn zip_entry_name(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compression_preserves_occupied_destination_and_limits_recursion() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("source");
        let dest = tmp.path().join("occupied.zip");
        std::fs::write(&input, b"data").unwrap();
        std::fs::write(&dest, b"keep").unwrap();
        for cancelled in [false, true] {
            let (tx, rx) = flume::unbounded();
            compress_sync(std::slice::from_ref(&input), &dest, 1, &tx, &AtomicBool::new(cancelled), vec![]);
            assert!(rx.drain().any(|m| matches!(m, BgResult::OpComplete { result: Err(_), .. })));
            assert_eq!(std::fs::read(&dest).unwrap(), b"keep");
        }
        let deep = tmp.path().join("d/".repeat(49));
        let mut errors = Vec::new();
        collect(&deep, tmp.path(), &mut vec![], &mut vec![], &mut errors, &AtomicBool::new(false));
        assert!(matches!(errors[0].kind, OpErrorKind::Msg(_)));
    }

    #[tokio::test]
    async fn compresses_files_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("inner.txt"), "inner").unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello").unwrap();
        let dest = tmp.path().join("out.zip");

        let (tx, rx) = flume::unbounded();
        compress_to_zip(
            vec![tmp.path().join("a.txt"), dir.clone()],
            dest.clone(),
            1,
            tx,
            Arc::new(AtomicBool::new(false)),
            Vec::new(),
        )
        .await;

        let complete = rx
            .drain()
            .find_map(|m| match m {
                BgResult::OpComplete { result, .. } => Some(result),
                _ => None,
            })
            .expect("OpComplete sent");
        assert!(complete.is_ok(), "{complete:?}");

        let file = std::fs::File::open(&dest).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert!(names.contains(&"a.txt".to_string()), "{names:?}");
        assert!(names.contains(&"d/inner.txt".to_string()), "{names:?}");
    }
}
