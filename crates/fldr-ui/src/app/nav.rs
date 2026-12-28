use crate::app::App;
use fldr_model::layout_tree::{Tile, TileId};
use fldr_model::location::Location;
use fldr_model::pane::TabData;
use fldr_core::util::config;
use fldr_model::profiles::{FolderViewPref, FolderViewPrefs};
use std::path::PathBuf;

pub(super) fn apply_folder_view_pref(tab: &mut TabData, prefs: &FolderViewPrefs) {
    let Location::Directory(path) = &tab.location else { return; };
    if let Some(pref) = prefs.get(path) {
        tab.view_mode = pref.view_mode;
        tab.sort_col = pref.sort_col;
        tab.sort_dir = pref.sort_dir;
        tab.details_columns = pref.columns;
    }
}

/// Controls how `navigate_to` manipulates the history stacks.
pub(crate) enum NavKind {
    /// Push current location onto history, clear forward stack.
    Push,
    /// Caller already popped from history; push current to forward stack.
    Back,
    /// Caller already popped from forward stack; push current to history.
    Forward,
}

impl App {
    pub(crate) fn is_network_server_pane(&self, pane: TileId) -> bool {
        matches!(self.tab_data_for(pane).map(|tab| &tab.location), Some(Location::NetworkServer(_) | Location::Network(..)))
    }

    pub(crate) fn toggle_folder_view_recursive(&mut self) {
        let Some(tab) = self.tab_data_for(self.state.focused_tile) else { return; };
        let Location::Directory(path) = &tab.location else { return; };
        let path = path.clone();
        if fldr_core::vault::live::is_private(&path) { return; }
        let mut pref = FolderViewPref { view_mode: tab.view_mode.clone(), sort_col: tab.sort_col.clone(),
            sort_dir: tab.sort_dir.clone(), columns: tab.details_columns.clone(), recursive: false };
        let mut recursive = false;
        config::update_folder_view_prefs(self.state.profiles.active_mut(), |prefs| {
            recursive = !prefs.get_exact(&path).is_some_and(|pref| pref.recursive);
            pref.recursive = recursive;
            prefs.set(path, pref);
            true
        });
        config::save_profiles(&self.state.profiles);
        self.toast_info(if recursive { rust_i18n::t!("folder_inherit_enabled").to_string() }
            else { rust_i18n::t!("folder_inherit_disabled").to_string() });
    }

    pub(crate) fn recent_folders(&self) -> Vec<PathBuf> {
        use fldr_model::profiles::RecentFoldersFeature;
        self.state
            .profiles
            .active()
            .scoped::<RecentFoldersFeature>()
    }

    pub(crate) fn push_recent_folder(&mut self, path: &std::path::Path) {
        if fldr_core::vault::live::is_private(path) { return; }
        if self.drag_hover.navigation_is_provisional() {
            return;
        }
        use fldr_model::profiles::RecentFoldersFeature;
        let mut recent = self
            .state
            .profiles
            .active()
            .scoped::<RecentFoldersFeature>();
        recent.retain(|p| p != path);
        recent.push(path.to_path_buf());
        if recent.len() > 50 {
            recent.remove(0);
        }
        self.state
            .profiles
            .active_mut()
            .set_scoped::<RecentFoldersFeature>(&recent);
        fldr_core::util::config::refresh_bookmark_volumes(&mut self.state.profiles);
    }

    /// Single entry point for all navigation. Handles history, watcher lifecycle,
    /// recent folders, begin_navigation, focused_tile, and spawn_list.
    pub(crate) fn navigate_to(&mut self, tab_id: TileId, mut loc: Location, kind: NavKind) {
        #[cfg(feature = "provider-host")]
        if matches!(loc, Location::Remote { .. }) && !self.ext_registry.is_enabled("cloud") {
            return;
        }
        if let Location::Directory(path) = &mut loc {
            loc = Location::from_path(std::mem::take(path));
        }
        if !matches!(loc, Location::Network(..) | Location::Portable(_)) && fldr_core::vault::live::is_private(&loc.display_path()) && !self.owns_native_vault_path(&loc.display_path()) {
            self.toast_error(rust_i18n::t!("vault_access_denied").to_string()); return;
        }
        if let Location::Archive { archive, .. } = &loc {
            if fldr_core::vault::live::is_private(archive) {
                self.process_actions(vec![crate::input::action::Action::Open(vec![archive.clone()])]);
                return;
            }
        }
        if let Some(path) = loc.fs_dir() {
            if fldr_core::vault::is_private_path(path) { self.state.focused_tile = tab_id; }
            if self.try_open_vault(path) { return; }
        }
        let tab_id = match self.resolve_pane(tab_id) {
            Some(id) => id,
            None => return,
        };
        if let Location::NetworkServer(server) = &loc {
            let same_pending_server = self.state.tab_states.get(&tab_id)
                .is_some_and(|state| state.network_listing_pending)
                && matches!(self.tab_data_for(tab_id).map(|tab| &tab.location),
                    Some(Location::NetworkServer(current)) if current.eq_ignore_ascii_case(server));
            if same_pending_server && matches!(kind, NavKind::Push) {
                self.activate_tab(tab_id);
                return;
            }
        }
        self.leave_statistics_viewport(tab_id);
        self.pc_panes.remove(&tab_id);
        use crate::ui::thumbnail_demand::Owner;
        self.thumb_demand.retain(&self.thumb_wanted,
            |owner| !matches!(owner, Owner::Grid(id) | Owner::Inspector(id) if id == tab_id));
        self.cancel_restored_listing(tab_id);
        fldr_core::fs::paths::normalize_wsl_location_path(&mut loc);
        #[cfg(feature = "provider-host")]
        let _ = self.cloud_tx.send(fldr_core::cloud::CloudCmd::CancelList { tab: tab_id });
        if let Some(from) = self.tab_data_for(tab_id).map(|pane| pane.location.clone()) {
            self.pane_view_transitions.entry(tab_id).or_default()
                .navigate(&from, &loc, matches!(kind, NavKind::Back));
        }
        self.file_filter_projections.remove(&tab_id);
        self.tree_loading.retain(|(pane, _), _| *pane != tab_id);
        self.rubber = None;
        self.pending_folder_click = None;
        // A glide belongs to its current listing, never to the next folder.
        if let Some(handle) = self.scroll_handles.get(&tab_id) {
            let scroll = &handle.0.borrow().base_handle;
            scroll.set_offset(scroll.offset());
        }
        for ((pane, _), handle) in &self.miller_scroll_handles {
            if *pane == tab_id {
                let scroll = &handle.0.borrow().base_handle;
                scroll.set_offset(scroll.offset());
            }
        }

        let folder_views = matches!(loc, Location::Directory(_))
            .then(|| config::folder_view_prefs(self.state.profiles.active()));
        let sticky_search = self.state.settings.filter_sticky
            && self.tab_data_for(tab_id).is_some_and(|tab| tab.location.fs_dir().is_some())
            && loc.fs_dir().is_some();

        // ── 1. History manipulation ──────────────────────────────────────────
        if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tab_id) {
            #[cfg(feature = "provider-host")]
            if matches!(loc, Location::Remote { .. }) && matches!(pane.view_mode,
                fldr_model::settings::ViewMode::Tree | fldr_model::settings::ViewMode::Miller) {
                pane.view_mode = fldr_model::settings::ViewMode::Details;
            }
            let old = pane.location.clone();
            pane.breadcrumb_trail = match (old.fs_dir(), loc.fs_dir()) {
                (Some(old), Some(new)) => {
                    pane.breadcrumb_trail.as_ref().filter(|trail| trail.starts_with(new)).cloned()
                        .or_else(|| (old != new && old.starts_with(new)).then(|| old.to_path_buf()))
                }
                _ => None,
            };
            match kind {
                NavKind::Push => {
                    if old != loc {
                        pane.history.push(old);
                        pane.history_forward.clear();
                    }
                }
                NavKind::Back => {
                    pane.history_forward.push(old);
                }
                NavKind::Forward => {
                    pane.history.push(old);
                }
            }
            pane.location = loc.clone();
            pane.volume_serial = None;
            pane.reconcile_volume(&self.mounted_volumes);
            pane.details_columns = None;
            if let Some(prefs) = &folder_views {
                apply_folder_view_pref(pane, prefs);
            }
        }

        // ── 2. Watcher lifecycle ─────────────────────────────────────────────
        // Only Directory locations get a watcher; entering an archive/tag/remote
        // drops any lingering watcher for this pane (fixes stale-watcher bug on back).
        match &loc {
            Location::Directory(path) => {
                self.ensure_pane_watcher(tab_id, path.clone());
            }
            _ => {
                self.watchers.remove(&tab_id);
            }
        }

        // ── 3. Recent folders (Directory only) ──────────────────────────────
        if let Location::Directory(path) = &loc {
            self.push_recent_folder(path);
        }

        // ── 4. Begin navigation ──────────────────────────────────────────────
        let had_entries = self
            .state
            .tab_states
            .get(&tab_id)
            .is_some_and(|ts| !ts.entries.is_empty());
        if let Some(ts) = self.state.tab_states.get_mut(&tab_id) {
            ts.begin_navigation_preserving_filter(sticky_search);
        }
        self.typed_selection = None;
        // Drop the pane's filter input so its stale text can't re-apply the old
        // filter to the new directory through the bottom-bar value sync.
        self.search_inputs.remove(&tab_id);
        self.state.clear_preview(tab_id);
        self.preview_textures.remove(&tab_id);
        self.multi_textures.remove(&tab_id);
        self.preview_editor = None;

        // ── 5. Stale drag geometry ───────────────────────────────────────────
        // Navigating mid-drag (spring-load) leaves this pane's row-level hover
        // targets and OLE zone dest pointing at the *previous* listing — a drop
        // would route to a folder that is no longer on screen. Prune the row
        // targets (the next prepaint re-registers fresh ones; meanwhile the
        // pane-bounds fallback reads the live location) and rewrite the OLE
        // zone dest in place, since the nested DoDragDrop loop may resolve a
        // drop before the next frame recommits zones.
        {
            self.pending_drag_hover_targets.retain(|target| {
                !matches!(&target.id,
                    crate::ui::drag_hover::DragHoverId::Folder(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Column(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Breadcrumb(pane, _)
                    | crate::ui::drag_hover::DragHoverId::Chrome(_, pane) if *pane == tab_id)
            });
            self.row_rects.borrow_mut().remove(&tab_id);
            #[cfg(windows)]
            if let Some(dnd) = &self.dnd {
                if let Some(mut zones) = dnd.zones.lock().or_else(fldr_model::sync::recover).ok() {
                    match crate::ui::drag_hover::location_drop_command(&loc) {
                        crate::ui::drag_hover::DragHoverDropCommand::TransferTo(dest) => {
                            zones.set_dest_for_pane(tab_id.0, dest);
                        }
                        _ => zones.remove_pane(tab_id.0),
                    }
                }
            }
        }

        // ── 6. Focused tile + listing ────────────────────────────────────────
        self.state.focused_tile = tab_id;
        self.spawn_list(tab_id, loc);
        #[cfg(windows)]
        self.publish_native_drop_snapshot();
        // Keep an already-painted pane mounted until BgResult atomically replaces
        // it. Repainting the empty begin_navigation state caused a visible flash.
        // New/empty panes still need their initial loading state painted.
        if !had_entries {
            self.dirty_panes.insert(tab_id);
        }
    }

    /// Persist a per-folder view/sort pref (F3 #14). No-op when `pref` is `None`
    /// (non-directory locations don't get remembered).
    pub(crate) fn save_folder_view_pref(
        &mut self,
        pref: Option<(PathBuf, FolderViewPref)>,
    ) -> bool {
        let Some((path, mut pref)) = pref else { return false; };
        if fldr_core::vault::live::is_private(&path) { return false; }
        let changed = config::update_folder_view_prefs(self.state.profiles.active_mut(), |prefs| {
            if let Some(previous) = prefs.get_exact(&path) {
                pref.recursive = previous.recursive;
                if previous == pref {
                    return false;
                }
            }
            prefs.set(path, pref);
            true
        });
        if changed {
            config::save_profiles(&self.state.profiles);
        }
        changed
    }

    // ── Thin public wrappers ──────────────────────────────────────────────────

    /// Navigate to an explicit local destination, regardless of the source account.
    pub(crate) fn navigate(&mut self, tab_id: TileId, path: PathBuf) {
        self.navigate_to(tab_id, Location::Directory(path), NavKind::Push);
    }

    /// Entry activation carries its source location. Remote names that resemble
    /// Windows paths must still stay remote; sidebar/local destinations use navigate.
    pub(crate) fn navigate_entry(&mut self, tab_id: TileId, path: PathBuf) {
        let loc = entry_destination(self.tab_data_for(tab_id).map(|td| &td.location), path);
        self.navigate_to(tab_id, loc, NavKind::Push);
    }

    pub(crate) fn navigate_back(&mut self, tab_id: TileId) {
        let prev = match self.state.pane_tree.tiles.get_mut(tab_id) {
            Some(Tile::Pane(pane)) => pane.history.pop(),
            _ => None,
        };
        if let Some(loc) = prev {
            self.navigate_to(tab_id, loc, NavKind::Back);
        }
    }

    pub(crate) fn navigate_forward(&mut self, tab_id: TileId) {
        let next = match self.state.pane_tree.tiles.get_mut(tab_id) {
            Some(Tile::Pane(pane)) => pane.history_forward.pop(),
            _ => None,
        };
        if let Some(loc) = next {
            self.navigate_to(tab_id, loc, NavKind::Forward);
        }
    }

    pub(crate) fn navigate_up(&mut self, tab_id: TileId) {
        #[cfg(windows)]
        if let Some(mount) = &self.vault_mount {
            if self.tab_data_for(tab_id).and_then(|tab| tab.location.fs_dir()) == Some(mount.path()) {
                if let Some(parent) = mount.root().parent() {
                    self.navigate(tab_id, parent.to_path_buf()); return;
                }
            }
        }
        let parent = self
            .tab_data_for(tab_id)
            .and_then(|td| td.location.ascend());
        if let Some(loc) = parent {
            self.navigate_to(tab_id, loc, NavKind::Push);
        }
    }

    /// Enter an archive file or navigate to a subdirectory within one already open.
    pub(crate) fn navigate_into_archive(
        &mut self,
        tab_id: TileId,
        archive: PathBuf,
        inner: PathBuf,
    ) {
        let loc = Location::Archive { archive, inner };
        self.navigate_to(tab_id, loc, NavKind::Push);
    }

    /// Shared file activation for flat, Tree and Miller views. Virtual paths
    /// must be extracted before opening; local archives stay inside FLDR.
    pub(crate) fn activate_file_path(&mut self, tile: TileId, path: PathBuf, archive_root: Option<PathBuf>) {
        if let Some(archive) = archive_root {
            let open_id = self.state.next_op_id();
            self.rt.spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    #[allow(clippy::disallowed_methods)] // reason: background extraction
                    let result = (|| -> anyhow::Result<()> {
                        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
                        let dir = std::env::temp_dir().join("fldr-open").join(format!("{}-{stamp}-{open_id}", std::process::id()));
                        std::fs::create_dir_all(&dir)?;
                        let dest = dir.join(path.file_name().unwrap_or_default());
                        let provider = fldr_core::fs::archive::open(&archive)
                            .ok_or_else(|| anyhow::anyhow!("Cannot open archive"))?;
                        provider.extract_to(&path, &dest)?;
                        open::that(dest)?;
                        Ok(())
                    })();
                    if let Err(error) = result { tracing::warn!(%error, "archive file activation failed"); }
                }).await;
            });
            return;
        }
        #[cfg(feature = "provider-host")]
        if self.open_remote_paths_for(tile, &[path.clone()]) { return; }
        if fldr_core::fs::archive::is_archive_path(&path) {
            self.navigate_into_archive(tile, path, PathBuf::new());
        } else {
            self.spawn_open_files(vec![path]);
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn resolve_pane(&self, tab_id: TileId) -> Option<TileId> {
        if matches!(self.state.pane_tree.tiles.get(tab_id), Some(Tile::Pane(_))) {
            return Some(tab_id);
        }
        let focused = self.state.focused_tile;
        if matches!(self.state.pane_tree.tiles.get(focused), Some(Tile::Pane(_))) {
            return Some(focused);
        }
        self.state.all_pane_tile_ids().into_iter().next()
    }

    /// Dispatch a background listing based on location type (for refresh/toggle-hidden).
    /// Does NOT manipulate history or begin_navigation; use `navigate_to` for navigation.
    pub(crate) fn dispatch_list(
        &mut self,
        tab_id: TileId,
        loc: Location,
        col: fldr_model::file_entry::SortColumn,
        dir: fldr_model::file_entry::SortDir,
    ) {
        self.cancel_restored_listing(tab_id);
        // Cancelling spring-loaded navigation restores the old location and
        // dispatches directly, bypassing navigate_to.
        #[cfg(windows)]
        if !matches!(loc, Location::Portable(_)) {
            self.portable.close(tab_id);
        }
        if !matches!(loc,Location::Network(..)){
            if self.rubber.as_ref().is_some_and(|r| r.target==crate::app::RubberTarget::Pane(tab_id)) && self.net.listed(tab_id){
                self.rubber=None;
            }
            self.net.clear_tab(tab_id);
        }
        match loc {
            Location::Directory(path) => self.spawn_list_dir(tab_id, path, col, dir),
            Location::Archive { archive, inner } => {
                self.spawn_list_archive(tab_id, archive, inner, col, dir);
            }
            Location::Tag(tag) => {
                let op_id = self.state.next_op_id();
                let ts = self.state.tab_states.entry(tab_id).or_default();
                ts.load_state = fldr_model::tab::LoadState::Loading;
                ts.last_nav_op_id = op_id;
                let _ = self
                    .tag_db_tx
                    .send(fldr_core::fs::tag_db::TagDbCmd::QueryPathsForTag(tag));
            }
            Location::RecycleBin => {
                self.spawn_list_recycle_bin(tab_id, col, dir);
            }
            Location::Portable(_) => {
                #[cfg(windows)]
                self.portable.request_listing(tab_id);
                // Retire late filesystem completions, including unscoped listings.
                let id = self.state.next_op_id();
                let state = self.state.tab_states.entry(tab_id).or_default();
                state.cancel_listing();
                state.last_nav_op_id = id;
                state.set_entries(std::sync::Arc::new([]));
                state.load_state = fldr_model::tab::LoadState::Loaded;
                self.dirty_panes.insert(tab_id);
            }
            Location::ThisPc => {
                let id = self.state.next_op_id();
                let state = self.state.tab_states.entry(tab_id).or_default();
                state.last_nav_op_id = id;
                state.load_state = fldr_model::tab::LoadState::Loaded;
                self.dirty_panes.insert(tab_id);
                fldr_core::fs::mounts::refresh_drives();
            }
            Location::NetworkServer(server) => self.spawn_list_network_server(tab_id, server),
            Location::Network(..) => self.queue_network_listing(tab_id),
            #[cfg(feature = "provider-host")]
            Location::Remote { id, path } => {
                self.spawn_list_remote(tab_id, id, path);
            }
        }
    }
}

fn entry_destination(current: Option<&Location>, path: PathBuf) -> Location {
    #[cfg(feature = "provider-host")]
    if let Some(Location::Remote { id, .. }) = current {
        return Location::Remote { id: id.clone(), path: path.to_string_lossy().into_owned() };
    }
    if let Some(Location::Archive { archive, .. }) = current {
        return Location::Archive { archive: archive.clone(), inner: path };
    }
    Location::Directory(path)
}

#[cfg(all(test, feature = "provider-host"))]
mod cloud_navigation_tests {
    use super::*;

    #[test]
    fn entry_destinations_keep_source_account_even_for_absolute_looking_names() {
        let remote = Location::Remote { id: "drive-2".into(), path: "docs".into() };
        let local = std::env::temp_dir().join("Downloads");
        assert_eq!(entry_destination(Some(&Location::Directory(local.clone())), local.clone()), Location::Directory(local));
        assert_eq!(entry_destination(Some(&remote), "docs/sub".into()),
            Location::Remote { id: "drive-2".into(), path: "docs/sub".into() });
        assert_eq!(entry_destination(Some(&Location::Remote { id: "drive-1".into(), path: "".into() }), "docs/sub".into()),
            Location::Remote { id: "drive-1".into(), path: "docs/sub".into() });
        assert_eq!(entry_destination(Some(&remote), r"C:\Users\example".into()),
            Location::Remote { id: "drive-2".into(), path: r"C:\Users\example".into() });
    }
}
