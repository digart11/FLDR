//! Local-only snapshot persistence. All callers must use a background worker.
use fldr_model::folder_stats::{DiskCache, CACHE_CAPACITY};
use std::{io::Read, path::{Path, PathBuf}};
static SNAPSHOT_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Atomic cache replacement must not schedule another write or an automatic
/// calculation of the cache's ancestors. The worker publishes its path once.
pub fn writer_event(path: &Path) -> bool {
    SNAPSHOT_PATH.get().is_some_and(|snapshot| is_snapshot_event(snapshot, path))
}

fn is_snapshot_event(snapshot: &Path, event: &Path) -> bool {
    let event = fldr_model::folder_stats::key(event);
    event == snapshot || snapshot.parent() == Some(event.as_path())
        || (event.parent() == snapshot.parent() && event.file_name().and_then(|s|s.to_str())
            .is_some_and(|s| s.starts_with(".fldr-") && s.ends_with(".tmp")))
}

pub const MAX_BYTES: u64 = 8 * 1024 * 1024;
pub fn path() -> Option<PathBuf> {
    // No cwd fallback: never put runtime data in the synchronized source tree.
    crate::util::config::benchmark_root().or_else(|| dirs::data_local_dir().map(|p| p.join("FLDR")))
        .map(|p| p.join("Cache").join("folder-statistics-v1.json"))
}
pub fn load(path: &Path) -> Option<DiskCache> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES { return None; }
    let cache: DiskCache = serde_json::from_slice(&bytes).ok()?;
    (cache.version == 1 && cache.entries.len() <= CACHE_CAPACITY).then_some(cache)
}
pub fn save(path: &Path, cache: &DiskCache) -> anyhow::Result<()> {
    save_changed(path, cache).map(|_| ())
}

// Compare in the writer, never on the UI thread. A cache can disappear while
// the application is running, so compare with the actual file, not an old hash.
fn save_changed(path: &Path, cache: &DiskCache) -> anyhow::Result<bool> {
    let bytes = serde_json::to_vec(cache)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_BYTES, "folder statistics snapshot exceeds disk limit");
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && cache.entries.is_empty() => return Ok(false),
        Ok(meta) if meta.is_file() && meta.len() == bytes.len() as u64 => {
            #[cfg(windows)]
            let local = {
                use std::os::windows::fs::MetadataExt;
                // Do not follow a reparse point or recall offline content.
                meta.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) == 0
            };
            #[cfg(not(windows))]
            let local = true;
            if local {
                if let Ok(file) = std::fs::File::open(path) {
                    let mut old = Vec::with_capacity(bytes.len());
                    if file.take(bytes.len() as u64 + 1).read_to_end(&mut old).is_ok() && old == bytes {
                        return Ok(false);
                    }
                }
            }
        }
        _ => {}
    }
    crate::util::config::write_atomic(path, &bytes)?;
    Ok(true)
}

#[test]
fn equal_statistics_snapshot_skips_replacement_but_a_clear_persists() {
    let home = tempfile::tempdir().unwrap();
    let p = home.path().join("snapshot.json");
    let cache = DiskCache { version: 1, entries: Vec::new() };
    assert!(!save_changed(&p, &cache).unwrap());
    assert!(!p.exists());
    std::fs::write(&p, b"older cache").unwrap();
    assert!(save_changed(&p, &cache).unwrap());
    assert!(!save_changed(&p, &cache).unwrap());
    assert!(load(&p).unwrap().entries.is_empty());
}

/// Same snapshot writer, with an optional acknowledgement for orderly exit.
pub struct WriteRequest {
    pub source: u64,
    pub snapshot: DiskCache,
    pub ack: Option<flume::Sender<Result<(), String>>>,
}
impl WriteRequest {
    pub fn snapshot(snapshot: DiskCache) -> Self { Self::for_window(0, snapshot) }
    pub fn for_window(source: u64, snapshot: DiskCache) -> Self { Self { source, snapshot, ack: None } }
}
pub fn writer_loop(path: Option<PathBuf>, rx: flume::Receiver<WriteRequest>) {
    if let Some(path) = &path { let _ = SNAPSHOT_PATH.set(fldr_model::folder_stats::key(path)); }
    let mut entries: Vec<(u64, fldr_model::folder_stats::DiskEntry)> = Vec::new();
    while let Ok(request) = rx.recv() {
        let mut acks = Vec::new();
        for mut request in std::iter::once(request).chain(rx.try_iter()) {
            if let Some(ack) = request.ack.take() { acks.push(ack); }
            entries.retain(|(source, _)| *source != request.source);
            for entry in request.snapshot.entries.into_iter().rev() {
                if let Some(index) = entries.iter().position(|(_, cached)| cached.path == entry.path) {
                    let cached = &entries[index].1;
                    if cached.calculated_at > entry.calculated_at
                        || cached.calculated_at == entry.calculated_at && cached.invalidated
                    {
                        continue;
                    }
                    entries.remove(index);
                }
                entries.push((request.source, entry));
            }
            let excess = entries.len().saturating_sub(CACHE_CAPACITY);
            entries.drain(..excess);
        }
        let snapshot = DiskCache { version: 1, entries: entries.iter().rev().map(|(_, entry)| entry.clone()).collect() };
        let result = path.as_deref().ok_or_else(|| "No local statistics cache path".to_string())
            .and_then(|path| save(path, &snapshot).map_err(|e| e.to_string()));
        if let Err(error) = &result { tracing::warn!(%error, "folder statistics cache write failed"); }
        for ack in acks { let _ = ack.send(result.clone()); }
    }
}
pub fn flush(writer: &flume::Sender<WriteRequest>, snapshot: DiskCache) -> Result<(), String> {
    flush_window(writer, 0, snapshot)
}

pub fn flush_window(writer: &flume::Sender<WriteRequest>, source: u64, snapshot: DiskCache) -> Result<(), String> {
    let (tx, rx) = flume::bounded(1);
    writer.send_timeout(WriteRequest { source, snapshot, ack: Some(tx) }, std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?
}

#[test]
fn own_snapshot_notifications_do_not_schedule_more_work() {
    let dir = Path::new("fixture/Cache");
    let snapshot = dir.join("folder-statistics-v1.json");
    assert!(is_snapshot_event(&snapshot, &snapshot));
    assert!(is_snapshot_event(&snapshot, &dir.join(".fldr-abcdef.tmp")));
    assert!(is_snapshot_event(&snapshot, dir));
    assert!(!is_snapshot_event(&snapshot, &dir.join("unrelated")));
    assert!(!is_snapshot_event(&snapshot, Path::new("elsewhere/.fldr-test.tmp")));
}
