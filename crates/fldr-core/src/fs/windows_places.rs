//! Worker-only discovery using local Windows and desktop-client metadata.
#![allow(unsafe_code)] // reason: this module is the Windows discovery adapter
use fldr_model::places::{Place, PlaceTarget};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;

#[derive(Default)]
pub struct Discovery {
    places: Vec<Place>,
    incomplete_roots: bool,
}

impl Discovery {
    // A successful enumeration, including zero roots, supersedes the previous one.
    // On partial failure keep other usable registrations until a complete refresh.
    fn retry_incomplete(self, read: impl FnOnce() -> Self) -> Self {
        if !self.incomplete_roots {
            return self;
        }
        let mut next = read();
        if next.incomplete_roots {
            next.places.extend(self.places);
        }
        next
    }

    /// Apply only discovered references. Profile visibility is evaluated separately.
    /// A queued refresh may fail, so publish new roots from this pass immediately.
    /// Defer removals until the last pass, and require a complete WinRT result
    /// before dropping a previously seen sync root.
    pub fn apply(mut self, current: &mut Vec<Place>, queued: bool) -> bool {
        if queued || self.incomplete_roots {
            let mut seen: HashSet<_> = self.places.iter().filter_map(Place::key).collect();
            self.places.extend(current.iter().filter(|entry| {
                (queued || matches!(entry.icon.as_str(), "dropbox" | "seafile"))
                    && entry.key().is_some_and(|key| seen.insert(key))
            }).cloned());
        }
        if self.places == *current {
            return false;
        }
        *current = self.places;
        true
    }
}

pub fn discover() -> Discovery {
    // Separate a failed WinRT query from its single retry with the ordinary
    // metadata work. No sleeps, repeat database reads or idle discovery timer.
    let registered = registered_roots();
    let mut places = Vec::new();
    for app_data in [dirs::config_dir(), dirs::data_local_dir()]
        .into_iter()
        .flatten()
    {
        let Some(data) = read_small(&app_data.join("Dropbox").join("info.json")) else {
            continue;
        };
        places.extend(dropbox_places(&data));
    }

    // The Sync Client also supports a custom ccnet directory and data directory.
    let data_dir = std::env::var_os("SEAFILE_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            let config = std::env::var_os("CCNET_CONF_DIR")
                .map(PathBuf::from)
                .or_else(|| dirs::home_dir().map(|home| home.join("ccnet")))?;
            let data = read_small(&config.join("seafile.ini"))?;
            Some(PathBuf::from(
                std::str::from_utf8(&data)
                    .ok()?
                    .trim_start_matches('\u{feff}')
                    .lines()
                    .next()?,
            ))
        });
    if let Some(dir) = data_dir.filter(|path| local_drive(path)) {
        let db = dir.join("repo.db");
        places.extend(seafile_worktrees(&db).into_iter()
            .map(|(path, label)| place(label, path, "seafile")));
    }
    let shortcuts = network_shortcuts();
    let registered = registered.retry_incomplete(registered_roots);
    // Keep desktop-client account labels and Seafile library names on duplicates.
    places.extend(registered.places);
    let mut seen = HashSet::new();
    places.retain(|entry| {
        let PlaceTarget::Folder(path) = &entry.target else { return false };
        let Some(key) = entry.key() else { return false };
        if seen.contains(&key) {
            return false;
        }
        if !local_drive(path) || !path.is_dir() {
            tracing::debug!(provider = %entry.icon, "Skipped non-local or unavailable sync root");
            return false;
        }
        seen.insert(key)
    });
    places.extend(shortcuts.into_iter().filter(|entry| entry.key().is_some_and(|key| seen.insert(key))));
    Discovery { places, incomplete_roots: registered.incomplete_roots }
}

fn place(label: impl Into<String>, path: PathBuf, icon: &str) -> Place {
    Place {
        label: label.into(),
        target: PlaceTarget::Folder(path),
        icon: icon.into(),
        hidden: false,
    }
}

fn read_small(path: &Path) -> Option<Vec<u8>> {
    if !local_drive(path) {
        return None;
    }
    let mut data = Vec::new();
    File::open(path)
        .ok()?
        .take(64 * 1024 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= 64 * 1024).then_some(data)
}

pub(super) fn local_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    if !path.is_absolute() {
        return false;
    }
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 2 | 3)
}

fn dropbox_places(data: &[u8]) -> Vec<Place> {
    let Ok(info) = serde_json::from_slice::<serde_json::Value>(data) else {
        return Vec::new();
    };
    [("personal", "Dropbox"), ("business", "Dropbox (Business)")]
        .into_iter()
        .filter_map(|(account, label)| {
            let path = PathBuf::from(info.get(account)?.get("path")?.as_str()?);
            path.is_absolute().then(|| place(label, path, "dropbox"))
        })
        .collect()
}

fn seafile_worktrees(db: &Path) -> Vec<(PathBuf, String)> {
    // The head commit carries the library name even for renamed worktrees.
    let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let Ok(mut query) = conn.prepare(
        "SELECT DISTINCT p.value, p.repo_id FROM RepoProperty p
         JOIN Repo r ON r.repo_id = p.repo_id
         WHERE p.key = 'worktree'
           AND NOT EXISTS (SELECT 1 FROM DeletedRepo d WHERE d.repo_id = p.repo_id)
         ORDER BY p.value",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = query.query_map([], |row| Ok((PathBuf::from(row.get::<_, String>(0)?), row.get::<_, String>(1)?))) else {
        return Vec::new();
    };
    let Some(data) = db.parent() else { return Vec::new() };
    let branches = Connection::open_with_flags(data.join("branch.db"), OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
    rows.filter_map(Result::ok)
        .filter(|(path, _)| path.is_absolute())
        .map(|(path, repo)| {
            let label = branches.as_ref().and_then(|branches| seafile_library_name(&conn, branches, data, &repo))
                .unwrap_or_else(|| crate::util::display::display_name(&path));
            (path, label)
        })
        .collect()
}

fn seafile_library_name(repo_db: &Connection, branches: &Connection, data: &Path, repo: &str) -> Option<String> {
    if repo.len() != 36 || !repo.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    let branch: String = repo_db.query_row(
        "SELECT branch_name FROM RepoBranch WHERE repo_id = ?1", [repo], |row| row.get(0)
    ).ok()?;
    let commit: String = branches.query_row(
        "SELECT commit_id FROM Branch WHERE repo_id = ?1 AND name = ?2", [repo, &branch], |row| row.get(0)
    ).ok()?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (prefix, tail) = commit.split_at(2);
    let bytes = read_small(&data.join("storage").join("commits").join(repo).join(prefix).join(tail))?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let name = json.get("repo_name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

struct RuntimeApartment;

impl Drop for RuntimeApartment {
    fn drop(&mut self) {
        unsafe { windows::Win32::System::WinRT::RoUninitialize() };
    }
}

fn initialize_runtime() -> windows::core::Result<RuntimeApartment> {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED};

    // A reused blocking-pool thread can already own a Shell thumbnail STA.
    // SyncRootManager supports both models. Balance only the successful call,
    // including S_FALSE, after releasing every WinRT object on this thread.
    if let Err(error) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        if error.code() != RPC_E_CHANGED_MODE {
            return Err(error);
        }
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED)? };
    }
    Ok(RuntimeApartment)
}

fn registered_place(
    id: &str,
    path: impl FnOnce() -> windows::core::Result<PathBuf>,
) -> windows::core::Result<Option<Place>> {
    let provider = id.split('!').next().unwrap_or_default();
    if provider.eq_ignore_ascii_case("dropbox") {
        Ok(Some(place("Dropbox", path()?, "dropbox")))
    } else if provider.eq_ignore_ascii_case("seafile") {
        let path = path()?;
        Ok(Some(place(crate::util::display::display_name(&path), path, "seafile")))
    } else {
        Ok(None)
    }
}

fn read_registered_roots() -> windows::core::Result<Discovery> {
    use windows::Storage::Provider::StorageProviderSyncRootManager;

    let _apartment = initialize_runtime()?;
    let roots = StorageProviderSyncRootManager::GetCurrentSyncRoots()?;
    let mut result = Discovery::default();
    // IVectorView iteration discards read errors. An unreadable item must not
    // hide subsequent valid roots or turn a partial response into a removal.
    for index in 0..roots.Size()? {
        let item = roots.GetAt(index).and_then(|root| {
            registered_place(&root.Id()?.to_string(), || {
                Ok(PathBuf::from(root.Path()?.Path()?.to_os_string()))
            })
        });
        match item {
            Ok(Some(entry)) => result.places.push(entry),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(hresult = ?error.code(), index, "Cannot read Windows sync root");
                result.incomplete_roots = true;
            }
        }
    }
    Ok(result)
}

fn registered_roots() -> Discovery {
    read_registered_roots().unwrap_or_else(|error| {
        tracing::warn!(hresult = ?error.code(), "Cannot enumerate Windows sync roots");
        Discovery { incomplete_roots: true, ..Discovery::default() }
    })
}

fn network_shortcuts() -> Vec<Place> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_NetHood, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY};
    let Ok(raw) = (unsafe { SHGetKnownFolderPath(&FOLDERID_NetHood, KF_FLAG_DONT_VERIFY, None) })
    else {
        return Vec::new();
    };
    let dir = PathBuf::from(unsafe { std::ffi::OsString::from_wide(raw.as_wide()) });
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    if !local_drive(&dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut locations: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let ty = entry.file_type().ok()?;
            let mut link = entry.path();
            let label = if ty.is_dir() {
                link.push("target.lnk");
                entry.file_name().to_string_lossy().into_owned()
            } else if ty.is_file()
                && link
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
            {
                link.file_stem()?.to_string_lossy().into_owned()
            } else {
                return None;
            };
            let path = PathBuf::from(fldr_win_space::metadata::shortcut_target(&link)?);
            // Filesystem shares only. Reading a shortcut never probes the target.
            if !matches!(path.components().next(), Some(std::path::Component::Prefix(p))
            if matches!(p.kind(), std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..)))
            {
                return None;
            }
            Some(place(label, path, "globe-simple"))
        })
        .collect();
    locations.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.key().cmp(&b.key())));
    locations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_root_runtime_accepts_a_reused_shell_sta() {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
        std::thread::spawn(|| {
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
            drop(initialize_runtime().unwrap());
            drop(initialize_runtime().unwrap());
            unsafe { CoUninitialize() };
        }).join().unwrap();
    }

    #[test]
    fn registered_dropbox_needs_no_json_and_ignores_other_providers() {
        let path = PathBuf::from(r"D:\Cloud\Personal");
        let entry = registered_place("DropBox!S-1-5!Personal", || Ok(path.clone())).unwrap().unwrap();
        assert_eq!(entry, place("Dropbox", path, "dropbox"));
        assert!(registered_place("DropboxOther!id", || panic!("unrelated path read")).unwrap().is_none());
    }

    #[test]
    fn sync_root_refresh_distinguishes_failures_from_confirmed_removal() {
        let old = place("Dropbox", PathBuf::from(r"D:\Dropbox"), "dropbox");
        let fresh = place("Library", PathBuf::from(r"D:\Library"), "seafile");
        let failed = || Discovery { places: Vec::new(), incomplete_roots: true };
        let mut current = vec![old.clone(), place("Share", PathBuf::from(r"\\host\share"), "globe-simple")];
        let partial = Discovery { places: vec![fresh.clone()], incomplete_roots: true };
        assert!(partial.retry_incomplete(failed).apply(&mut current, false));
        assert_eq!(current, [fresh.clone(), old.clone()]);
        assert!(!failed().retry_incomplete(failed).apply(&mut current, false));
        let recovered = failed().retry_incomplete(|| Discovery { places: vec![old.clone()], incomplete_roots: false });
        assert!(recovered.apply(&mut current, false));
        assert_eq!(current, [old]);
        assert!(Discovery::default().retry_incomplete(|| panic!("retried an empty success")).apply(&mut current, false));
        assert!(current.is_empty());
    }

    #[test]
    fn queued_refresh_failure_keeps_a_newly_discovered_dropbox_root() {
        let library = place("Library", PathBuf::from(r"D:\Library"), "seafile");
        let dropbox = place("Dropbox", PathBuf::from(r"D:\Dropbox"), "dropbox");
        let mut current = vec![library.clone()];
        let discovered = Discovery { places: vec![dropbox.clone()], incomplete_roots: false };
        assert!(discovered.apply(&mut current, true));
        assert_eq!(current, [dropbox.clone(), library.clone()]);

        let failed = Discovery { incomplete_roots: true, ..Discovery::default() };
        assert!(!failed.apply(&mut current, false));
        assert_eq!(current, [dropbox.clone(), library]);
        let confirmed = Discovery { places: vec![dropbox.clone()], incomplete_roots: false };
        assert!(confirmed.apply(&mut current, false));
        assert_eq!(current, [dropbox]);
    }

    #[test]
    fn dropbox_reads_only_documented_account_paths() {
        let places = dropbox_places(
            br#"{
            "personal":{"path":"D:\\Dropbox Person","host":123},
            "business":{"path":"E:\\Team"},
            "unknown":{"path":"C:\\ignored"}
        }"#,
        );
        assert_eq!(places.len(), 2);
        assert_eq!(places[0].key().as_deref(), Some(r"d:\dropbox person"));
        assert_eq!(places[1].label, "Dropbox (Business)");
        assert!(dropbox_places(br#"{"personal":{"path":"relative"}}"#).is_empty());
        assert!(dropbox_places(b"{garbage").is_empty());
    }

    #[test]
    fn seafile_reads_active_worktrees_without_creating_missing_databases() {
        let fixture = tempfile::tempdir().unwrap();
        let db = fixture.path().join("repo.db");
        assert!(seafile_worktrees(&db).is_empty());
        assert!(!db.exists());
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE Repo (repo_id TEXT PRIMARY KEY);
            CREATE TABLE RepoProperty (repo_id TEXT, key TEXT, value TEXT);
            CREATE TABLE DeletedRepo (repo_id TEXT PRIMARY KEY);
            INSERT INTO Repo VALUES ('active'), ('deleted'), ('relative');
            INSERT INTO DeletedRepo VALUES ('deleted');
            INSERT INTO RepoProperty VALUES
                ('active', 'worktree', 'D:\Existing Library'),
                ('active', 'other', 'D:\Ignored'),
                ('deleted', 'worktree', 'D:\Deleted'),
                ('relative', 'worktree', 'relative'),
                ('orphan', 'worktree', 'D:\Orphan');
        "#,
        )
        .unwrap();
        drop(conn);
        let before = fs::read(&db).unwrap();
        assert_eq!(
            seafile_worktrees(&db),
            [(PathBuf::from(r"D:\Existing Library"), "Existing Library".into())]
        );
        assert_eq!(fs::read(&db).unwrap(), before);
    }

    #[test]
    fn seafile_display_name_comes_from_the_library_head() {
        let fixture = tempfile::tempdir().unwrap();
        let repo = "11111111-1111-1111-1111-111111111111";
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let db = fixture.path().join("repo.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE Repo (repo_id TEXT PRIMARY KEY);
            CREATE TABLE RepoProperty (repo_id TEXT, key TEXT, value TEXT);
            CREATE TABLE DeletedRepo (repo_id TEXT PRIMARY KEY);
            CREATE TABLE RepoBranch (repo_id TEXT PRIMARY KEY, branch_name TEXT);").unwrap();
        conn.execute("INSERT INTO Repo VALUES (?1)", [repo]).unwrap();
        conn.execute("INSERT INTO RepoProperty VALUES (?1, 'worktree', 'D:\\Local Folder')", [repo]).unwrap();
        conn.execute("INSERT INTO RepoBranch VALUES (?1, 'local')", [repo]).unwrap();
        let branches = Connection::open(fixture.path().join("branch.db")).unwrap();
        branches.execute_batch("CREATE TABLE Branch (name TEXT, repo_id TEXT, commit_id TEXT);").unwrap();
        branches.execute("INSERT INTO Branch VALUES ('local', ?1, ?2)", [repo, commit]).unwrap();
        let objects = fixture.path().join("storage").join("commits").join(repo).join(&commit[..2]);
        fs::create_dir_all(&objects).unwrap();
        fs::write(objects.join(&commit[2..]), r#"{"repo_name":"Cloud"}"#).unwrap();

        assert_eq!(seafile_worktrees(&db), [(PathBuf::from(r"D:\Local Folder"), "Cloud".into())]);
    }
}
