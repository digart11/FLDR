#![allow(dead_code)]
// reason: retained API surface not exercised by every GPUI flow yet
// reason: small JSON config blobs read at startup / written on settings change;
// one-shot and tiny, not the gpui render hot path the sync-fs ban targets.
#![allow(clippy::disallowed_methods)]
//! On-disk persistence. Plain JSON files under the platform config dir. Each blob
//! is its own file so a single corrupt section can't take the rest down (a failed
//! parse falls back to `Default`).

use fldr_model::pane::TabData;
use fldr_model::profiles::{FolderViewFeature, FolderViewPrefs, Profile, ProfileManager};
use fldr_model::settings::Settings;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, LazyLock, Mutex};
use std::path::PathBuf;

const APP_NAME: &str = "FLDR";

/// Explicitly isolated startup measurements. Normal FLDR_CONFIG_DIR users
/// continue to share their existing tag database, extensions and cache.
pub fn benchmark_root() -> Option<PathBuf> {
    std::env::var_os("FLDR_BENCHMARK_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
}

pub fn config_dir() -> PathBuf {
    if let Some(root) = benchmark_root() { return root.join("config"); }
    // A separate profile directory makes diagnostic/UI-lab runs reproducible
    // without overwriting the user's session or preferences.
    if let Some(path) = std::env::var_os("FLDR_CONFIG_DIR").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join(APP_NAME)
}

pub fn data_dir() -> PathBuf {
    if let Some(root) = benchmark_root() { return root.join("data"); }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(APP_NAME)
}

/// Directory watched for user-supplied theme JSON files (gpui-component
/// `ThemeSet` format). Created on demand by the theme watcher.
pub fn themes_dir() -> PathBuf {
    config_dir().join("themes")
}

/// Keep the embedded presets available to the theme watcher.
pub fn sync_bundled_themes(directory: &std::path::Path, json: &str) -> std::io::Result<()> {
    let path = directory.join("fldr-themes.json");
    if std::fs::read(&path).is_ok_and(|current| current.as_slice() == json.as_bytes()) {
        return Ok(());
    }
    write_atomic(&path, json.as_bytes())
}

/// Save a custom ThemeSet atomically. The filename is a single JSON basename;
/// bundled presets are always preserved.
pub fn save_custom_theme(file_name: &str, theme: &impl Serialize) -> anyhow::Result<()> {
    save_custom_theme_in(&themes_dir(), file_name, theme)
}

fn save_custom_theme_in(directory: &std::path::Path, file_name: &str, theme: &impl Serialize) -> anyhow::Result<()> {
    let path = std::path::Path::new(file_name);
    if path.file_name().and_then(std::ffi::OsStr::to_str) != Some(file_name)
        || path.extension().and_then(std::ffi::OsStr::to_str) != Some("json")
        || file_name.eq_ignore_ascii_case("atlas-themes.json")
        || file_name.eq_ignore_ascii_case("fldr-themes.json")
        || file_name.contains(['/', '\\'])
    {
        anyhow::bail!("invalid custom theme filename");
    }
    write_atomic(&directory.join(file_name), &serde_json::to_vec_pretty(theme)?)?;
    Ok(())
}

// A failed read must never be mistaken for a new installation. A stale
// window can keep its defaults even if another window later reads successfully,
// so a failed load protects only that file for the remainder of this process.
static READ_ONLY: LazyLock<Mutex<std::collections::HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

fn protect(path: &std::path::Path, reason: &dyn std::fmt::Display) {
    tracing::warn!("Auto-save disabled for {} until restart: {reason}", path.display());
    READ_ONLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_owned());
}

fn protected(path: &std::path::Path) -> bool {
    READ_ONLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(path)
}

/// The startup warning concerns only this profile's primary configuration.
pub fn config_autosave_paused() -> bool {
    let directory = config_dir();
    READ_ONLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().any(|path| path.parent() == Some(directory.as_path())
            && path.extension().is_some_and(|ext| ext == "json"))
}

fn read_or_default<T: DeserializeOwned + Default>(file: &str) -> T {
    read_opt(file).unwrap_or_default()
}

fn read_opt<T: DeserializeOwned>(file: &str) -> Option<T> {
    read_checked(&config_dir().join(file), |bytes| serde_json::from_slice(bytes))
}

fn read_checked<T>(path: &std::path::Path, parse: impl FnOnce(&[u8]) -> serde_json::Result<T>) -> Option<T> {
    match std::fs::read(path) {
        Ok(bytes) => match parse(&bytes) {
            Ok(value) => Some(value),
            Err(error) => { protect(path, &error); None }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => { protect(path, &e); None }
    }
}

// Keep the previous validated settings document only. Do not duplicate
// session paths, private profile records or cloud connection information.
#[derive(Default)]
struct SettingsFile {
    // Exact bytes from the successful load or most recent commit. Reject a
    // competing process's edit instead of replacing it with a stale snapshot.
    expected: Option<Vec<u8>>,
    damaged: bool,
}

static SETTINGS_FILES: LazyLock<Mutex<HashMap<PathBuf, SettingsFile>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn read_settings_at(path: &std::path::Path) -> Settings {
    let mut files = SETTINGS_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut state = SettingsFile::default();
    let mut loaded = None;
    match std::fs::read(path) {
        Ok(bytes) => {
            loaded = serde_json::from_slice::<Settings>(&bytes).ok();
            state.damaged = loaded.is_none();
            state.expected = Some(bytes);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => protect(path, &e),
    }
    if loaded.is_none() {
        loaded = read_checked(&path.with_extension("json.bak"), |b| serde_json::from_slice(b));
        if loaded.is_some() {
            tracing::warn!("Recovered preferences from the last valid settings backup");
        } else if state.damaged || protected(&path.with_extension("json.bak")) {
            protect(path, &"no valid copy of settings");
        }
    }
    if let Some(previous) = files.get(path) {
        if previous.expected != state.expected {
            protect(path, &"preferences changed outside this window");
        }
    }
    files.insert(path.to_owned(), state);
    loaded.unwrap_or_default()
}

fn save_settings_at(path: &std::path::Path, settings: &Settings) -> std::io::Result<()> {
    let mut files = SETTINGS_FILES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if protected(path) { return Ok(()); }
    let bytes = serde_json::to_vec_pretty(settings)?;
    #[cfg(windows)]
    let _guard = fldr_win_space::persistence::ConfigWriteGuard::acquire()?;
    let current = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let state = files.entry(path.to_owned()).or_default();
    if current != state.expected {
        protect(path, &"preferences changed since the last load");
        return Ok(());
    }
    let backup = path.with_extension("json.bak");
    if state.damaged {
        // Recover only if the original can be kept for manual inspection.
        let invalid = path.with_extension("json.invalid");
        let original = current.as_deref().expect("damaged file was read");
        if invalid.try_exists()? {
            if std::fs::read(&invalid)? != original {
                protect(path, &"a different damaged document is already preserved");
                return Ok(());
            }
        } else {
            write_atomic_locked(&invalid, original)?;
        }
    } else if let Some(old) = current.as_deref() {
        if old == bytes && backup.try_exists()? { return Ok(()); }
        write_atomic_locked(&backup, old)?;
    } else if !backup.try_exists()? {
        write_atomic_locked(&backup, &bytes)?;
    }
    write_atomic_locked(path, &bytes)?;
    state.expected = Some(bytes);
    state.damaged = false;
    Ok(())
}

fn write_json<T: Serialize>(file: &str, value: &T) {
    let dir = config_dir();
    if protected(&dir.join(file)) { return; }
    match serde_json::to_vec_pretty(value) {
        Ok(json) => {
            if let Err(e) = write_atomic(&dir.join(file), &json) {
                tracing::warn!("failed to write {file}: {e}");
            }
        }
        Err(e) => tracing::warn!("failed to serialize {file}: {e}"),
    }
}

/// Serialize writers across processes and replace the destination only after all
/// bytes reach disk. A crash leaves the previous JSON intact, never half a blob.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    let _guard = fldr_win_space::persistence::ConfigWriteGuard::acquire()?;
    write_atomic_locked(path, bytes)
}

fn write_atomic_locked(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing config directory"))?;
    std::fs::create_dir_all(dir)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".fldr-")
        .suffix(".tmp")
        .tempfile_in(dir)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    #[cfg(windows)]
    {
        // Even a delete-sharing reader can briefly race MoveFileEx/antivirus.
        // Retain the same complete temporary file and retry the atomic replace;
        // never delete/truncate the destination to make a rename succeed.
        let mut delay = std::time::Duration::from_millis(2);
        for attempt in 0..8 {
            match temporary.persist(path) {
                Ok(_) => break,
                Err(error)
                    if attempt < 7 && matches!(error.error.raw_os_error(), Some(5 | 32 | 33)) =>
                {
                    temporary = error.file;
                    std::thread::sleep(delay);
                    delay *= 2;
                }
                Err(error) => return Err(error.error),
            }
        }
    }
    #[cfg(not(windows))]
    temporary.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn load_settings() -> Settings {
    let mut settings = read_settings_at(&config_dir().join("settings.json"));
    if !settings.toolbar_new_actions_initialized {
        let mut at = settings.toolbar_order.iter().position(|id| id == "size")
            .unwrap_or(settings.toolbar_order.len());
        for id in ["properties", "terminal"] {
            if !settings.toolbar_order.iter().any(|item| item == id) {
                settings.toolbar_order.insert(at, id.to_owned());
                at += 1;
            }
        }
        settings.toolbar_new_actions_initialized = true;
    }
    settings.migrate_split_toolbar_slot();
    settings
}

pub fn save_settings(settings: &Settings) {
    save_settings_if_current(settings, settings_write_ticket());
}

static SETTINGS_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTINGS_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Reserve on the UI thread when taking a snapshot, before dispatching disk IO.
pub fn settings_write_ticket() -> u64 {
    SETTINGS_REVISION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// A delayed geometry snapshot must never overwrite a newer settings save.
pub fn save_settings_if_current(settings: &Settings, ticket: u64) {
    with_current_settings_ticket(ticket, || {
        if let Err(e) = save_settings_at(&config_dir().join("settings.json"), settings) {
            tracing::warn!("failed to save settings: {e}");
        }
    });
}

fn with_current_settings_ticket(ticket: u64, write: impl FnOnce()) {
    let _guard = SETTINGS_WRITE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if SETTINGS_REVISION.load(std::sync::atomic::Ordering::SeqCst) == ticket {
        write();
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct WindowSession {
    pub tree: fldr_model::layout_tree::Tree<TabData>,
    pub focused: fldr_model::layout_tree::TileId,
    pub geometry: Option<fldr_model::settings::WindowGeometry>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<fldr_model::settings::Workspace>,
}

pub fn load_window_sessions() -> Vec<WindowSession> {
    let mut sessions: Vec<WindowSession> = read_opt("windows.json").unwrap_or_default();
    for session in &mut sessions {
        normalize_session_locations(&mut session.tree);
    }
    sessions
}

pub fn save_window_sessions(mut sessions: Vec<WindowSession>, revision: u64) {
    static WRITTEN: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let mut written = WRITTEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if revision <= *written { return; }
    let volumes = volume_snapshot().unwrap_or_default();
    for session in &mut sessions {
        scrub_private_tree(&mut session.tree);
        for (_, tile) in session.tree.tiles.iter_mut() {
            if let fldr_model::layout_tree::Tile::Pane(tab) = tile {
                tab.reconcile_volume(&volumes);
            }
        }
    }
    write_json("windows.json", &sessions);
    *written = revision;
}

pub fn load_session() -> Option<fldr_model::layout_tree::Tree<TabData>> {
    let mut tree = read_opt("session.json")?;
    normalize_session_locations(&mut tree);
    Some(tree)
}

pub fn save_session(tree: &fldr_model::layout_tree::Tree<TabData>) {
    let mut tree = tree.clone();
    scrub_private_tree(&mut tree);
    let volumes = volume_snapshot().unwrap_or_default();
    for (_, tile) in tree.tiles.iter_mut() {
        if let fldr_model::layout_tree::Tile::Pane(tab) = tile {
            tab.reconcile_volume(&volumes);
        }
    }
    write_json("session.json", &tree);
}

pub fn load_profiles() -> ProfileManager {
    #[derive(serde::Deserialize)]
    struct StoredProfileId {
        id: Option<serde::de::IgnoredAny>,
    }

    #[derive(serde::Deserialize)]
    struct StoredProfileIds {
        profiles: Vec<StoredProfileId>,
    }

    let path = config_dir().join("profiles.json");
    let stored = read_checked(&path, |bytes| {
        let profiles = serde_json::from_slice::<ProfileManager>(bytes)?;
        // Serde supplies missing ids. Persist generated ids before vaults use them.
        let generated_ids = serde_json::from_slice::<StoredProfileIds>(bytes)
            .is_ok_and(|stored| stored.profiles.iter().any(|profile| profile.id.is_none()));
        Ok((profiles, generated_ids))
    });
    let (mut profiles, mut migrated) = stored.unwrap_or_else(|| (ProfileManager::default(), true));
    migrated |= profiles.ensure_cloud_section();
    for profile in &mut profiles.profiles {
        if let Some(tree) = &mut profile.tree {
            migrated |= normalize_session_locations(tree);
        }
    }
    if migrated {
        save_profiles(&profiles);
    }
    profiles
}

// Each window owns a profile snapshot. Share edits to this scoped preference
// so a later save from an older window cannot discard another window's choices.
static FOLDER_VIEWS: LazyLock<Mutex<HashMap<(PathBuf, String), Arc<FolderViewPrefs>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn folder_view_prefs(profile: &Profile) -> Arc<FolderViewPrefs> {
    let key = (config_dir(), profile.id.clone());
    let cache = FOLDER_VIEWS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.get(&key).cloned().unwrap_or_else(|| Arc::new(profile.scoped::<FolderViewFeature>()))
}

pub fn update_folder_view_prefs(
    profile: &mut Profile,
    update: impl FnOnce(&mut FolderViewPrefs) -> bool,
) -> bool {
    let key = (config_dir(), profile.id.clone());
    let volumes = volume_snapshot();
    let mut cache = FOLDER_VIEWS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut prefs = cache.get(&key).map(|prefs| (**prefs).clone()).unwrap_or_else(|| profile.scoped::<FolderViewFeature>());
    if !update(&mut prefs) {
        return false;
    }
    if let Some(volumes) = volumes {
        prefs.reconcile_volumes(&volumes);
    }
    profile.set_scoped::<FolderViewFeature>(&prefs);
    cache.insert(key, Arc::new(prefs));
    true
}

pub fn save_profiles(profiles: &ProfileManager) {
    let mut profiles = profiles.clone();
    use fldr_model::profiles::RecentFoldersFeature;
    for profile in &mut profiles.profiles {
        if let Some(tree) = &mut profile.tree { scrub_private_tree(tree); }
        profile.bookmarks.retain(|bookmark| !crate::vault::live::is_private(&bookmark.path));
        let mut recent = profile.scoped::<RecentFoldersFeature>();
        recent.retain(|path| !crate::vault::live::is_private(path));
        profile.set_scoped::<RecentFoldersFeature>(&recent);
        let mut views = folder_view_prefs(profile);
        Arc::make_mut(&mut views).retain_paths(|path| !crate::vault::live::is_private(path));
        profile.set_scoped::<FolderViewFeature>(&views);
    }
    refresh_bookmark_volumes(&mut profiles);
    write_json("profiles.json", &profiles);
}

fn scrub_private_tree(tree: &mut fldr_model::layout_tree::Tree<TabData>) {
    for (_, tile) in tree.tiles.iter_mut() {
        let fldr_model::layout_tree::Tile::Pane(tab) = tile else { continue };
        if crate::vault::live::is_private(&tab.location.display_path()) {
            tab.location = fldr_model::location::Location::Directory(dirs::home_dir().unwrap_or_default());
            tab.volume_serial = None;
        }
        tab.history.retain(|location| !crate::vault::live::is_private(&location.display_path()));
        tab.history_forward.retain(|location| !crate::vault::live::is_private(&location.display_path()));
        if tab.breadcrumb_trail.as_ref().is_some_and(|path| crate::vault::live::is_private(path)) { tab.breadcrumb_trail = None; }
    }
}

// An empty enumeration is different from the period before startup discovery.
static VOLUME_SNAPSHOT: std::sync::RwLock<Option<Vec<(PathBuf, u32)>>> = std::sync::RwLock::new(None);

pub fn set_volume_snapshot(volumes: &[(PathBuf, u32)]) {
    if let Ok(mut snapshot) = VOLUME_SNAPSHOT.write() { *snapshot = Some(volumes.to_vec()); }
    let dir = config_dir();
    let mut cache = FOLDER_VIEWS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for ((config, _), prefs) in cache.iter_mut() {
        if *config == dir {
            Arc::make_mut(prefs).reconcile_volumes(volumes);
        }
    }
}

fn volume_snapshot() -> Option<Vec<(PathBuf, u32)>> {
    VOLUME_SNAPSHOT.read().ok().and_then(|snapshot| snapshot.clone())
}

/// Apply the last background snapshot; saving never probes disconnected disks.
pub fn refresh_bookmark_volumes(profiles: &mut ProfileManager) -> bool {
    volume_snapshot().is_some_and(|volumes| profiles.reconcile_bookmark_volumes(&volumes))
}

fn normalize_session_locations(tree: &mut fldr_model::layout_tree::Tree<TabData>) -> bool {
    let mut changed = false;
    for (_, tile) in tree.tiles.iter_mut() {
        let fldr_model::layout_tree::Tile::Pane(tab) = tile else {
            continue;
        };
        for location in std::iter::once(&mut tab.location)
            .chain(&mut tab.history)
            .chain(&mut tab.history_forward)
        {
            let old = location.clone();
            crate::fs::paths::normalize_wsl_location_path(location);
            if let fldr_model::location::Location::Directory(path) = location {
                *location = fldr_model::location::Location::from_path(std::mem::take(path));
            }
            changed |= *location != old;
        }
    }
    changed
}

/// Per-extension enabled overrides (id → enabled).
pub fn load_ext_enabled() -> std::collections::HashMap<String, bool> {
    read_or_default("ext_enabled.json")
}

pub fn save_ext_enabled(enabled: &std::collections::HashMap<String, bool>) {
    write_json("ext_enabled.json", enabled);
}

/// Configured cloud remotes (non-secret definitions only; credentials live in
/// rclone's own config). Empty when the feature is off or none are set.
#[cfg(feature = "provider-host")]
pub fn load_cloud_remotes() -> Vec<crate::cloud::CloudRemote> {
    read_or_default("cloud_remotes.json")
}

#[cfg(feature = "provider-host")]
pub fn save_cloud_remotes(remotes: &[crate::cloud::CloudRemote]) {
    use fldr_model::cloud_model::RemoteStatus;
    let configured: Vec<_> = remotes.iter()
        .filter(|remote| !remote.kind.is_ftp() || remote.status != RemoteStatus::Connecting)
        .collect();
    write_json("cloud_remotes.json", &configured);
}

#[cfg(test)]
mod tests {
    use super::write_atomic;

    #[test]
    fn missing_settings_save_and_malformed_main_recovers_without_losing_original() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let mut settings = super::read_settings_at(&path);
        assert!(!super::protected(&path));
        settings.show_hidden = true;
        super::save_settings_at(&path, &settings).unwrap();
        settings.show_hidden = false;
        super::save_settings_at(&path, &settings).unwrap();
        super::SETTINGS_FILES.lock().unwrap().remove(&path);
        std::fs::write(&path, "{damaged").unwrap();
        let recovered = super::read_settings_at(&path);
        assert!(recovered.show_hidden);
        super::save_settings_at(&path, &recovered).unwrap();
        assert!(super::read_settings_at(&path).show_hidden);
        assert_eq!(std::fs::read(path.with_extension("json.invalid")).unwrap(), b"{damaged");
    }

    #[test]
    fn damaged_config_and_competing_saves_do_not_reset_preferences() {
        let temp = tempfile::tempdir().unwrap();
        let broken = temp.path().join("damaged.json");
        std::fs::write(&broken, "{").unwrap();
        let defaults = super::read_settings_at(&broken);
        assert!(super::protected(&broken));
        super::save_settings_at(&broken, &defaults).unwrap();
        assert_eq!(std::fs::read(&broken).unwrap(), b"{");
        let profile = temp.path().join("profiles.json");
        std::fs::write(&profile, "not-json").unwrap();
        assert!(super::read_checked(&profile, |b| serde_json::from_slice::<super::ProfileManager>(b)).is_none());
        assert!(super::protected(&profile));
        let path = temp.path().join("settings.json");
        let mut settings = super::read_settings_at(&path);
        super::save_settings_at(&path, &settings).unwrap();
        settings.show_hidden = !settings.show_hidden;
        let other = serde_json::to_vec(&settings).unwrap();
        std::fs::write(&path, &other).unwrap();
        super::save_settings_at(&path, &defaults).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), other);
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_blocks_even_delayed_geometry_save_after_unlock() {
        use std::os::windows::fs::OpenOptionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let mut settings = super::Settings::default();
        settings.show_hidden = !settings.show_hidden;
        let bytes = serde_json::to_vec(&settings).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let guard = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let stale = super::read_settings_at(&path);
        assert!(super::protected(&path));
        drop(guard);
        assert_eq!(super::read_settings_at(&path).show_hidden, settings.show_hidden);
        super::save_settings_at(&path, &stale).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn delayed_settings_snapshot_cannot_overwrite_a_newer_save() {
        let old = super::settings_write_ticket();
        let current = super::settings_write_ticket();
        let writes = std::cell::Cell::new(0);
        super::with_current_settings_ticket(current, || writes.set(writes.get() + 1));
        super::with_current_settings_ticket(old, || writes.set(writes.get() + 100));
        assert_eq!(writes.get(), 1);
    }

    #[test]
    fn custom_theme_save_roundtrips_and_preserves_bundled_presets() {
        let directory = tempfile::tempdir().unwrap();
        let bundled = directory.path().join("atlas-themes.json");
        std::fs::write(&bundled, b"bundled preset").unwrap();
        let theme = serde_json::json!({"name": "Custom", "themes": [{"name": "Custom", "colors": {"accent.background": "#aabbcc"}}]});
        super::save_custom_theme_in(directory.path(), "custom-1.json", &theme).unwrap();
        let restored: serde_json::Value = serde_json::from_slice(&std::fs::read(directory.path().join("custom-1.json")).unwrap()).unwrap();
        assert_eq!(restored, theme);
        for name in ["atlas-themes.json", "../outside.json", "..\\outside.json", "nested/theme.json", "custom.tmp"] {
            assert!(super::save_custom_theme_in(directory.path(), name, &theme).is_err());
        }
        assert_eq!(std::fs::read(bundled).unwrap(), b"bundled preset");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn concurrent_config_writers_and_readers_always_observe_complete_json() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        write_atomic(&path, br#"{"writer":0,"payload":"initial"}"#).unwrap();
        std::thread::scope(|scope| {
            for writer in 0..4 {
                let path = &path;
                scope.spawn(move || {
                    for generation in 0..12 {
                        let bytes = serde_json::to_vec(&serde_json::json!({
                            "writer": writer, "generation": generation,
                            "payload": "x".repeat(8192)
                        }))
                        .unwrap();
                        write_atomic(path, &bytes).unwrap();
                    }
                });
            }
            for _ in 0..150 {
                let bytes = std::fs::read(&path).unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert!(value.get("writer").is_some());
                assert!(value.get("payload").is_some());
            }
        });
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_atomic_replace_preserves_existing_destination() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("sentinel"), b"preserved").unwrap();
        assert!(write_atomic(&path, b"new").is_err());
        assert_eq!(std::fs::read(path.join("sentinel")).unwrap(), b"preserved");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
