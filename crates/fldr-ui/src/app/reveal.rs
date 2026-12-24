//! External item requests are tab-local. Create/rename operations have a
//! separate pending selection and must not block another window's request.
use super::App;
use fldr_model::{
    app_state::BgResult,
    file_entry::FileEntry,
    location::Location,
    pane::{TabData, TabId},
    settings::ViewMode,
    tab::{LoadState, MillerColumn, TabState},
};
use std::path::{Path, PathBuf};

fn target_index(entries: &[FileEntry], path: &Path) -> Option<usize> {
    // Prefer an exact identity even on case-sensitive Windows directories.
    let name = path.file_name()?;
    let mut folded = None;
    let mut ambiguous = false;
    for (index, entry) in entries.iter().enumerate() {
        if entry.matches_path(path) {
            return Some(index);
        }
        if let Some((parent, child)) = entry.ordinary_child() {
            if child.eq_ignore_ascii_case(name) && Some(parent) == path.parent() {
                ambiguous |= folded.replace(index).is_some();
            }
        }
    }
    folded.filter(|_| !ambiguous)
}

fn select_target(state: &mut TabState, mode: &ViewMode, path: &Path) -> bool {
    let (selection, row) = match mode {
        ViewMode::Tree => {
            let Some(index) = target_index(&state.entries, path) else {
                return false;
            };
            let Some(row) = state
                .visible_tree_rows_snapshot()
                .iter()
                .position(|(entry, ..)| std::ptr::eq(*entry, &state.entries[index]))
            else {
                return false;
            };
            (&mut state.selection, row)
        }
        ViewMode::Miller => {
            // The header can supply the root directly, with no MillerListed
            // event. Use the same final listing even before the first paint.
            let Some(parent) = path.parent() else {
                return false;
            };
            // Do not discard a column trail for a missing download. As this
            // is an unfiltered root, the synchronized indices are identical.
            if state.category.is_some() {
                return false;
            }
            let Some(row) = target_index(&state.entries, path) else {
                return false;
            };
            let location = Location::Directory(parent.to_owned());
            let columns = &mut state.miller.columns;
            columns.truncate(1);
            if columns
                .first()
                .is_none_or(|column| column.location != location)
            {
                *columns = vec![MillerColumn::new(location.clone())];
            }
            state.miller.focused = 0;
            state.sync_miller_root(&location);
            let root = &mut state.miller.columns[0];
            // A separate column load started before the reveal is now stale.
            root.op_id = 0;
            (&mut root.selection, row)
        }
        _ => {
            let Some(index) = target_index(&state.entries, path) else {
                return false;
            };
            (&mut state.selection, index)
        }
    };
    selection.clear();
    selection.selected.insert(row);
    selection.keyboard_cursor = Some(row);
    selection.selection_anchor = Some(row);
    selection.last_clicked_index = Some(row);
    state.selection.scroll_to_selected = true;
    state.reveal_after_layout = true;
    true
}

/// A watcher delta in a large listing is appended first and sorted off
/// thread. Wait for the final ordering and viewport before spending the
/// one-shot scroll. A stale sort from a previous navigation cannot block it.
pub(crate) fn reveal_layout_ready(state: &TabState) -> bool {
    state.reveal_after_layout
        && state.pending_summary.is_none()
        && !state
            .background_sort
            .is_some_and(|(op, _)| op == state.last_nav_op_id)
}

#[cfg(windows)]
fn reusable_folder(tab: &TabData, folder: &Path) -> bool {
    tab.location.fs_dir() == Some(folder)
        && !tab.is_branch_view
        && tab.show_files
        && tab.show_folders
        && tab.collapsed_groups.is_empty()
}

/// A cold launch restores the primary window synchronously and other windows
/// only after the first frame. Restore a matching same-profile window first,
/// so the request can use its existing tab without opening a duplicate.
#[cfg(windows)]
pub(crate) fn prefer_reveal_session(
    sessions: &mut [fldr_core::util::config::WindowSession],
    folder: &Path,
) {
    let Some(primary) = sessions.first() else {
        return;
    };
    if let Some(index) = sessions.iter().position(|session| {
        session.profile == primary.profile
            && session.tree.tiles.iter().any(|(_, tile)| {
                matches!(tile, fldr_model::layout_tree::Tile::Pane(tab) if reusable_folder(tab, folder))
            })
    }) {
        sessions[..=index].rotate_right(1);
    }
}

impl App {
    #[cfg(windows)]
    pub(super) fn reveal_tab(&self, folder: &Path) -> Option<TabId> {
        // Leave filtered/search tabs intact. A clean tab can show the whole
        // directory without changing the user's existing projection.
        let reusable = |id: &TabId| {
            self.tab_data_for(*id)
                .is_some_and(|tab| reusable_folder(tab, folder))
                && self.state.tab_states.get(id).is_some_and(|state| {
                    !state.search.active
                        && !state.path_edit.editing
                        && state.filter.is_empty()
                        && state.category.is_none()
                        && !matches!(state.load_state, LoadState::Error(_))
                })
                && !self.tab_closing.contains_key(id)
                && !self.pane_closing.contains_key(id)
                && !self.space_lens.contains_key(id)
                && !self
                    .rename_edit
                    .as_ref()
                    .is_some_and(|edit| edit.pane == *id)
                && !self
                    .pending_select
                    .as_ref()
                    .is_some_and(|(pane, _)| pane == id)
                && !self
                    .pending_batch_select
                    .as_ref()
                    .is_some_and(|(pane, ..)| pane == id)
                && self.type_filters.get(id).is_none_or(|set| set.is_empty())
                && self.size_filters.get(id).is_none_or(|set| set.is_empty())
        };
        Some(self.state.focused_tile).filter(reusable).or_else(|| {
            self.state
                .tab_states
                .keys()
                .find(|id| reusable(id))
                .copied()
        })
    }

    #[cfg(windows)]
    pub(crate) fn open_reveal(
        &mut self,
        folder: PathBuf,
        path: Option<PathBuf>,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        let current = self.state.focused_tile;
        if let Some(id) = self.reveal_tab(&folder) {
            self.activate_tab(id);
        } else {
            self.new_tab_with_path(current, folder);
            if self.state.focused_tile == current {
                return false;
            }
        }
        let id = self.state.focused_tile;
        if let Some(path) = path {
            self.request_reveal(id, path);
        }
        self.notify_pane(id, cx);
        true
    }

    pub(crate) fn request_reveal(&mut self, tab: TabId, path: PathBuf) {
        if let Some(state) = self.state.tab_states.get_mut(&tab) {
            state.pending_reveal = Some(path);
            self.view_selection_pending.remove(&tab);
            self.view_scroll_pending.remove(&tab);
            self.resolve_reveal(tab, true);
        }
    }

    pub(super) fn resolve_reveal(&mut self, tab: TabId, check_missing: bool) {
        let Some(state) = self.state.tab_states.get(&tab) else {
            return;
        };
        if state.pending_reveal.is_none() || state.load_state != LoadState::Loaded {
            return;
        }
        let Some(data) = self.tab_data_for(tab) else {
            return;
        };
        let mode = data.view_mode.clone();
        let matches =
            data.location.fs_dir() == state.pending_reveal.as_deref().and_then(Path::parent);
        let Some(state) = self.state.tab_states.get_mut(&tab) else {
            return;
        };
        let Some(path) = state.pending_reveal.take().filter(|_| matches) else {
            return;
        };
        if select_target(state, &mode, &path) {
            self.state.clear_preview(tab);
        } else if check_missing && !fldr_core::vault::live::is_private(&path) {
            // A download may finish before the pane's watcher delivers the
            // change. Check just this item once, never re-list the directory.
            let op_id = state.last_nav_op_id;
            state.pending_reveal = Some(path.clone());
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let entry = fldr_core::fs::list::entry_for_path(&path).await;
                let _ = tx.send(BgResult::RevealEntry {
                    tab,
                    op_id,
                    path,
                    entry,
                });
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fldr_model::file_entry::{EntryDirectory, FileKind};

    fn item(name: &str, kind: FileKind) -> FileEntry {
        FileEntry::from_directory_child(
            name.as_ref(),
            EntryDirectory::new(r"C:\Downloads".into()),
            kind,
            None,
            None,
            false,
        )
    }

    #[test]
    fn reveal_large_listing_and_refresh_keep_the_selected_identity() {
        let mut entries: Vec<_> = (0..5000)
            .map(|i| item(&format!("{i}.txt"), FileKind::File))
            .collect();
        entries.push(item("測試 # & 50%, final.txt", FileKind::File));
        let path = entries.last().unwrap().path();
        let mut state = TabState::default();
        state.set_entries(entries.into());
        for mode in [
            ViewMode::Details,
            ViewMode::List,
            ViewMode::Grid,
            ViewMode::Tree,
            ViewMode::Miller,
        ] {
            assert!(select_target(&mut state, &mode, &path));
            assert_eq!(state.selected_entries(&mode)[0].path(), path);
            assert!(state.selection.scroll_to_selected);
            let mut refreshed = state.entries.to_vec();
            refreshed.reverse();
            state.mutate_preserving_selection(mode == ViewMode::Tree, |tab| {
                tab.set_entries(refreshed.into())
            });
            if mode == ViewMode::Miller {
                state.sync_miller_root(&Location::Directory(path.parent().unwrap().to_owned()));
            }
            assert_eq!(state.selected_entries(&mode)[0].path(), path);
            state.selection.clear();
        }
    }

    #[test]
    fn reveal_tree_uses_visible_rows_and_missing_files_do_not_select_a_neighbor() {
        let mut state = TabState::default();
        let folder = item("folder", FileKind::Dir);
        let path = folder.path();
        state.tree.expanded.insert(path.clone());
        state
            .tree
            .children
            .insert(path, vec![item("child", FileKind::File)].into());
        let file = item("target", FileKind::File);
        let target = file.path();
        state.set_entries(vec![folder, file].into());
        assert!(!select_target(
            &mut state,
            &ViewMode::Tree,
            Path::new(r"C:\Downloads\missing")
        ));
        assert!(state.selection.selected.is_empty());
        assert!(select_target(&mut state, &ViewMode::Tree, &target));
        assert_eq!(state.selection.keyboard_cursor, Some(2));
        assert_eq!(state.selected_entries(&ViewMode::Tree)[0].path(), target);
    }

    #[test]
    fn reveal_prefers_exact_names_and_rejects_ambiguous_case_matches() {
        let rows = [
            item("NAME.txt", FileKind::File),
            item("name.txt", FileKind::File),
        ];
        assert_eq!(
            target_index(&rows, Path::new(r"C:\Downloads\name.txt")),
            Some(1)
        );
        assert_eq!(
            target_index(&rows, Path::new(r"C:\Downloads\Name.txt")),
            None
        );
        assert_eq!(
            target_index(&rows, Path::new(r"C:\Elsewhere\name.txt")),
            None
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn reveal_new_polish_download_in_a_long_local_path() {
        use crate::app::windowing::incoming::Request;
        use fldr_core::fs::list::{entry_for_path, list_dir};
        use fldr_model::pane::FolderOrder;
        use std::{fs, os::windows::ffi::OsStrExt};

        let root = std::env::temp_dir().join(format!("FLDR-reveal-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let folder = root
            .join("Folder z odstępami ".repeat(8) + "A")
            .join("Długi katalog ".repeat(8) + "B");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("Zażółć gęślą jaźń, 100% & 🔎.css");
        assert!(file.as_os_str().encode_wide().count() > 260);
        let mut state = TabState::default();
        state.set_entries(
            list_dir(
                &folder,
                false,
                Default::default(),
                Default::default(),
                FolderOrder::default(),
            )
            .await
            .unwrap()
            .into(),
        );
        fs::write(&file, b"body {}").unwrap();
        let request = Request::parse(&["--select".into(), file.clone()]).unwrap();
        assert_eq!(request.folder, folder);
        let path = request.selection.unwrap();
        assert!(!select_target(&mut state, &ViewMode::Details, &path));
        let delta = entry_for_path(&path).await.unwrap();
        assert!(!delta.is_hidden() && !delta.is_system());
        state.set_entries(vec![delta].into());
        assert!(select_target(&mut state, &ViewMode::Details, &path));
        assert_eq!(state.selected_entries(&ViewMode::Details)[0].path(), file);
        let fresh = list_dir(
            &folder,
            false,
            Default::default(),
            Default::default(),
            FolderOrder::default(),
        )
        .await
        .unwrap();
        state.mutate_flat_with(&folder, |p| p, |tab| tab.set_entries(fresh.into()));
        assert_eq!(state.selected_entries(&ViewMode::Details)[0].path(), file);
        fs::remove_file(file).unwrap();
        fs::remove_dir(&folder).unwrap();
        fs::remove_dir(folder.parent().unwrap()).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn reveal_restores_an_existing_unfiltered_window_within_the_same_profile() {
        use fldr_core::util::config::WindowSession;
        use fldr_model::layout_tree::{Tile, Tree};

        let session = |profile: &str, folder: &str, show_files: bool| {
            let mut tree = Tree::empty();
            let mut data = TabData::with_view(folder.into(), ViewMode::Details, 64., false);
            data.show_files = show_files;
            let focused = tree.tiles.insert_pane(data);
            tree.root = Some(tree.tiles.insert_tab_tile(vec![focused]));
            WindowSession {
                tree,
                focused,
                geometry: None,
                profile: Some(profile.into()),
                workspace: None,
            }
        };
        let mut sessions = [
            session("work", r"C:\Projects", true),
            session("home", r"C:\Downloads", true),
            session("work", r"C:\Downloads", false),
            session("work", r"C:\Downloads", true),
        ];
        let primary = |sessions: &[WindowSession]| {
            let first = &sessions[0];
            let Some(Tile::Pane(tab)) = first.tree.tiles.get(first.focused) else {
                panic!()
            };
            (
                first.profile.clone().unwrap(),
                tab.location.display_path(),
                tab.show_files,
            )
        };
        let path = Path::new(r"C:\Downloads\Zażółć gęślą jaźń.txt");
        prefer_reveal_session(&mut sessions[..3], path.parent().unwrap());
        assert_eq!(
            primary(&sessions),
            ("work".into(), r"C:\Projects".into(), true)
        );
        prefer_reveal_session(&mut sessions, path.parent().unwrap());
        assert_eq!(
            primary(&sessions),
            ("work".into(), r"C:\Downloads".into(), true)
        );
        prefer_reveal_session(&mut sessions, Path::new(r"C:\other"));
        assert_eq!(
            primary(&sessions[1..]),
            ("work".into(), r"C:\Projects".into(), true)
        );
    }

    #[test]
    fn reveal_scrolls_to_the_sorted_download_after_the_summary() {
        let mut state = TabState::default();
        let mut entries: Vec<_> = (0..8192)
            .map(|i| item(&format!("{i:04}.txt"), FileKind::File))
            .collect();
        let download = item("6000-Żółć.txt", FileKind::File);
        let path = download.path();
        entries.push(download);
        state.set_entries(entries.into());
        state.last_nav_op_id = 37;
        state.background_sort = Some((37, state.entries_version));
        assert!(select_target(&mut state, &ViewMode::Details, &path));
        assert!(!reveal_layout_ready(&state));
        let mut sorted = state.entries.to_vec();
        let download = sorted.pop().unwrap();
        sorted.insert(6000, download);
        state.mutate_flat_with(
            path.parent().unwrap(),
            |p| p,
            |s| s.set_entries(sorted.into()),
        );
        state.background_sort = None;
        state.pending_summary = Some((37, state.entries_version));
        assert!(!reveal_layout_ready(&state));
        state.pending_summary = None;
        state.background_sort = Some((36, 1));
        assert!(reveal_layout_ready(&state));
        assert_eq!(state.selection.keyboard_cursor, Some(6000));
        assert!(state.selection.scroll_to_selected);
        let offset =
            crate::ui::dg::scroll::keyboard_target(6000. * 24., 24., 480., 0., 8193. * 24. - 480.);
        assert!(offset <= 6000. * 24. && 6001. * 24. <= offset + 480.);
    }

    #[test]
    fn reveal_missing_file_preserves_the_miller_column_trail() {
        let mut state = TabState::default();
        for folder in [r"C:\Downloads", r"C:\Downloads\Archive"] {
            state
                .miller
                .columns
                .push(MillerColumn::new(Location::Directory(folder.into())));
        }
        state.miller.focused = 1;
        assert!(!select_target(
            &mut state,
            &ViewMode::Miller,
            Path::new(r"C:\Downloads\missing")
        ));
        assert_eq!(state.miller.focused, 1);
        assert_eq!(state.miller.columns.len(), 2);
    }

    #[test]
    fn reveal_survives_listing_replacement_but_not_navigation() {
        let mut state = TabState::default();
        let path = PathBuf::from(r"C:\Downloads\file");
        state.pending_reveal = Some(path.clone());
        state.start_listing();
        state.set_entries(vec![item("preview", FileKind::File)].into());
        state.start_listing();
        assert_eq!(state.pending_reveal, Some(path));
        state.begin_navigation();
        assert!(state.pending_reveal.is_none());
    }
}
