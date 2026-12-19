//! External item requests are tab-local. Create/rename operations have a
//! separate pending selection and must not block another window's request.
use super::App;
use atlas_model::{
    app_state::BgResult,
    file_entry::FileEntry,
    location::Location,
    pane::TabId,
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
            let Some(row) = target_index(&root.entries, path) else {
                return false;
            };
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

impl App {
    #[cfg(windows)]
    pub(crate) fn open_reveal(
        &mut self,
        folder: PathBuf,
        path: PathBuf,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        let current = self.state.focused_tile;
        // Leave filtered/search tabs intact. A clean tab can show the whole
        // directory without changing the user's existing projection.
        let reusable = |id: &TabId| {
            self.tab_data_for(*id).is_some_and(|tab| {
                tab.location.fs_dir() == Some(folder.as_path())
                    && !tab.is_branch_view
                    && tab.show_files
                    && tab.show_folders
                    && tab.collapsed_groups.is_empty()
            }) && self.state.tab_states.get(id).is_some_and(|state| {
                !state.search.active
                    && state.filter.is_empty()
                    && state.category.is_none()
                    && !matches!(state.load_state, LoadState::Error(_))
            }) && !self.tab_closing.contains_key(id)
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
                && self.type_filters.get(id).is_none_or(|set| set.is_empty())
                && self.size_filters.get(id).is_none_or(|set| set.is_empty())
        };
        let existing = Some(current)
            .filter(reusable)
            .or_else(|| self.state.all_pane_tile_ids().into_iter().find(reusable));
        if let Some(id) = existing {
            self.activate_tab(id);
        } else {
            self.new_tab_with_path(current, folder);
            if self.state.focused_tile == current {
                return false;
            }
        }
        let id = self.state.focused_tile;
        self.request_reveal(id, path);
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
        } else if check_missing && !atlas_core::vault::live::is_private(&path) {
            // A download may finish before the pane's watcher delivers the
            // change. Check just this item once, never re-list the directory.
            let op_id = state.last_nav_op_id;
            state.pending_reveal = Some(path.clone());
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let entry = atlas_core::fs::list::entry_for_path(&path).await;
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
    use atlas_model::file_entry::{EntryDirectory, FileKind};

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
