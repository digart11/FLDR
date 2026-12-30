use crate::app::App;
use crate::input::action::{Action, SelectionMove};
use fldr_model::file_entry::FileKind;
use fldr_model::layout_tree::Tile;
use fldr_model::settings::ViewMode;
use std::path::PathBuf;
use std::time::Instant;

impl App {
    pub(crate) fn open_location_finder_or_editor(&mut self) {
        self.process_actions([Action::EditLocation(self.state.focused_tile)]);
    }

    fn clear_focused_selection(&mut self) -> bool {
        let mut cleared = !self.dropzone_selection.selected.is_empty();
        self.dropzone_selection.clear();

        let tile = self.state.focused_tile;
        let is_miller = self
            .tab_data_for(tile)
            .is_some_and(|tab| tab.view_mode == ViewMode::Miller);
        let Some(ts) = self.state.tab_states.get_mut(&tile) else {
            return cleared;
        };
        if is_miller {
            if let Some(col) = ts.miller.columns.get_mut(ts.miller.focused) {
                cleared |= !col.selection.selected.is_empty();
                col.selection.clear();
            }
        } else {
            cleared |= !ts.selection.selected.is_empty();
            ts.selection.clear();
        }
        cleared
    }

    #[inline]
    pub(crate) fn process_actions(&mut self, actions: impl IntoIterator<Item = Action>) {
        for action in actions {
            self.observe_guide(&action);
            match action {
                Action::ParkInFileDock(paths) => {
                    if self.state.active_tab_data().is_some_and(|tab| matches!(tab.location, fldr_model::location::Location::Directory(_))) {
                        crate::ui::drag_hover::stage_paths(&mut self.state.sidebar_drop_zone, paths, true);
                    }
                }
                Action::CalculateFolderSize(tab) => self.request_folder_size(tab),
                Action::Navigate { tab, path } => self.navigate(tab, path),
                Action::NavigateLocation { tab, location } => {
                    self.navigate_to(tab, location, crate::app::nav::NavKind::Push)
                }
                Action::NavigateBack(tab_id) => self.navigate_back(tab_id),
                Action::NavigateForward(tab_id) => self.navigate_forward(tab_id),
                Action::NavigateUp(tab_id) => self.navigate_up(tab_id),
                Action::EditLocation(tab_id) => {
                    self.activate_tab(tab_id);
                    let path = self
                        .tab_data_for(tab_id)
                        .map(|pane| match &pane.location { fldr_model::location::Location::Network(_,p)=>p.as_str().to_owned(), other=>other.display_path().to_string_lossy().into_owned() });
                    if let (Some(path), Some(tab_state)) =
                        (path, self.state.tab_states.get_mut(&tab_id))
                    {
                        tab_state.path_edit.text = path;
                        tab_state.path_edit.editing = true;
                        tab_state.path_edit.focus = true;
                        tab_state.path_edit.error = None;
                        self.clear_chrome_drop_targets(tab_id);
                        #[cfg(windows)]
                        self.publish_native_drop_snapshot();
                        self.dirty_panes.insert(tab_id);
                    }
                }
                Action::NewTab(pane_id) => self.new_tab(pane_id),
                Action::NewTabFocused => {
                    let tabs_id = self
                        .state
                        .find_tabs_container(self.state.focused_tile)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(self.state.focused_tile);
                    self.new_tab(tabs_id);
                }
                Action::NewTabWithPath { pane, path } => self.new_tab_with_path(pane, path),
                Action::CloseTab(tab_id) => self.close_tab(tab_id),
                Action::ReopenClosedTab => self.reopen_closed_tab(),
                Action::DetachFocusedTab => self.detach_focused_tab(),
                Action::CloseFocusedTab => {
                    let tile = self.state.focused_tile;
                    self.close_tab(tile);
                }
                Action::FocusTab(tab_id) => {
                    self.activate_tab(tab_id);
                }
                Action::FocusNextTab => self.focus_next_tab(),
                Action::FocusPreviousTab => self.focus_prev_tab(),
                Action::FocusTabIndex(index) => {
                    let cur = self.state.focused_tile;
                    if let Some(container) = self.state.find_tabs_container(cur) {
                        let target = match self.state.pane_tree.tiles.get(container) {
                            Some(Tile::Container(fldr_model::layout_tree::Container::Tabs(
                                tabs,
                            ))) => tabs.children.get(index).copied(),
                            _ => None,
                        };
                        if let Some(target) = target {
                            self.activate_tab(target);
                        }
                    }
                }
                Action::MoveFocusedTabLeft | Action::MoveFocusedTabRight => {
                    let cur = self.state.focused_tile;
                    if let Some(container) = self.state.find_tabs_container(cur) {
                        let target = match self.state.pane_tree.tiles.get(container) {
                            Some(Tile::Container(fldr_model::layout_tree::Container::Tabs(
                                tabs,
                            ))) => {
                                let pos = tabs.children.iter().position(|id| *id == cur);
                                match (pos, matches!(action, Action::MoveFocusedTabLeft)) {
                                    (Some(pos), true) if pos > 0 => {
                                        tabs.children.get(pos - 1).copied()
                                    }
                                    (Some(pos), false) => tabs.children.get(pos + 1).copied(),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if let Some(target) = target {
                            if matches!(action, Action::MoveFocusedTabLeft) {
                                self.move_tab_before(cur, target);
                            } else {
                                self.move_tab_before(target, cur);
                                self.activate_tab(cur);
                            }
                        }
                    }
                }
                Action::ShowLocalTransfers => self.show_local_transfers = true,
                Action::ToggleHidden => {
                    self.state.settings.show_hidden = !self.state.settings.show_hidden;
                    fldr_core::util::config::save_settings(&self.state.settings);
                    let tab_id = self.state.focused_tile;
                    if let Some(ts) = self.state.tab_states.get_mut(&tab_id) {
                        ts.hidden_override = None;
                    }
                    if let Some(tab_data) = self.tab_data_for(tab_id) {
                        let loc = tab_data.location.clone();
                        let col = tab_data.sort_col.clone();
                        let dir = tab_data.sort_dir.clone();
                        self.dispatch_list(tab_id, loc, col, dir);
                    }
                }
                Action::ToggleInspector => {
                    // One window-level panel that follows the focused pane; the
                    // legacy per-tab flag made it vanish when focus moved.
                    let show = !self.preview_visible_for_focused();
                    self.state.settings.show_inspector = show;
                    self.state.for_each_tab_data_mut(|tab| tab.preview_enabled = false);
                    if !show {
                        self.collapse_preview_expanded();
                        #[cfg(feature = "provider-host")]
                        for tile in self.state.all_pane_tile_ids() {
                            let _ = self.cloud_tx.send(fldr_core::cloud::CloudCmd::CancelPreview { tab: tile });
                            self.state.clear_preview(tile);
                        }
                    }
                    fldr_core::util::config::save_settings(&self.state.settings);
                }
                Action::ToggleVimMode => {
                    self.state.settings.vim_mode = !self.state.settings.vim_mode;
                    self.state.profiles.active_mut().workspace.vim_mode =
                        self.state.settings.vim_mode;
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                    fldr_core::util::config::save_settings(&self.state.settings);
                }
                Action::ToggleSidebar => {
                    self.state.settings.show_sidebar = !self.state.settings.show_sidebar;
                    fldr_core::util::config::save_settings(&self.state.settings);
                }
                Action::ToggleSidebarCollapsed => {
                    self.state.settings.sidebar_collapsed = !self.state.settings.sidebar_collapsed;
                    self.sidebar_width_dirty = true;
                    fldr_core::util::config::save_settings(&self.state.settings);
                }
                Action::OpenSettings => {
                    if !self.state.overlay.show_settings {
                        self.settings_ui = crate::ui::settings_palette::SettingsUi::default();
                    }
                    self.state.overlay.show_settings = true;
                }
                Action::OpenSettingAt(id) => {
                    self.settings_cancel_drill();
                    let category = crate::ui::settings_palette::find(id).map(|def| def.category);
                    self.settings_ui = crate::ui::settings_palette::SettingsUi::opened_at(category);
                    self.settings_ui.focus_id = Some(id);
                    self.settings_input = None;
                    self.state.overlay.show_settings = true;
                }
                Action::ToggleSetting(id) => {
                    if let Some(crate::ui::settings_palette::Control::Toggle { get, set, .. }) =
                        crate::ui::settings_palette::find(id).map(|def| &def.control)
                    {
                        let on = !get(self);
                        set(self, on);
                        self.commit_settings();
                        self.dirty_all_panes = true;
                    }
                }
                Action::OpenSettingsAbout => {
                    self.settings_cancel_drill();
                    self.settings_ui = crate::ui::settings_palette::SettingsUi::opened_at(Some(
                        crate::ui::settings_palette::Category::About,
                    ));
                    self.settings_input = None;
                    self.state.overlay.show_settings = true;
                }
                // Retain legacy action variants for saved shortcut compatibility.
                Action::ActivateLicense | Action::DeactivateLicense | Action::GetPremium => {}
                Action::OpenCrashReports | Action::SendCrashReport => {
                    #[cfg(windows)]
                    {
                        let newest = fldr_win_space::crash::previous_crash()
                            .and_then(|crash| crash.reports.first().cloned());
                        match newest {
                            Some(report) => {
                                let _ = std::process::Command::new("explorer")
                                    .arg(format!("/select,{}", report.display()))
                                    .spawn();
                            }
                            None => {
                                if let Ok(dir) = fldr_win_space::crash::crash_directory() {
                                    let _ = std::fs::create_dir_all(&dir);
                                    let _ = open::that(dir);
                                }
                            }
                        }
                    }
                }
                Action::OpenGettingStarted => {
                    self.getting_started_profile_input = None;
                    self.state.overlay.show_getting_started = true;
                    self.state.overlay.getting_started_step = 0;
                    self.state.overlay.getting_started_loading_since = None;
                }
                Action::OpenGuide(topic) => {
                    self.state.overlay.guide_topic = topic;
                    self.state.overlay.show_guide = true;
                }
                Action::CloseGuide => {
                    self.state.overlay.show_guide = false;
                }
                Action::StartGuideCoach(topic) => {
                    self.state.overlay.show_guide = false;
                    self.state.overlay.guide_coach =
                        Some(fldr_model::overlay::GuideCoach { topic, step: 0, base: u64::MAX });
                }
                Action::StopGuideCoach => {
                    self.state.overlay.guide_coach = None;
                }
                Action::DownloadIconTheme(cmd_id) => {
                    self.toast_info(rust_i18n::t!("icons_download_started").to_string());
                    self.handle_ext_action(crate::app::ext::ExtAction::Run {
                        ext_id: "icon-manager".into(),
                        cmd_id,
                    });
                }
                Action::SetGuideTopic(topic) => {
                    self.state.overlay.guide_topic = topic;
                }
                Action::StartGettingStarted => {
                    self.state.overlay.getting_started_loading_since = Some(Instant::now());
                }
                Action::CloseGettingStarted => {
                    self.mark_getting_started_seen();
                    self.state.overlay.show_getting_started = false;
                    self.state.overlay.getting_started_loading_since = None;
                    self.getting_started_profile_input = None;
                }
                Action::SaveSession => {
                    self.save();
                }
                Action::OpenExtManager => {
                    self.handle_ext_action(crate::app::ext::ExtAction::OpenManager(true));
                    self.ext_manager_input = None;
                }
                Action::ToggleAnalyzer => {
                    self.state.overlay.show_analyzer = !self.state.overlay.show_analyzer;
                }
                Action::CloseOverlays => {
                    if self.permanent_delete.take().is_some() {
                        continue;
                    }
                    if self.rubber.is_some() {
                        self.cancel_rubber();
                        continue;
                    }
                    // Esc with no palette open also dismisses the focused pane's
                    // local filter (the "obvious" exit key for the filter pill).
                    let any_palette = self.state.overlay.show_goto_bar
                        || self.state.overlay.show_palette
                        || self.state.overlay.show_ext_palette;
                    let search_active = {
                        let tile = self.state.focused_tile;
                        self.state
                            .tab_states
                            .get(&tile)
                            .is_some_and(|ts| ts.search.active)
                    };
                    if !any_palette {
                        let tile = self.state.focused_tile;
                        if search_active {
                            self.close_search_in_place(tile);
                        }
                    }
                    let had_overlay = any_palette
                        || search_active
                        || self.breadcrumb_menu.is_some()
                        || self.state.overlay.show_settings
                        || self.state.overlay.show_guide
                        || self.state.ext.show_manager;
                    self.breadcrumb_menu = None;
                    self.breadcrumb_menu_input = None;
                    self.breadcrumb_menu_sub = None;
                    if self.state.overlay.show_settings {
                        self.close_settings_state();
                    }
                    self.state.overlay.show_guide = false;
                    // Goto dismisses with a fade-out: keep its view + input mounted and
                    // start the exit animation; `tick_palette_close` drops them when it
                    // finishes. If it was already closing, leave the in-flight fade.
                    if self.state.overlay.show_goto_bar {
                        self.goto_service_generation
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        self.goto_service_inflight = None;
                        self.state.overlay.show_goto_bar = false;
                        self.palette_closing =
                            Some((crate::ui::palette::PaletteKind::Goto, Instant::now()));
                    }
                    if self.state.overlay.show_palette {
                        self.restore_theme_preview();
                    }
                    self.state.overlay.show_palette = false;
                    self.palette_input = None;
                    self.command_shortcut_capture = None;

                    // Close the extension manager sheet if open.
                    if self.state.ext.show_manager {
                        self.state.ext.show_manager = false;
                        self.ext_manager_input = None;
                    }

                    self.state.overlay.show_ext_palette = false;
                    self.ext_palette_input = None;
                    if let Some(tx) = self.state.overlay.ext_palette_reply.take() {
                        let _ = tx.send(String::new()); // Unblock WASM on Esc
                    }
                    // Keep the host mounted only for the goto's exit fade; otherwise
                    // drop it so the next open remounts fresh.
                    if self.palette_closing.is_none() {
                        self.palette_host = None;
                    }

                    // Esc also collapses an expanded image preview.
                    let preview_collapsed = self.collapse_preview_expanded();
                    if !had_overlay && !preview_collapsed {
                        self.clear_focused_selection();
                    }
                }
                Action::SubmitExtPalette(selection) => {
                    self.state.overlay.show_ext_palette = false;
                    self.ext_palette_input = None;
                    self.palette_host = None;
                    if let Some(tx) = self.state.overlay.ext_palette_reply.take() {
                        let _ = tx.send(selection);
                    }
                }
                Action::OpenGotoBar => {
                    if self.state.overlay.show_palette {
                        self.restore_theme_preview();
                    }
                    self.state.overlay.show_goto_bar = true;
                    self.state.overlay.show_palette = false;
                    self.state.overlay.goto_state.reset();
                    self.goto_service_generation
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    self.goto_service_cache = None;
                    self.goto_snapshot = Default::default();
                    self.goto_service_inflight = None;
                    self.goto_service_failed = None;
                    // Cancel any in-flight exit fade and start fresh.
                    self.palette_closing = None;
                    self.goto_input = None;
                    self.palette_host = None;
                    if self.goto_prefill.is_some() {
                        // Pre-filled open (Ctrl+L): the first render scopes the
                        // index from the path in the query; skip the global build.
                        self.goto_index = None;
                    } else if !self.state.profiles.active().search_in_content {
                        // Start the walk on opening, while the user is typing.
                        self.ensure_goto_index(self.goto_default_root(), false);
                    }
                }
                Action::OpenPalette => {
                    self.state.overlay.show_palette = true;
                    self.state.overlay.show_goto_bar = false;
                    self.state.overlay.palette_state.reset();
                    self.palette_input = None;
                    self.command_shortcut_capture = None;
                    // Hard-dismiss the goto (no fade) when switching to the palette.
                    self.palette_closing = None;
                    self.goto_input = None;
                    self.palette_host = None;
                }
                Action::ToggleCommandPin(id) => {
                    let pinned = &mut self.state.profiles.active_mut().pinned_commands;
                    if let Some(pos) = pinned.iter().position(|p| *p == id) {
                        pinned.remove(pos);
                    } else {
                        pinned.push(id);
                    }
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::StartCommandShortcutCapture(id) => {
                    self.start_command_shortcut_capture(id);
                }
                Action::OpenSearchInPlace => {
                    let tile = self.state.focused_tile;
                    if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                        ts.search.active = true;
                        ts.search.focus = true;
                    }
                }
                Action::CloseSearchInPlace => {
                    let tile = self.state.focused_tile;
                    self.close_search_in_place(tile);
                }
                Action::ToggleSearchInSubfolders => {
                    let tile = self.state.focused_tile;
                    if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                        ts.search.recursive = !ts.search.recursive;
                        ts.search.status = fldr_model::tab::SearchStatus::Idle;
                        ts.search.error = None;
                        ts.search.focus = true;
                    }
                    self.refresh_search_in_place(tile);
                }
                Action::ToggleFoldersFirst(tile) => {
                    if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get(tile) {
                        self.process_actions([Action::SetFolderOrder(tile, pane.folder_order.next())]);
                    }
                }
                Action::SetFolderOrder(tile, order) => {
                    let sort = match self.state.pane_tree.tiles.get_mut(tile) {
                        Some(Tile::Pane(p)) => {
                            p.folder_order = order;
                            Some((p.sort_col.clone(), p.sort_dir.clone(), p.folder_order))
                        }
                        _ => None,
                    };
                    if let Some((col, dir, folder_order)) = sort {
                        self.resort_entries_in_place(tile, &col, &dir, folder_order);
                    }
                }
                Action::ToggleShowFiles(tile) | Action::ToggleShowFolders(tile) => {
                    let toggled = match self.state.pane_tree.tiles.get_mut(tile) {
                        Some(Tile::Pane(p)) => {
                            if matches!(action, Action::ToggleShowFiles(_)) {
                                p.show_files = !p.show_files;
                                if !p.show_files && !p.show_folders {
                                    p.show_folders = true;
                                }
                            } else {
                                p.show_folders = !p.show_folders;
                                if !p.show_folders && !p.show_files {
                                    p.show_files = true;
                                }
                            }
                            Some((p.show_files, p.show_folders))
                        }
                        _ => None,
                    };
                    if let Some((show_files, show_folders)) = toggled {
                        if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                            ts.set_visibility(show_files, show_folders);
                            ts.refresh_miller_visibility();
                            // Drop selection entries that just became invisible so
                            // keyboard/file ops can't act on hidden items.
                            let entries = &ts.entries;
                            let kind_visible = |i: usize| {
                                entries.get(i).is_some_and(|e| {
                                    if matches!(e.kind(), FileKind::Dir) {
                                        show_folders
                                    } else {
                                        show_files
                                    }
                                })
                            };
                            ts.selection.selected.retain(|&i| kind_visible(i));
                            if ts
                                .selection
                                .keyboard_cursor
                                .is_some_and(|i| !kind_visible(i))
                            {
                                ts.selection.keyboard_cursor = None;
                                ts.selection.selection_anchor = None;
                            }
                        }
                    }
                }
                Action::ToggleFoldersFirstFocused => {
                    let tile = self.state.focused_tile;
                    self.process_actions([Action::ToggleFoldersFirst(tile)]);
                }
                Action::ToggleShowFilesFocused => {
                    let tile = self.state.focused_tile;
                    self.process_actions([Action::ToggleShowFiles(tile)]);
                }
                Action::ToggleShowFoldersFocused => {
                    let tile = self.state.focused_tile;
                    self.process_actions([Action::ToggleShowFolders(tile)]);
                }
                Action::ToggleBranchView(tile) => {
                    let mut switched_mode = false;
                    let toggled = match self.state.pane_tree.tiles.get_mut(tile) {
                        Some(Tile::Pane(p)) => {
                            p.is_branch_view = !p.is_branch_view;
                            if p.is_branch_view && p.view_mode == ViewMode::Grid {
                                switched_mode = true;
                            }
                            Some(p.is_branch_view)
                        }
                        _ => None,
                    };
                    if switched_mode {
                        self.set_pane_view_mode(tile, ViewMode::Details);
                    }
                    if let Some(is_branch) = toggled {
                        if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                            ts.is_branch_view = is_branch;
                            ts.set_entries(std::sync::Arc::new([]));
                        }
                        self.process_actions([Action::Refresh(tile)]);
                        self.sync_folder_comparison();
                    }
                }
                Action::ToggleBranchViewFocused => {
                    let tile = self.state.focused_tile;
                    self.process_actions([Action::ToggleBranchView(tile)]);
                }
                Action::ToggleTreeExpand(path) => {
                    let tile = self.state.focused_tile;
                    if self.is_network_server_pane(tile) { continue; }
                    // Rows below the folder shift: keep the selection on its files
                    // (a collapsed child hands it to the folder) and the view still.
                    self.mutate_tab(tile, |ts| ts.tree.toggle_expand(&path));
                    let needs_fetch = self.state.tab_states.get(&tile).is_some_and(|ts| {
                        !ts.tree.children.contains_key(&path) && ts.tree.is_expanded(&path)
                    });
                    if needs_fetch {
                        self.spawn_list_tree(tile, path);
                    }
                }
                Action::ClosePalette => {
                    self.restore_theme_preview();
                    self.state.overlay.show_palette = false;
                    self.palette_closing = None;
                    self.palette_input = None;
                    self.command_shortcut_capture = None;
                    self.palette_host = None;
                }
                Action::Refresh(tab_id) => {
                    #[cfg(windows)]
                    self.refresh_portable_devices(tab_id);
                    fldr_core::fs::mounts::refresh_drives();
                    #[cfg(windows)]
                    { self.places_refresh_requested = true; }
                    let stats_scope = self.tab_data_for(tab_id).and_then(|tab| tab.location.fs_dir()).map(std::path::Path::to_path_buf);
                    if let Some(path) = stats_scope {
                        self.invalidate_folder_stats(Some(&path));
                        self.ensure_pane_watcher(tab_id, path);
                    }
                    if let Some(tab_data) = self.tab_data_for(tab_id) {
                        let loc = tab_data.location.clone();
                        let col = tab_data.sort_col.clone();
                        let dir = tab_data.sort_dir.clone();
                        self.dispatch_list(tab_id, loc, col, dir);
                    }
                }
                Action::Select {
                    tile,
                    idx,
                    shift,
                    ctrl,
                } => {
                    let visible = self.flat_visible_indices(tile);
                    if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                        ts.selection.select(idx, &visible, shift, ctrl);
                    }
                    self.state.focused_tile = tile;
                }
                Action::MoveSelection { target, extend } => match target {
                    SelectionMove::Previous => self.nav_up(extend, false),
                    SelectionMove::Next => self.nav_down(extend, false),
                    SelectionMove::Left => self.nav_left(extend, false),
                    SelectionMove::Right => self.nav_right(extend, false),
                    SelectionMove::First => self.nav_home(extend, false),
                    SelectionMove::Last => self.nav_end(extend, false),
                    SelectionMove::PageUp => self.nav_page(false, extend, false),
                    SelectionMove::PageDown => self.nav_page(true, extend, false),
                },
                Action::MoveCursor(target) => match target {
                    SelectionMove::Previous => self.nav_up(false, true),
                    SelectionMove::Next => self.nav_down(false, true),
                    SelectionMove::Left => self.nav_left(false, true),
                    SelectionMove::Right => self.nav_right(false, true),
                    SelectionMove::First => self.nav_home(false, true),
                    SelectionMove::Last => self.nav_end(false, true),
                    SelectionMove::PageUp => self.nav_page(false, false, true),
                    SelectionMove::PageDown => self.nav_page(true, false, true),
                },
                Action::ToggleSelectionCursor => self.toggle_selection_cursor(),
                Action::OpenPropertiesFocused => self.open_properties_focused(),
                Action::OpenCursor => self.open_cursor(),
                Action::OpenSelectedDirsInNewTabs => {
                    let focused = self.state.focused_tile;
                    let pane = self
                        .state
                        .find_tabs_container(focused)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(focused);
                    let dirs: Vec<PathBuf> = self
                        .state
                        .tab_states
                        .get(&focused)
                        .map(|ts| {
                            ts.selection
                                .selected
                                .iter()
                                .filter_map(|&idx| {
                                    ts.entries.get(idx).and_then(|entry| {
                                        matches!(entry.kind(), FileKind::Dir)
                                            .then(|| entry.path())
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for path in dirs {
                        self.new_tab_with_path(pane, path);
                    }
                }
                Action::Activate { tile, idx } => {
                    let entry = self
                        .state
                        .tab_states
                        .get(&tile)
                        .and_then(|ts| ts.entries.get(idx))
                        .map(|e| (e.path(), e.kind().clone(), e.archive_root().clone()));
                    if let Some((path, kind, archive_root)) = entry {
                        if let Some(archive) = archive_root {
                            // Virtual entry inside an archive.
                            if kind == FileKind::Dir {
                                self.navigate_into_archive(tile, archive, path);
                            } else {
                                self.activate_file_path(tile, path, Some(archive));
                            }
                        } else if kind == FileKind::Dir {
                            self.navigate_entry(tile, path);
                        } else {
                            self.activate_file_path(tile, path, None);
                        }
                    }
                }
                Action::SelectAll => {
                    if self.dropzone_focused && self.state.settings.show_sidebar && !self.state.settings.sidebar_collapsed {
                        let paths: Vec<_> = self.state.sidebar_drop_zone.iter().map(|item| item.path.clone()).collect();
                        self.dropzone_selection.selected = paths.iter().cloned().collect();
                        self.dropzone_selection.keyboard_cursor = paths.first().cloned();
                        continue;
                    }
                    let tile = self.state.focused_tile;
                    let mode = self.tab_data_for(tile).map(|tab| tab.view_mode.clone()).unwrap_or_default();
                    let flat_visible = (!matches!(mode, ViewMode::Miller | ViewMode::Tree))
                        .then(|| self.flat_visible_indices(tile));
                    if let Some(ts) = self.state.active_tab_state_mut() {
                        if mode == ViewMode::Miller {
                            let visible = ts.miller_visible_indices(ts.miller.focused);
                            if let Some(col) = ts.miller.columns.get_mut(ts.miller.focused) {
                                col.selection.selected = visible.iter().copied().collect();
                                col.selection.keyboard_cursor =
                                    visible.first().copied();
                            }
                            continue;
                        }
                        if mode == ViewMode::Tree {
                            let count = ts.visible_tree_rows_snapshot().len();
                            ts.selection.selected = (0..count).collect();
                            ts.selection.keyboard_cursor = (count > 0).then_some(0);
                        } else if let Some(visible) = flat_visible {
                            ts.selection.selected = visible.iter().copied().collect();
                            ts.selection.keyboard_cursor = visible.first().copied();
                        }
                    }
                }
                Action::SetGroupBy(mode) => {
                    let tile = self.state.focused_tile;
                    if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tile) {
                        pane.group_by = mode;
                        pane.collapsed_groups.clear();
                        if mode != fldr_model::tab::GroupBy::None && !matches!(pane.view_mode, ViewMode::Details | ViewMode::List | ViewMode::Grid) {
                            pane.view_mode = ViewMode::Details;
                        }
                    }
                    if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                        ts.set_grouping(mode, Default::default());
                        ts.selection.scroll_to_selected = true;
                    }
                    self.dirty_panes.insert(tile);
                }
                Action::ToggleGroup { tab, id } => {
                    let grouping = if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tab) {
                        if !pane.collapsed_groups.remove(&id) {
                            pane.collapsed_groups.insert(id);
                        }
                        Some((pane.group_by, pane.collapsed_groups.clone()))
                    } else { None };
                    if let Some((mode, collapsed)) = grouping {
                        if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                            ts.set_grouping(mode, collapsed);
                            let visible = ts.visible_indices_shared();
                            ts.selection.retain_visible(&visible);
                        }
                    }
                    self.dirty_panes.insert(tab);
                }
                Action::SetAllGroupsCollapsed(collapse) => {
                    let tile = self.state.focused_tile;
                    let ids: std::collections::BTreeSet<String> = if collapse {
                        self.state.tab_states.get_mut(&tile).map_or_else(Default::default, |ts| {
                            ts.grouped_rows_shared().iter().filter_map(|row| match row {
                                fldr_model::tab::GroupRow::Header { id, .. } => Some(id.clone()),
                                _ => None,
                            }).collect()
                        })
                    } else {
                        Default::default()
                    };
                    let mode = if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tile) {
                        pane.collapsed_groups = ids.clone();
                        pane.group_by
                    } else { fldr_model::tab::GroupBy::None };
                    if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                        ts.set_grouping(mode, ids);
                        let visible = ts.visible_indices_shared();
                        ts.selection.retain_visible(&visible);
                    }
                    self.dirty_panes.insert(tile);
                }
                Action::SetSort { col, dir } => {
                    let mut folder_pref_write = None;
                    if let Some(Tile::Pane(pane)) =
                        self.state.pane_tree.tiles.get_mut(self.state.focused_tile)
                    {
                        pane.sort_col = col;
                        pane.sort_dir = dir;
                        let loc = pane.location.clone();
                        let sort_col = pane.sort_col.clone();
                        let sort_dir = pane.sort_dir.clone();
                        if let fldr_model::location::Location::Directory(path) = &loc {
                            folder_pref_write = Some((
                                path.clone(),
                                fldr_model::profiles::FolderViewPref {
                                        recursive: false,
                                        columns: pane.details_columns.clone(),
                                    view_mode: pane.view_mode.clone(),
                                    sort_col: sort_col.clone(),
                                    sort_dir: sort_dir.clone(),
                                },
                            ));
                        }
                        let loaded_branch = pane.is_branch_view && self.state.tab_states.get(&self.state.focused_tile)
                            .is_some_and(|s| s.load_state == fldr_model::tab::LoadState::Loaded);
                        if loaded_branch || matches!(loc, fldr_model::location::Location::NetworkServer(_)) {
                            let tile = self.state.focused_tile;
                            let folders = self.tab_data_for(tile).map(|tab| tab.folder_order).unwrap_or_default();
                            self.resort_entries_in_place(tile, &sort_col, &sort_dir, folders);
                        } else {
                            self.dispatch_list(self.state.focused_tile, loc, sort_col, sort_dir);
                        }
                    }
                    self.save_folder_view_pref(folder_pref_write);
                }
                Action::Open(paths) => {
                    if paths.iter().any(|path| fldr_core::vault::live::is_private(path) && !self.owns_native_vault_path(path)) {
                        self.toast_error(rust_i18n::t!("vault_access_denied").to_string()); continue;
                    }
                    if paths.iter().any(|p| fldr_core::vault::is_private_path(p)) {
                        for path in &paths { self.try_open_vault(path); }
                        continue;
                    }
                    #[cfg(feature = "provider-host")]
                    if self.open_remote_paths(&paths) {
                        continue;
                    }
                    self.spawn_open_files(paths);
                }
                Action::CopyPathToClipboard(path) => {
                    self.copy_paths_as_text(&[path]);
                }
                Action::CopyPathsToClipboard(paths) => self.copy_paths_as_text(&paths),
                #[cfg(windows)]
                Action::PasteShortcutFocused => self.paste_shortcuts_focused(),
                Action::Copy(paths) => {
                    if let Some((archive, _)) = self.state.active_tab_data().and_then(|tab| tab.location.as_archive()) {
                        if paths.is_empty() || paths.iter().any(|path| path.is_absolute() || path.as_os_str().is_empty()) {
                            continue;
                        }
                        let archive = archive.to_path_buf();
                        // Never advertise virtual member names as local CF_HDROP paths.
                        let text = paths.iter().map(|path| fldr_core::fs::archive::display_path(&archive, path))
                            .collect::<Vec<_>>().join("\n");
                        if let Err(e) = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                            self.toast_error(rust_i18n::t!("err_clipboard", e = e.to_string()).into_owned());
                            continue;
                        }
                        #[cfg(windows)]
                        self.clear_portable_clip();
                        self.net.clear_clip();
                        self.state.ops.clipboard = Some(fldr_model::ops::ClipboardState {
                            archive_source: Some(archive),
                            paths: std::sync::Arc::new(paths),
                            target_names: None, is_cut: false, remote_id: None,
                            #[cfg(windows)]
                            system_sequence: Some(crate::dnd::windows::ole_clipboard::sequence()),
                        });
                        continue;
                    }
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, _)) = self.focused_remote_tab() {
                        self.set_clipboard_with_remote(paths, false, Some(remote_id));
                        continue;
                    }
                    self.copy_or_cut_local(paths, false);
                }
                Action::Cut(paths) => {
                    if self.state.active_tab_data().is_some_and(|tab| tab.location.is_archive()) {
                        self.toast_error(rust_i18n::t!("root_cut_archive_error").into_owned());
                        continue;
                    }
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, _)) = self.focused_remote_tab() {
                        self.set_clipboard_with_remote(paths, true, Some(remote_id));
                        continue;
                    }
                    self.copy_or_cut_local(paths, true);
                }
                Action::CompressToZip(paths) => {
                    self.compress_to_zip(paths);
                }
                Action::RestoreSelectedFromRecycleBin => {
                    self.restore_selected_from_recycle_bin();
                }
                Action::PurgeSelectedFromRecycleBin => {
                    if !self.delete_owner.allows_filesystem_delete() { continue; }
                    self.purge_selected_from_recycle_bin();
                }
                Action::EmptyRecycleBin => {
                    if !self.delete_owner.allows_filesystem_delete() { continue; }
                    self.empty_recycle_bin();
                }
                Action::Delete { paths, to_trash } => {
                    if self.permanent_delete.is_some() { continue; }
                    if !self.delete_owner.allows_filesystem_delete() { continue; }
                    // In a recycle-bin listing the paths are `$R` payloads: deleting
                    // them directly would orphan their `$I` metadata (and re-trashing
                    // makes no sense) — purge the pair instead.
                    if self
                        .tab_data_for(self.state.focused_tile)
                        .is_some_and(|t| t.location == fldr_model::location::Location::RecycleBin)
                    {
                        self.purge_selected_from_recycle_bin();
                        continue;
                    }
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, current_path)) = self.focused_remote_tab() {
                        let tile = self.state.focused_tile;
                        let entries: Vec<(String, bool)> = paths
                            .iter()
                            .map(|p| {
                                let path_str = p.to_string_lossy().replace('\\', "/");
                                let is_dir = self
                                    .state
                                    .tab_states
                                    .get(&tile)
                                    .and_then(|ts| ts.entries.iter().find(|e| e.path() == *p))
                                    .is_some_and(|e| {
                                        matches!(e.kind(), fldr_model::file_entry::FileKind::Dir)
                                    });
                                (path_str, is_dir)
                            })
                            .collect();
                        if !entries.is_empty() {
                            let _ = self
                                .cloud_tx
                                .send(fldr_core::cloud::CloudCmd::DeleteRemote {
                                    id: remote_id,
                                    entries,
                                    parent: current_path,
                                });
                        }
                        continue;
                    }
                    self.delete_selected_files(paths, to_trash);
                }
                Action::Rename { from, to } => {
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, current_path)) = self.focused_remote_tab() {
                        let from_str = from.to_string_lossy().replace('\\', "/");
                        let to_str = to.to_string_lossy().replace('\\', "/");
                        let _ =
                            self.cloud_tx
                                .send(fldr_core::cloud::CloudCmd::RenameRemoteEntry {
                                    id: remote_id,
                                    from: from_str,
                                    to: to_str,
                                    parent: current_path,
                                });
                        continue;
                    }
                    self.rename_file(from, to);
                }
                Action::CreateFolder { parent, name } => {
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, current_path)) = self.focused_remote_tab() {
                        let parent_str = parent.to_string_lossy().replace('\\', "/");
                        let folder_path = if parent_str.is_empty() {
                            name.clone()
                        } else {
                            format!("{}/{}", parent_str.trim_end_matches('/'), name)
                        };
                        let _ = self
                            .cloud_tx
                            .send(fldr_core::cloud::CloudCmd::MkdirRemote {
                                id: remote_id,
                                path: folder_path,
                                parent: current_path,
                            });
                        continue;
                    }
                    let path = parent.join(&name);
                    self.create_dir(path);
                }
                Action::CreateFolderFocused => {
                    #[cfg(feature = "provider-host")]
                    if let Some((_remote_id, current_path)) = self.focused_remote_tab() {
                        let tile = self.state.focused_tile;
                        let base_name = rust_i18n::t!("root_new_folder");
                        let existing_names: std::collections::HashSet<String> = self
                            .state
                            .tab_states
                            .get(&tile)
                            .map(|ts| ts.entries.iter().map(|e| e.name.to_string()).collect())
                            .unwrap_or_default();
                        let name = if !existing_names.contains(&*base_name) {
                            base_name.to_string()
                        } else {
                            let mut i = 1;
                            loop {
                                let candidate = format!("{base_name} ({i})");
                                if !existing_names.contains(&candidate) {
                                    break candidate;
                                }
                                i += 1;
                            }
                        };
                        let parent_str = current_path.replace('\\', "/");
                        let folder_path = if parent_str.is_empty() {
                            name.clone()
                        } else {
                            format!("{}/{}", parent_str.trim_end_matches('/'), name)
                        };
                        let path = PathBuf::from(folder_path);
                        self.pending_select = Some((tile, path.clone()));
                        self.pending_rename = Some((tile, path, true));
                        self.process_actions([Action::CreateFolder {
                            parent: PathBuf::from(&current_path),
                            name,
                        }]);
                        continue;
                    }
                    let target_dir = self
                        .state
                        .active_tab_data()
                        .and_then(|t| t.location.fs_dir().map(PathBuf::from))
                        .or_else(dirs::home_dir);
                    if let Some(dir) = target_dir {
                        let tile = self.state.focused_tile;
                        let name = unique_child_name(&dir, &rust_i18n::t!("root_new_folder"));
                        let path = dir.join(&name);
                        self.pending_select = Some((tile, path.clone()));
                        self.pending_rename = Some((tile, path, true));
                        self.process_actions([Action::CreateFolder { parent: dir, name }]);
                    }
                }
                Action::CreateFile { parent, name } => {
                    #[cfg(feature = "provider-host")]
                    if let Some((remote_id, _)) = self.focused_remote_tab() {
                        let parent_str = parent.to_string_lossy().replace('\\', "/");
                        let file_path = if parent_str.is_empty() {
                            name.clone()
                        } else {
                            format!("{}/{}", parent_str.trim_end_matches('/'), name)
                        };
                        let tmp = std::env::temp_dir().join(format!(
                            "fldr_new_{}_{}_{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis(),
                            name
                        ));
                        let _ = std::fs::write(&tmp, b"");
                        let _ = self.cloud_tx.send(fldr_core::cloud::CloudCmd::EnqueueUpload {
                            id: remote_id,
                            local_path: tmp,
                            remote_path: file_path,
                            label: name,
                            delete_source: true,
                        });
                        continue;
                    }
                    let path = parent.join(&name);
                    self.create_file(path);
                }
                Action::CreateFileFocused => {
                    #[cfg(feature = "provider-host")]
                    if let Some((_remote_id, current_path)) = self.focused_remote_tab() {
                        let tile = self.state.focused_tile;
                        let base_name = rust_i18n::t!("root_new_file");
                        let existing_names: std::collections::HashSet<String> = self
                            .state
                            .tab_states
                            .get(&tile)
                            .map(|ts| ts.entries.iter().map(|e| e.name.to_string()).collect())
                            .unwrap_or_default();
                        let name = if !existing_names.contains(&*base_name) {
                            base_name.to_string()
                        } else {
                            let mut i = 1;
                            loop {
                                let candidate = format!("{base_name} ({i})");
                                if !existing_names.contains(&candidate) {
                                    break candidate;
                                }
                                i += 1;
                            }
                        };
                        let parent_str = current_path.replace('\\', "/");
                        let file_path = if parent_str.is_empty() {
                            name.clone()
                        } else {
                            format!("{}/{}", parent_str.trim_end_matches('/'), name)
                        };
                        let path = PathBuf::from(file_path);
                        self.pending_select = Some((tile, path.clone()));
                        self.pending_rename = Some((tile, path, true));
                        self.process_actions([Action::CreateFile {
                            parent: PathBuf::from(&current_path),
                            name,
                        }]);
                        continue;
                    }
                    let target_dir = self
                        .state
                        .active_tab_data()
                        .and_then(|t| t.location.fs_dir().map(PathBuf::from))
                        .or_else(dirs::home_dir);
                    if let Some(dir) = target_dir {
                        let tile = self.state.focused_tile;
                        let name = unique_child_name(&dir, &rust_i18n::t!("root_new_file"));
                        let path = dir.join(&name);
                        self.pending_select = Some((tile, path.clone()));
                        self.pending_rename = Some((tile, path, true));
                        self.process_actions([Action::CreateFile { parent: dir, name }]);
                    }
                }
                Action::CreateTextFileFocused => {
                    let tile = self.state.focused_tile;
                    if let Some(dir) = self.state.active_tab_data().and_then(|tab| match &tab.location {
                        fldr_model::location::Location::Directory(dir) => Some(dir.clone()), _ => None,
                    }) {
                        let name = unique_child_name(&dir, "New text document.txt");
                        let path = dir.join(&name);
                        self.pending_select = Some((tile, path.clone()));
                        self.pending_rename = Some((tile, path, true));
                        self.process_actions([Action::CreateFile { parent: dir, name }]);
                    }
                }
                Action::RenameFocused => {
                    let tile = self.state.focused_tile;
                    if self.is_network_server_pane(tile) { continue; }
                    let path = self.state.tab_states.get(&tile).and_then(|ts| {
                        let (selection, entries) = if self.tab_data_for(tile).is_some_and(|tab| {
                            tab.view_mode == fldr_model::settings::ViewMode::Miller
                        }) {
                            let col = ts.miller.columns.get(ts.miller.focused)?;
                            (&col.selection, &col.entries)
                        } else {
                            (&ts.selection, &ts.entries)
                        };
                        let idx = selection
                            .keyboard_cursor
                            .or_else(|| selection.selected.iter().copied().next())?;
                        entries.get(idx).map(|entry| entry.path())
                    });
                    if let Some(path) = path {
                        self.pending_rename = Some((tile, path, false));
                    }
                }
                Action::OpenPathInNewWindow(path) => {
                    self.spawn_new_window(Some(path));
                }
                Action::OpenSelectedInNewWindow => {
                    let focused = self.state.focused_tile;
                    let target = self
                        .selected_paths()
                        .into_iter()
                        .next()
                        .or_else(|| {
                            self.state.tab_states.get_mut(&focused).and_then(|ts| {
                                if let Some(idx) = ts.selection.keyboard_cursor {
                                    if let Some(entry) = ts.entries.get(idx) {
                                        return Some(entry.path());
                                    }
                                }
                                if ts.search.active {
                                    if let Some(&idx) = ts.visible_indices().first() {
                                        if let Some(entry) = ts.entries.get(idx) {
                                            return Some(entry.path());
                                        }
                                    }
                                }
                                None
                            })
                        })
                        .or_else(|| {
                            self.state
                                .active_tab_data()
                                .and_then(|tab| tab.location.fs_dir().map(PathBuf::from))
                        });
                    // The new window resolves a selected file to its parent on
                    // the startup listing worker, including UNC paths.
                    self.spawn_new_window(target.or_else(dirs::home_dir));
                }
                Action::OpenDirInRightSplit { pane, path } => {
                    let dir = if path.is_file() {
                        path.parent().map(std::path::Path::to_path_buf).unwrap_or(path)
                    } else {
                        path
                    };
                    let tabs_id = self
                        .state
                        .find_tabs_container(pane)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(pane);
                    self.split_pane(tabs_id, false);
                    let new_pane = self.state.focused_tile;
                    self.navigate(new_pane, dir);
                }
                Action::OpenDirInBottomSplit { pane, path } => {
                    let dir = if path.is_file() {
                        path.parent().map(std::path::Path::to_path_buf).unwrap_or(path)
                    } else {
                        path
                    };
                    let tabs_id = self
                        .state
                        .find_tabs_container(pane)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(pane);
                    self.split_pane(tabs_id, true);
                    let new_pane = self.state.focused_tile;
                    self.navigate(new_pane, dir);
                }
                Action::OpenSelectedDirInRightSplit | Action::OpenSelectedDirInBottomSplit => {
                    let focused = self.state.focused_tile;
                    let path = self
                        .state
                        .tab_states
                        .get_mut(&focused)
                        .and_then(|ts| {
                            // 1. From selected
                            let from_selected = ts.selection.selected.iter().find_map(|&idx| {
                                ts.entries.get(idx).map(|entry| {
                                    if entry.kind() == FileKind::Dir {
                                        entry.path()
                                    } else {
                                        entry
                                            .path()
                                            .parent()
                                            .map(std::path::Path::to_path_buf)
                                            .unwrap_or_else(|| entry.path())
                                    }
                                })
                            });
                            if from_selected.is_some() {
                                return from_selected;
                            }
                            // 2. From keyboard cursor
                            if let Some(idx) = ts.selection.keyboard_cursor {
                                if let Some(entry) = ts.entries.get(idx) {
                                    return Some(if entry.kind() == FileKind::Dir {
                                        entry.path()
                                    } else {
                                        entry
                                            .path()
                                            .parent()
                                            .map(std::path::Path::to_path_buf)
                                            .unwrap_or_else(|| entry.path())
                                    });
                                }
                            }
                            // 3. From in-place fuzzy filter visible entries
                            if ts.search.active {
                                if let Some(&idx) = ts.visible_indices().first() {
                                    if let Some(entry) = ts.entries.get(idx) {
                                        return Some(if entry.kind() == FileKind::Dir {
                                            entry.path()
                                        } else {
                                            entry
                                                .path()
                                                .parent()
                                                .map(std::path::Path::to_path_buf)
                                                .unwrap_or_else(|| entry.path())
                                        });
                                    }
                                }
                            }
                            None
                        })
                        .or_else(|| {
                            // 4. From active tab's location
                            self.state
                                .active_tab_data()
                                .and_then(|tab| tab.location.fs_dir().map(PathBuf::from))
                                .or_else(dirs::home_dir)
                        });
                    if let Some(path) = path {
                        let tabs_id = self
                            .state
                            .find_tabs_container(focused)
                            .or_else(|| self.state.find_any_tabs_container())
                            .unwrap_or(focused);
                        let vertical = matches!(action, Action::OpenSelectedDirInBottomSplit);
                        self.split_pane(tabs_id, vertical);
                        let new_pane = self.state.focused_tile;
                        self.navigate(new_pane, path);
                    }
                }
                Action::OpenTerminal { dir } => {
                    self.spawn_terminal(&dir);
                }
                Action::OpenTerminalElevated { dir } => {
                    self.spawn_terminal_elevated(&dir);
                }
                Action::Paste { dest } => {
                    #[cfg(windows)]
                    if self.try_portable_paste(&dest) { continue; }
                    if self.is_network_server_pane(self.state.focused_tile)
                        || fldr_model::location::network_server_root(&dest).is_some()
                    {
                        continue;
                    }
                    if !dest.is_absolute() && self.state.active_tab_data().is_some_and(|tab| tab.location.is_archive()) {
                        self.toast_error(rust_i18n::t!("root_paste_archive_error").into_owned());
                        continue;
                    }
                    if let Some(clip) = self.state.ops.clipboard.as_ref().filter(|c| c.archive_source.is_some()) {
                        #[cfg(windows)]
                        let current = clip.system_sequence == Some(crate::dnd::windows::ole_clipboard::sequence());
                        #[cfg(not(windows))]
                        let current = true;
                        if current {
                            if let Some(archive) = &clip.archive_source {
                                let items = clip.paths.iter().map(|path| (archive.clone(), path.clone())).collect();
                                self.extract_archive_items(self.state.focused_tile, items, dest);
                            }
                            continue;
                        }
                        self.state.ops.clipboard = None;
                    }
                    #[cfg(feature = "provider-host")]
                    {
                        let remote_dest = self.focused_remote_tab();
                        let clipboard_remote = self
                            .state
                            .ops
                            .clipboard
                            .as_ref()
                            .and_then(|c| c.remote_id.clone());
                        match (&remote_dest, &clipboard_remote) {
                            // Local clipboard → remote tab: upload each file.
                            (Some((dst_id, dst_path)), None) => {
                                self.paste_local_into_remote(dst_id.clone(), dst_path.clone());
                                continue;
                            }
                            // Remote clipboard → local tab (or different remote): download.
                            (None, Some(_src_id)) => {
                                self.paste_remote_into_local(dest.clone());
                                continue;
                            }
                            // Same-remote clipboard → same-remote tab: server-side copy.
                            (Some((dst_id, dst_path)), Some(src_id)) if dst_id == src_id => {
                                let dst_id = dst_id.clone();
                                let dst_path = dst_path.clone();
                                let src_id = src_id.clone();
                                self.paste_remote_within(src_id, dst_id, dst_path);
                                continue;
                            }
                            (Some((destination_id, destination_path)), Some(source_id)) => {
                                self.paste_remote_within(source_id.clone(), destination_id.clone(), destination_path.clone());
                                continue;
                            }
                            // Both local.
                            _ => {}
                        }
                    }
                    self.paste_files(dest);
                }
                Action::ResolveTransferConflict(policy) => self.apply_transfer_resolution(policy),
                Action::Transfer(req) => self.request_transfer(req),
                // gpui drop handlers: `Move` carries an internal drag,
                // `CopyTo` external paths dropped onto the window.
                Action::Move { paths, dest } => {
                    self.move_files(paths, dest, fldr_model::ops::TransferOrigin::DndInternal);
                }
                Action::CopyTo { paths, dest } => {
                    self.copy_files(paths, dest, fldr_model::ops::TransferOrigin::DndExternal);
                }
                Action::Undo => self.undo(),
                Action::Redo => self.redo(),
                Action::OpenConverter => self.open_converter(),
                Action::OpenBatchRename => {
                    let tile = self.state.focused_tile;
                    if self.is_network_server_pane(tile) { continue; }
                    // Same path as F2: the cursor row becomes the live input.
                    let path = self.state.tab_states.get(&tile).and_then(|ts| {
                        let idx = ts
                            .selection
                            .keyboard_cursor
                            .or_else(|| ts.selection.selected.iter().copied().min())?;
                        Some(ts.entries.get(idx)?.path())
                    });
                    if let Some(path) = path {
                        self.pending_rename = Some((tile, path, false));
                    }
                }
                Action::SplitHorizontalFocused => {
                    let tabs_id = self
                        .state
                        .find_tabs_container(self.state.focused_tile)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(self.state.focused_tile);
                    self.split_pane(tabs_id, false);
                }
                Action::ToggleSplitView => self.toggle_split_view(),
                Action::SplitVerticalFocused => {
                    let tabs_id = self
                        .state
                        .find_tabs_container(self.state.focused_tile)
                        .or_else(|| self.state.find_any_tabs_container())
                        .unwrap_or(self.state.focused_tile);
                    self.split_pane(tabs_id, true);
                }
                Action::CloseFocusedPane => {
                    let tabs_id = self
                        .state
                        .find_tabs_container(self.state.focused_tile)
                        .or_else(|| self.state.find_any_tabs_container());
                    if let Some(id) = tabs_id {
                        self.close_pane(id);
                    }
                }
                Action::InvertSelection => {
                    let tile = self.state.focused_tile;
                    let flat_visible = self.flat_visible_indices(tile);
                    let is_miller = self
                        .tab_data_for(tile)
                        .is_some_and(|tab| tab.view_mode == ViewMode::Miller);
                    if let Some(ts) = self.state.active_tab_state_mut() {
                        if is_miller {
                            let visible = ts.miller_visible_indices(ts.miller.focused);
                            if let Some(col) = ts.miller.columns.get_mut(ts.miller.focused) {
                                let all: std::collections::HashSet<usize> =
                                    visible.iter().copied().collect();
                                col.selection.selected =
                                    all.difference(&col.selection.selected).copied().collect();
                            }
                            continue;
                        }
                        // Invert over the *visible* set (SelectAll already does),
                        // otherwise an active filter selects hidden entries.
                        let visible: std::collections::HashSet<usize> =
                            flat_visible.iter().copied().collect();
                        ts.selection.selected = visible
                            .difference(&ts.selection.selected)
                            .copied()
                            .collect();
                    }
                }
                Action::MillerInit { tile, location } => {
                    let loc = location;
                    let already = self
                        .state
                        .tab_states
                        .get(&tile)
                        .and_then(|ts| ts.miller.columns.first())
                        .is_some_and(|c| c.location == loc);
                    if !already {
                        if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                            ts.miller = fldr_model::tab::MillerState::default();
                            ts.miller
                                .columns
                                .push(fldr_model::tab::MillerColumn::new(loc.clone()));
                        }
                        self.spawn_miller_list(tile, loc);
                    }
                }
                Action::MillerSelect {
                    tile,
                    column,
                    idx,
                    shift,
                    ctrl,
                } => {
                    self.miller_select(tile, column, idx, shift, ctrl);
                }
                Action::MillerActivate { tile, column, idx } => {
                    let info = self
                        .state
                        .tab_states
                        .get(&tile)
                        .filter(|state| state.miller_visible_indices(column).contains(&idx))
                        .and_then(|ts| ts.miller.columns.get(column))
                        .and_then(|c| c.entries.get(idx))
                        .map(|e| (e.path(), e.kind().clone(), e.archive_root()));
                    if let Some((path, kind, archive_root)) = info {
                        if kind == FileKind::Dir && self.is_network_server_pane(tile) {
                            self.navigate_entry(tile, path);
                        } else if kind == FileKind::Dir || (archive_root.is_none() && fldr_core::fs::archive::is_archive_path(&path)) {
                            self.miller_select(tile, column, idx, false, false);
                        } else {
                            self.activate_file_path(tile, path, archive_root);
                        }
                    }
                }
                Action::MillerToggleSelect { tile, column, idx } => {
                    self.miller_select(tile, column, idx, false, true);
                }
                Action::FocusNextPane => {
                    let panes: Vec<_> = self.state.pane_tree.visible_panes().into_iter()
                        .filter(|id| !self.pane_closing.contains_key(id) && !self.tab_closing.contains_key(id)).collect();
                    if panes.len() > 1 {
                        let cur = self.state.focused_tile;
                        let next = panes
                            .iter()
                            .skip_while(|&&id| id != cur)
                            .nth(1)
                            .copied()
                            .unwrap_or(panes[0]);
                        self.activate_tab(next);
                    }
                }
                Action::SelectLeftPanel => self.select_spatial_panel(crate::ui::tab_reorder::PanelDirection::Left),
                Action::SelectRightPanel => self.select_spatial_panel(crate::ui::tab_reorder::PanelDirection::Right),
                Action::SelectPanelAbove => self.select_spatial_panel(crate::ui::tab_reorder::PanelDirection::Above),
                Action::SelectPanelBelow => self.select_spatial_panel(crate::ui::tab_reorder::PanelDirection::Below),
                Action::EvenPanelSiblings => self.even_panels(false),
                Action::EvenAllPanes => self.even_panels(true),
                Action::MoveTabToPanel(direction) => self.move_tab_to_spatial_panel(direction),
                Action::ToggleFolderViewRecursive => self.toggle_folder_view_recursive(),
                Action::SetViewMode(mode) => {
                    let tab = self.state.focused_tile;
                    self.set_pane_view_mode(tab, mode);
                }
                Action::SetTheme(name) => self.set_theme(name),
                Action::PreviewTheme(name) => self.preview_theme(name),
                Action::SwitchProfile(idx) => self.switch_profile(idx),
                Action::CreateProfile(name) => self.create_profile(name),
                Action::RenameActiveProfile(name) => self.rename_active_profile(name),
                Action::RenameProfile { index, name } => self.rename_profile(index, name),
                Action::OpenRenameProfile => {
                    // Re-seed the input with the current name on next render.
                    self.rename_profile_input = None;
                    self.renaming_profile_idx = None;
                    self.state.overlay.renaming_profile = true;
                }
                Action::OpenRenameProfileAt(index) => {
                    self.rename_profile_input = None;
                    self.renaming_profile_idx = Some(index);
                    self.state.profile_ui.confirming_delete_profile = None;
                    self.state.overlay.renaming_profile = true;
                }
                Action::DuplicateProfile(index) => self.duplicate_profile(index),
                Action::DeleteActiveProfile => self.delete_active_profile(),
                Action::DeleteProfile(index) => self.delete_profile(index),
                Action::ToggleSidebarSection(i) => {
                    if let Some(section) =
                        self.state.profiles.active_mut().sidebar_sections.get_mut(i)
                    {
                        section.collapsed ^= true;
                    }
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::MoveSidebarSectionUp(i) => {
                    let sections = &mut self.state.profiles.active_mut().sidebar_sections;
                    if i > 0 && i < sections.len() {
                        sections.swap(i, i - 1);
                    }
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::MoveSidebarSectionDown(i) => {
                    let sections = &mut self.state.profiles.active_mut().sidebar_sections;
                    if i + 1 < sections.len() {
                        sections.swap(i, i + 1);
                    }
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::SetSidebarSectionHidden { index, hidden } => {
                    if let Some(section) = self
                        .state
                        .profiles
                        .active_mut()
                        .sidebar_sections
                        .get_mut(index)
                    {
                        section.hidden = hidden;
                    }
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::ResetSidebarSections => {
                    self.state.profiles.active_mut().sidebar_sections =
                        fldr_model::profiles::default_sections();
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::RemoveBookmark(idx) => {
                    if idx < self.state.profiles.active().bookmarks.len() {
                        self.state.profiles.active_mut().bookmarks.remove(idx);
                        fldr_core::util::config::save_profiles(&self.state.profiles);
                    }
                }
                Action::AddBookmark { name, path } => {
                    let bookmarks = &mut self.state.profiles.active_mut().bookmarks;
                    if let Some(existing) = bookmarks.iter_mut().find(|b| b.path == path) {
                        existing.name = name;
                    } else {
                        bookmarks.push(fldr_model::profiles::Bookmark::new(name, path));
                    }
                    fldr_core::util::config::refresh_bookmark_volumes(&mut self.state.profiles);
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::CreateTag {
                    name,
                    color,
                    profile,
                } => {
                    let paths = std::mem::take(&mut self.state.profile_ui.new_tag_paths);
                    let command = if paths.is_empty() {
                        fldr_core::fs::tag_db::TagDbCmd::CreateTag {
                            name,
                            color,
                            profile,
                        }
                    } else {
                        fldr_core::fs::tag_db::TagDbCmd::CreateAndAssignTag {
                            name,
                            color,
                            profile,
                            paths,
                        }
                    };
                    let _ = self.tag_db_tx.send(command);
                }
                Action::RenameTag { tag, name } => {
                    if let Some(def) = self.state.tag_cache.defs.iter_mut().find(|d| d.id == tag) {
                        def.name = name.clone();
                    }
                    let _ = self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::RenameTag { tag, name });
                }
                Action::OpenCreateTagOverlay { global } => {
                    self.state.profile_ui.creating_tag = true;
                    self.state.profile_ui.adding_tag = true;
                    self.state.profile_ui.editing_tag = None;
                    self.state.profile_ui.new_tag_global = global;
                    self.state.profile_ui.new_tag_name.clear();
                    self.state.profile_ui.new_tag_color = fldr_model::profiles::PRESET_COLORS[0];
                    self.state.profile_ui.new_tag_paths.clear();
                }
                Action::OpenRenameTagOverlay {
                    tag,
                    name,
                    color,
                    global,
                } => {
                    self.state.profile_ui.creating_tag = true;
                    self.state.profile_ui.adding_tag = true;
                    self.state.profile_ui.editing_tag = Some(tag);
                    self.state.profile_ui.new_tag_global = global;
                    self.state.profile_ui.new_tag_name = name;
                    self.state.profile_ui.new_tag_color = color;
                    self.state.profile_ui.new_tag_paths.clear();
                }
                Action::CloseCreateTagOverlay => {
                    self.state.profile_ui.creating_tag = false;
                    self.state.profile_ui.adding_tag = false;
                    self.state.profile_ui.editing_tag = None;
                    self.state.profile_ui.new_tag_name.clear();
                    self.state.profile_ui.new_tag_paths.clear();
                    self.create_tag_input = None;
                }
                Action::DeleteTag(tag) => {
                    self.state.tag_cache.defs.retain(|d| d.id != tag);
                    for tags in self.state.tag_cache.for_path.values_mut() {
                        tags.retain(|t| *t != tag);
                    }
                    let _ = self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::DeleteTag(tag));
                }
                Action::AssignTagToFiles { tag, paths } => {
                    // Only real filesystem paths belong in the tag DB: archive/remote
                    // entries are virtual and `$R` recycle payloads are transient.
                    let paths: Vec<_> = paths
                        .into_iter()
                        .filter(|p| p.exists() && !fldr_core::fs::paths::is_recycle_bin_path(p))
                        .collect();
                    if paths.is_empty() {
                        self.toast_error(rust_i18n::t!("tags_paths_blocked").into_owned());
                        continue;
                    }
                    self.operation_feedback.borrow_mut().begin_tag(tag, &paths);
                    if self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::AssignTag { tag, paths: paths.clone() }).is_err() {
                        self.operation_feedback.borrow_mut().finish_tag(tag, &paths);
                        for path in &paths { self.dropzone_pending_tags.remove(path); }
                        self.toast_error(rust_i18n::t!("tags_assignment_failed").into_owned());
                    }
                    let _ = self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::QueryPathsForTag(tag));
                }
                Action::UnassignTagFromFiles { tag, paths } => {
                    self.state.tag_cache.unassign_local(tag, &paths);
                    let _ = self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::UnassignTag { tag, paths });
                    let _ = self
                        .tag_db_tx
                        .send(fldr_core::fs::tag_db::TagDbCmd::QueryPathsForTag(tag));
                }
                Action::OpenTagResults { pane, tag } => self.open_tag_results(pane, tag),
                Action::OpenSpaceLens { pane, path } => self.open_space_lens(pane, path),
                Action::ZoomIn => {
                    self.state.settings.global_zoom =
                        (self.state.settings.global_zoom * 1.1).min(3.0);
                    fldr_core::util::config::save_settings(&self.state.settings);
                    self.theme_dirty = true;
                }
                Action::ZoomOut => {
                    self.state.settings.global_zoom =
                        (self.state.settings.global_zoom / 1.1).max(0.5);
                    fldr_core::util::config::save_settings(&self.state.settings);
                    self.theme_dirty = true;
                }
                Action::ZoomReset => {
                    self.state.settings.global_zoom = 1.0;
                    fldr_core::util::config::save_settings(&self.state.settings);
                    self.theme_dirty = true;
                }
                Action::PaneContentZoomIn => {
                    self.pane_ctrl_scroll(self.state.focused_tile, 1.0);
                }
                Action::PaneContentZoomOut => {
                    self.pane_ctrl_scroll(self.state.focused_tile, -1.0);
                }
                Action::MountDevice(dev) => self.mount_device(dev),
                Action::UnmountDevice(dev) => self.unmount_device(dev),
                Action::NavigateIntoArchive {
                    tab,
                    archive,
                    inner,
                } => {
                    self.navigate_into_archive(tab, archive, inner);
                }
                Action::ExtractArchiveTo { tab, items, dest } => {
                    self.extract_archive_items(tab, items, dest);
                }
                #[cfg(feature = "provider-host")]
                Action::Cloud(action) => self.handle_cloud_action(action),
                Action::Ext(e) => self.handle_ext_action(e),

                // ── Preview editor ────────────────────────────────────────────
                Action::SavePreviewFile => {
                    if let Some(editor) = &mut self.preview_editor {
                        if editor.read_only { continue; }
                        if editor.dirty {
                            // `cached_text` is kept current by the InputState Change
                            // subscription; no `cx` needed here.
                            let text = editor.cached_text.clone();
                            let path = editor.path.clone();
                            editor.dirty = false;
                            // Write on a blocking thread so the UI stays responsive.
                            let rt = self.rt.clone();
                            rt.spawn(async move {
                                let _ = tokio::task::spawn_blocking(move || {
                                    #[allow(clippy::disallowed_methods)]
                                    let _ = std::fs::write(&path, text.as_bytes());
                                })
                                .await;
                            });
                        }
                    }
                }
                Action::TogglePreviewEditMode => {
                    use fldr_model::profiles::PreviewFeature;
                    let mut prefs = self.state.profiles.active().scoped::<PreviewFeature>();
                    prefs.edit_mode = !prefs.edit_mode;
                    // Update the live editor state; the render uses editor.editing.
                    if let Some(editor) = &mut self.preview_editor {
                        editor.editing = prefs.edit_mode;
                    }
                    self.state
                        .profiles
                        .active_mut()
                        .set_scoped::<PreviewFeature>(&prefs);
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::TogglePreviewLineNumbers => {
                    use fldr_model::profiles::PreviewFeature;
                    let mut prefs = self.state.profiles.active().scoped::<PreviewFeature>();
                    prefs.show_line_numbers = !prefs.show_line_numbers;
                    // Mark the live editor so render_text_preview syncs InputState.
                    if let Some(editor) = &mut self.preview_editor {
                        editor.line_numbers = prefs.show_line_numbers;
                        editor.ln_needs_sync = true;
                    }
                    self.state
                        .profiles
                        .active_mut()
                        .set_scoped::<PreviewFeature>(&prefs);
                    fldr_core::util::config::save_profiles(&self.state.profiles);
                }
                Action::PreviewZoomIn => {
                    let tab = self.state.focused_tile;
                    let v = self.preview_view.entry(tab).or_default();
                    v.zoom = (v.zoom * 1.25).clamp(0.1, 48.0);
                }
                Action::PreviewZoomOut => {
                    let tab = self.state.focused_tile;
                    let v = self.preview_view.entry(tab).or_default();
                    v.zoom = (v.zoom / 1.25).clamp(0.1, 48.0);
                }
                Action::PreviewZoomFit => {
                    let tab = self.state.focused_tile;
                    let v = self.preview_view.entry(tab).or_default();
                    v.zoom = 1.0;
                    v.pan_x = 0.0;
                    v.pan_y = 0.0;
                }
            }
        }
    }
}

fn unique_child_name(dir: &std::path::Path, base: &str) -> String {
    fldr_core::fs::transfer::unique_target(dir, std::ffi::OsStr::new(base))
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

impl App {
    fn copy_paths_as_text(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() { return; }
        let text = fldr_core::util::display::clipboard_path_text(paths);
        let result = arboard::Clipboard::new().and_then(|mut clipboard| {
            #[cfg(target_os = "linux")]
            {
                use arboard::{LinuxClipboardKind, SetExtLinux};
                clipboard.set_text(text.clone())?;
                let _ = clipboard.set().clipboard(LinuxClipboardKind::Primary).text(text);
                Ok(())
            }
            #[cfg(not(target_os = "linux"))]
            clipboard.set_text(text)
        });
        if let Err(error) = result {
            self.toast_error(rust_i18n::t!("err_clipboard", e = error.to_string()).into_owned());
        }
    }

    pub(crate) fn copy_focused(&mut self) {
        let paths = self.selected_paths();
        if !paths.is_empty() {
            self.process_actions(vec![Action::Copy(paths)]);
        }
    }

    pub(crate) fn cut_focused(&mut self) {
        if self
            .state
            .active_tab_data()
            .map_or(false, |t| t.location.is_archive())
        {
            self.toast_error(rust_i18n::t!("root_cut_archive_error").into());
            return;
        }
        let paths = self.selected_paths();
        if !paths.is_empty() {
            self.process_actions(vec![Action::Cut(paths)]);
        }
    }

    pub(crate) fn paste_focused(&mut self) {
        if self
            .state
            .active_tab_data()
            .map_or(false, |t| t.location.is_archive())
        {
            self.toast_error(rust_i18n::t!("root_paste_archive_error").into());
            return;
        }
        let dest = self.state.active_tab_data().and_then(|t| {
            if let Some(p) = t.location.fs_dir() {
                return Some(p.to_path_buf());
            }
            #[cfg(feature = "provider-host")]
            if matches!(t.location, fldr_model::location::Location::Remote { .. }) {
                return Some(PathBuf::new());
            }
            None
        });
        if let Some(dest) = dest {
            self.process_actions(vec![Action::Paste { dest }]);
        }
    }

    pub(crate) fn detach_focused_tab(&mut self) {
        self.window_requests.push(super::windowing::WindowRequest::Move(self.state.focused_tile));
    }

    pub(crate) fn spawn_new_window(&mut self, target_dir: Option<PathBuf>) {
        self.window_requests.push(super::windowing::WindowRequest::Open(target_dir));
    }

    pub(crate) fn close_search_in_place(&mut self, tile: fldr_model::layout_tree::TileId) {
        self.restore_search_original_entries(tile);
        if let Some(ts) = self.state.tab_states.get_mut(&tile) {
            ts.search.active = false;
            ts.search.focus = false;
            ts.search.query.clear();
            ts.search.status = fldr_model::tab::SearchStatus::Idle;
            ts.search.error = None;
            ts.filter.clear();
            ts.visible_valid = false;
            ts.selection.clear();
        }
        self.search_inputs.remove(&tile);
    }

    pub(crate) fn refresh_search_in_place(&mut self, tile: fldr_model::layout_tree::TileId) {
        let Some((query, recursive)) = self.state.tab_states.get(&tile).map(|ts| {
            (
                ts.search.query.trim().to_string(),
                ts.search.recursive && ts.search.active && !self.is_network_server_pane(tile),
            )
        }) else {
            return;
        };

        if query.is_empty() {
            self.restore_search_original_entries(tile);
            if let Some(ts) = self.state.tab_states.get_mut(&tile) {
                ts.filter.clear();
                ts.visible_valid = false;
                ts.search.status = fldr_model::tab::SearchStatus::Idle;
                ts.search.error = None;
                ts.selection.clear();
            }
            return;
        }

        if !recursive {
            self.restore_search_original_entries(tile);
            let Some((generation, entries, show_files, show_folders, version)) =
                self.state.tab_states.get_mut(&tile).map(|ts| {
                    (
                        ts.search.begin_request(),
                        ts.entries.clone(),
                        ts.show_files,
                        ts.show_folders,
                        ts.entries_version,
                    )
                })
            else {
                return;
            };
            let tx = self.tx.clone();
            self.rt.spawn_blocking(move || {
                let (visible, counts) = fldr_model::tab::filter_visible_entries(
                    &entries,
                    &query,
                    show_files,
                    show_folders,
                );
                let _ = tx.send(fldr_model::app_state::BgResult::FolderFilterResults {
                    source: (version, show_files, show_folders),
                    tab: tile,
                    gen: generation,
                    query,
                    visible,
                    counts,
                });
            });
            return;
        }

        let Some(root) = self
            .tab_data_for(tile)
            .and_then(|td| td.location.fs_dir().map(|p| p.to_path_buf()))
        else {
            return;
        };
        let show_hidden = self.state.settings.show_hidden;
        let generation = {
            let Some(ts) = self.state.tab_states.get_mut(&tile) else {
                return;
            };
            if ts.search.original_entries.is_none() {
                ts.search.original_entries = Some(ts.entries.clone());
            }
            ts.filter.clear();
            ts.visible_valid = false;
            ts.search.begin_request()
        };

        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match fldr_core::search::name::search_names_recursive(root, query, show_hidden).await {
                Ok(entries) => {
                    let _ = tx.send(fldr_model::app_state::BgResult::SearchInPlaceResults {
                        tab: tile,
                        gen: generation,
                        entries,
                    });
                }
                Err(err) => {
                    let _ = tx.send(fldr_model::app_state::BgResult::SearchInPlaceError {
                        tab: tile,
                        gen: generation,
                        error: err.to_string(),
                    });
                }
            }
        });
    }

    fn restore_search_original_entries(&mut self, tile: fldr_model::layout_tree::TileId) {
        let Some(ts) = self.state.tab_states.get_mut(&tile) else {
            return;
        };
        if let Some(entries) = ts.search.original_entries.take() {
            ts.set_entries(entries);
        }
    }

    pub(crate) fn spawn_terminal(&mut self, dir: &std::path::Path) {
        #[cfg(windows)]
        if let Err(error) = spawn_windows_terminal(dir, false) {
            self.toast_error(format!("Windows Terminal: {error}"));
        }
        #[cfg(not(windows))]
        spawn_terminal(dir);
    }

    pub(crate) fn spawn_terminal_elevated(&mut self, dir: &std::path::Path) {
        #[cfg(windows)]
        if let Err(error) = spawn_windows_terminal(dir, true) {
            self.toast_error(format!("Windows Terminal: {error}"));
        }
        #[cfg(not(windows))]
        self.spawn_terminal(dir);
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn spawn_windows_terminal(dir: &std::path::Path, elevated: bool) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("folder unavailable: {}", dir.display())));
    }
    // Resolve the Windows app execution alias without searching the working
    // directory. An elevated request must never fall back to an arbitrary PATH.
    let terminal = dirs::data_local_dir()
        .filter(|base| base.is_absolute())
        .map(|base| base.join(r"Microsoft\WindowsApps\wt.exe"))
        .filter(|path| path.symlink_metadata().is_ok())
        .or_else(|| if elevated { None } else { fldr_core::ext::registry::binary_path("wt.exe") })
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "Windows Terminal alias unavailable"))?;
    if dir.as_os_str().to_string_lossy().contains(';') {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "Windows Terminal treats semicolons as command separators"));
    }
    if !elevated {
        std::process::Command::new(&terminal).arg("-d").arg(dir).spawn()?;
        return Ok(());
    }
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;
    use std::os::windows::ffi::OsStrExt;
    let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let exe: Vec<u16> = terminal.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // Windows path components cannot contain a quote, so this preserves one -d argument.
    let mut arguments = std::ffi::OsString::from("-d \"");
    arguments.push(dir.as_os_str());
    // Escape trailing backslashes before the closing Windows argument quote.
    for _ in dir.as_os_str().as_encoded_bytes().iter().rev().take_while(|c| **c == b'\\') {
        arguments.push("\\");
    }
    arguments.push("\"");
    let params: Vec<u16> = arguments.encode_wide().chain(std::iter::once(0)).collect();
    let result = unsafe { ShellExecuteW(None, PCWSTR(verb.as_ptr()), PCWSTR(exe.as_ptr()),
        PCWSTR(params.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL) };
    if (result.0 as isize) <= 32 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn is_in_path(name: &str) -> bool {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn launch_emulator(bin: &str, dir: &std::path::Path) -> std::io::Result<std::process::Child> {
    let bin_name = std::path::Path::new(bin)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(bin);

    let mut cmd = std::process::Command::new(bin);
    cmd.current_dir(dir);

    match bin_name {
        "kitty" => {
            cmd.arg("--directory").arg(dir);
        }
        "alacritty" | "foot" | "ghostty" | "gnome-terminal" | "xfce4-terminal" => {
            cmd.arg("--working-directory").arg(dir);
        }
        "wezterm" => {
            cmd.arg("start").arg("--cwd").arg(dir);
        }
        "konsole" => {
            cmd.arg("--workdir").arg(dir);
        }
        _ => {}
    }
    cmd.spawn()
}

#[cfg(not(windows))]
pub(crate) fn spawn_terminal(dir: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        // 1. Evalúa primero la variable de entorno $TERMINAL
        if let Ok(term) = std::env::var("TERMINAL") {
            let term = term.trim();
            if !term.is_empty() && launch_emulator(term, dir).is_ok() {
                return;
            }
        }

        // 2. Si no existe, intenta x-terminal-emulator
        if is_in_path("x-terminal-emulator") && launch_emulator("x-terminal-emulator", dir).is_ok() {
            return;
        }

        // 3. Si no existe, busca en $PATH terminales comunes:
        // kitty, alacritty, foot, ghostty, wezterm, gnome-terminal, konsole, xfce4-terminal, xterm
        const COMMON_TERMINALS: &[&str] = &[
            "kitty",
            "alacritty",
            "foot",
            "ghostty",
            "wezterm",
            "gnome-terminal",
            "konsole",
            "xfce4-terminal",
            "xterm",
        ];
        for &term in COMMON_TERMINALS {
            if is_in_path(term) && launch_emulator(term, dir).is_ok() {
                return;
            }
        }

        let _ = launch_emulator("x-terminal-emulator", dir).or_else(|_| launch_emulator("xterm", dir));
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-a")
            .arg("Terminal")
            .arg(dir)
            .spawn();
    }
}
