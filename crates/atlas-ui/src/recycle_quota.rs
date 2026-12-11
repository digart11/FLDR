//! A reusable per-bin usage bound. Only the Shell measures unknown contents.
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, Once, OnceLock},
};

use atlas_model::undo::RecycledItem;
use atlas_win_space::directory::enumerate_open_directory;

use super::{bin_bytes, current_sid, drive_path, identity, is_fixed_ntfs, metadata_record,
    open_recycle_entry, pin_chain_shared, verify_record, Identity};

const MAX_ENTRIES: usize = 24_576;
const MAX_LOCAL_COMMITS: usize = 10;

#[derive(PartialEq, Eq)]
struct Stamp {
    id: [u8; 16],
    changed: i64,
    modified: i64,
    size: u64,
    attributes: u32,
}

type Entries = HashMap<OsString, Stamp>;

struct Snapshot {
    directory: Identity,
    used: u64,
    entries: Entries,
    commits: Vec<Commit>,
}

struct Commit {
    payload: PathBuf,
    metadata: PathBuf,
    payload_id: Identity,
    metadata_id: Identity,
    size: u64,
    record: Vec<u8>,
}

static SNAPSHOTS: OnceLock<Mutex<HashMap<PathBuf, Snapshot>>> = OnceLock::new();

fn snapshots() -> MutexGuard<'static, HashMap<PathBuf, Snapshot>> {
    SNAPSHOTS.get_or_init(|| Mutex::new(HashMap::new())).lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn entries(bin: &File, scratch: &mut [u64]) -> Option<Entries> {
    let mut entries = HashMap::new();
    let mut complete = true;
    enumerate_open_directory(bin, scratch, |entry| {
        if entries.len() >= MAX_ENTRIES {
            complete = false;
            return false;
        }
        entries.insert(entry.name, Stamp {
            id: entry.file_id,
            changed: entry.changed,
            modified: entry.modified,
            size: entry.size,
            attributes: entry.attributes,
        });
        true
    }).ok()?;
    complete.then_some(entries)
}

fn warmed_usage(bin: &Path, previous: &Snapshot, current: &Entries) -> Option<u64> {
    if previous.entries.iter().any(|(name, stamp)| current.get(name) != Some(stamp)) {
        return None;
    }
    if current.len() == previous.entries.len() {
        return Some(previous.used);
    }
    if current.len() - previous.entries.len() != previous.commits.len() * 2 {
        return None;
    }
    let mut used = previous.used;
    for item in &previous.commits {
        for path in [&item.metadata, &item.payload] {
            let name = path.file_name()?;
            if path.parent()? != bin || previous.entries.contains_key(name)
                || !current.contains_key(name) {
                return None;
            }
        }
        let (payload, info) = open_recycle_entry(&item.payload).ok()?;
        if super::file_identity(&info) != item.payload_id { return None; }
        let mut record = File::open(&item.metadata).ok()?;
        if identity(&record).ok()? != item.metadata_id { return None; }
        verify_record(&mut record, &item.record).ok()?;
        drop(payload);
        used = used.checked_add(item.size)?;
    }
    Some(used)
}

pub(super) fn usage(root: &Path, path: &Path, bin: &File) -> Option<u64> {
    let mut scratch = vec![0; 8192];
    let directory = identity(bin).ok()?;
    let before = entries(bin, &mut scratch);
    let previous = snapshots().remove(path);
    if let Some(current) = before.as_ref() {
        let reused = if current.is_empty() {
            Some(0)
        } else {
            previous.as_ref().filter(|s| s.directory == directory)
                .and_then(|s| warmed_usage(path, s, current))
        };
        if let Some(used) = reused {
            snapshots().insert(path.to_path_buf(), Snapshot {
                directory, used, entries: before.unwrap(), commits: Vec::new(),
            });
            return Some(used);
        }
    }
    let used = bin_bytes(root)?;
    if let Some(before) = before {
        if entries(bin, &mut scratch).is_some_and(|after| after == before) {
            snapshots().insert(path.to_path_buf(), Snapshot {
                directory, used, entries: before, commits: Vec::new(),
            });
        }
    }
    Some(used)
}

pub(super) fn note_commits(items: &[RecycledItem]) {
    if items.is_empty() || items.len() > MAX_LOCAL_COMMITS { return; }
    let mut snapshots = snapshots();
    for item in items {
        if let Some(snapshot) = item.metadata.parent().and_then(|bin| snapshots.get_mut(bin)) {
            if snapshot.commits.len() < MAX_LOCAL_COMMITS {
                if let Ok(record) = metadata_record(&item.original, item.size, item.ticks) {
                    snapshot.commits.push(Commit {
                        payload: item.payload.clone(),
                        metadata: item.metadata.clone(),
                        payload_id: item.payload_id,
                        metadata_id: item.metadata_id,
                        size: item.size,
                        record,
                    });
                }
            }
        }
    }
}

pub(crate) fn prewarm() {
    static START: Once = Once::new();
    if !super::enabled() { return; }
    START.call_once(|| {
        let _ = std::thread::Builder::new().name("fldr-recycle-quota".into()).spawn(|| {
            use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
            struct Apartment;
            impl Drop for Apartment {
                fn drop(&mut self) { unsafe { CoUninitialize(); } }
            }
            if unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() { return; }
            let _apartment = Apartment;
            let Some(sid) = current_sid() else { return };
            for (root, _) in atlas_win_space::storage::mounted_volume_serials() {
                let Some(letter) = root.as_os_str().as_encoded_bytes().first().copied() else { continue };
                let root = drive_path(letter);
                if !is_fixed_ntfs(&root) { continue; }
                let path = root.join("$Recycle.Bin").join(&sid);
                let Ok(pins) = pin_chain_shared(&path, 1 | 2) else { continue };
                let Some(bin) = pins.last() else { continue };
                let Ok(directory) = identity(bin) else { continue };
                let mut scratch = vec![0; 8192];
                let Some(before) = entries(bin, &mut scratch) else { continue };
                let Some(used) = bin_bytes(&root) else { continue };
                if entries(bin, &mut scratch).is_some_and(|after| after == before) {
                    snapshots().entry(path).or_insert(Snapshot {
                        directory, used, entries: before, commits: Vec::new(),
                    });
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bin_stamp(changed: i64) -> Stamp {
        Stamp { id: [1; 16], changed, modified: 1, size: 28, attributes: 0 }
    }

    #[test]
    fn reuses_usage_only_when_other_records_match_the_authoritative_snapshot() {
        let previous = Snapshot {
            directory: (1, 0, 1),
            used: 30,
            entries: HashMap::from([("$Ioriginal".into(), bin_stamp(1))]),
            commits: Vec::new(),
        };
        let path = Path::new(r"C:\fixture-bin");
        let mut current = HashMap::from([("$Ioriginal".into(), bin_stamp(1))]);
        assert_eq!(warmed_usage(path, &previous, &current), Some(30));
        current.insert("$Iunaccounted".into(), bin_stamp(1));
        assert_eq!(warmed_usage(path, &previous, &current), None);
        current.remove(std::ffi::OsStr::new("$Iunaccounted"));
        current.insert("$Ioriginal".into(), bin_stamp(2));
        assert_eq!(warmed_usage(path, &previous, &current), None);
        current.clear();
        assert_eq!(warmed_usage(path, &previous, &current), None);
    }
}
