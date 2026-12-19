//! File-view renderers split out of `root.rs` by view mode.
use crate::app::App;
use crate::input::action::Action;
use crate::ui::root::{ctrl_scroll, DraggedFiles};
use atlas_model::layout_tree::Tile;
use atlas_model::location::Location;
use atlas_model::pane::TabId;
use atlas_model::tab::LoadState;
use gpui::prelude::*;
use gpui::{Div, Entity, MouseButton, MouseDownEvent, Stateful, Window};
use gpui_component::ElementExt;
use std::path::PathBuf;


/// Presentation-only filename; never use for filesystem operations or rename input.
/// Keep unknown extensions visible rather than disguising unfamiliar file types.
pub(crate) fn file_label<'a>(name: &'a str, is_dir: bool, show_extensions: bool) -> &'a str {
    if is_dir || show_extensions || name.starts_with('.') {
        return name;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else { return name; };
    if stem.is_empty() || ext.is_empty() { return name; }
    // Common, recognized formats. Unrecognized types retain their suffix.
    let known = matches!(ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif" | "avif" |
        "cr2" | "cr3" | "nef" | "arw" | "dng" | "raf" | "orf" | "rw2" | "pef" |
        "psd" | "psb" | "ai" | "eps" | "svg" | "pdf" | "ico" |
        "txt" | "rtf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "csv" | "md" |
        "zip" | "rar" | "7z" | "gz" | "tar" | "bz2" | "xz" |
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "mp3" | "flac" | "wav" | "aac" |
        "exe" | "dll" | "msi" | "lnk" | "bat" | "cmd" | "ps1" | "reg" | "json" | "xml" | "html" | "css" | "js" | "rs" | "cpp" | "h"
    );
    if known { stem } else { name }
}

#[cfg(feature = "ui-lab")]
pub mod chrome_diagnostic;
pub mod details;
pub(crate) mod this_pc;
pub mod details_dg;
pub mod details_element;
pub mod details_header_element;
pub mod details_ring;
#[cfg(all(feature = "ui-lab", feature = "provider-host"))]
pub mod cloud_diagnostic;
pub mod grid_dg;
#[cfg(feature = "ui-lab")]
pub mod selection_diagnostic;
pub mod list_dg;
pub mod miller_dg;
mod batch_row;
mod rename;
pub mod space_lens;
pub mod tabs_bar_element;
pub mod tree_dg;
pub(crate) mod transition;
#[cfg(feature = "ui-lab")]
pub use transition::diagnostic as view_controls_diagnostic;

pub(super) fn on_pane_rubber_mouse_down(
    view: &Entity<App>,
    pane_id: TabId,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static {
    let rubber_view = view.clone();
    move |ev, _window, cx| {
        rubber_view.update(cx, |this, cx| {
            this.selection_left_mouse_down(
                crate::app::RubberTarget::Pane(pane_id),
                None,
                ev.position,
                ev.modifiers.shift,
                ev.modifiers.control || ev.modifiers.platform,
                ev.click_count,
                cx,
            );
        });
        cx.stop_propagation();
    }
}



/// Shared empty-space / background interactions for a pane container, applied
/// identically by every view renderer (grid, list, details, miller):
/// - Left mousedown: commit any in-flight rename, start rubber-band selection
///   (Miller columns route through their own selection target).
/// - Right mousedown: background context menu for filesystem locations.
/// - Drops on empty space: routed through `drop_files_on_pane` (which handles
///   Directory/Tag/RecycleBin/Archive/Remote semantics centrally).
/// - Click: focus the pane. Scroll: ctrl-wheel zoom.
pub(super) fn pane_background_interactions(
    el: Stateful<Div>,
    view: &Entity<App>,
    pane_id: TabId,
) -> Stateful<Div> {
    let menu_view = view.clone();
    let drop_view = view.clone();
    let drop_ext_view = view.clone();
    let focus_view = view.clone();
    let scroll_view = view.clone();
    el.on_mouse_down(MouseButton::Left, on_pane_rubber_mouse_down(view, pane_id))
        .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            let pos = ev.position;
            menu_view.update(cx, |this, cx| {
                if this.is_network_server_pane(pane_id) {
                    this.activate_tab(pane_id);
                    this.open_background_ctx_menu(None, pos, window, cx);
                    cx.stop_propagation();
                } else if let Some(path) = this
                    .tab_data_for(pane_id)
                    .and_then(|t| t.location.fs_dir().map(|p| p.to_path_buf()))
                {
                    this.open_background_ctx_menu(Some(path), pos, window, cx);
                    cx.notify();
                }
            });
        })
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            let paths = d.paths.clone();
            let pos = window.mouse_position();
            drop_view.update(cx, |this, cx| {
                if let Some(command) = this.drag_hover_drop_command_at(f32::from(pos.x), f32::from(pos.y)) {
                    this.execute_drag_hover_drop_command(command, paths, true);
                } else {
                    this.drop_files_on_pane(pane_id, paths, false);
                }
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            let paths = paths.paths().to_vec();
            let pos = window.mouse_position();
            drop_ext_view.update(cx, |this, cx| {
                if let Some(command) = this.drag_hover_drop_command_at(f32::from(pos.x), f32::from(pos.y)) {
                    this.execute_drag_hover_drop_command(command, paths, false);
                } else {
                    this.drop_files_on_pane(pane_id, paths, true);
                }
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            focus_view.update(cx, |this, cx| {
                this.activate_tab(pane_id);
                cx.notify();
            });
        })
        .on_scroll_wheel(move |ev, window, cx| ctrl_scroll(ev, pane_id, &scroll_view, window, cx))
}

/// Data shown by the per-item hover tooltip.
pub(super) type EntryTooltip = (
    String,
    PathBuf,
    bool,
    Option<u64>,
    Option<std::time::SystemTime>,
);

/// Hover tooltip for a canvas row/cell, hosted in a transparent sibling overlay
/// keyed by the hovered item. gpui only retargets a tooltip when its element id
/// changes; re-keying the *content's* ancestor instead changes the global id of
/// every element beneath it and resets all their `use_keyed_state` (checkbox pop,
/// FLIP, presence, disclosure) on each hover change — the selection checkboxes
/// then restart their pop animation every time the mouse crosses a row.
pub(super) fn hover_tooltip_overlay(
    scope: &'static str,
    pane_id: TabId,
    target: usize,
    data: EntryTooltip,
) -> gpui::AnyElement {
    let (name, path, is_dir, size, modified) = data;
    gpui::div()
        .id(gpui::SharedString::from(format!("{scope}-tip-{}-{target}", pane_id.0)))
        .absolute()
        .inset_0()
        .tooltip_in_session(crate::ui::tooltips::file_tooltip_session, move |window, cx| {
            crate::ui::tooltips::entry_hover_tooltip(
                name.clone(),
                path.clone(),
                is_dir,
                size,
                modified,
                window,
                cx,
            )
        })
        .into_any_element()
}

pub(super) fn should_suppress_loading(location: &Location) -> bool {
    matches!(location, Location::Directory(_))
}

impl App {
    /// Tree indexes refer to expanded visible rows rather than flat entries.
    /// Keep its activation behavior here while sharing the selection model and
    /// the pane's single rubber-band motor with every other view.
    pub(crate) fn tree_entry_left_mouse_down(
        &mut self,
        pane: TabId,
        index: usize,
        path: PathBuf,
        is_dir: bool,
        pos: gpui::Point<gpui::Pixels>,
        shift: bool,
        ctrl: bool,
        click_count: usize,
        cx: &mut gpui::Context<Self>,
    ) {
        self.pending_folder_click = None;
        if self.suppress_navigation_double_click(pane, pos, click_count) {
            return;
        }
        if self.rename_edit.is_some() {
            self.commit_rename(cx);
        }
        if self.ctx_menu.is_some() {
            return;
        }
        self.activate_tab(pane);
        if self.state.settings.single_click_opens_folder(is_dir, click_count, shift || ctrl) {
            self.queue_tree_folder_click(pane, index, path, pos);
        } else if click_count >= 2 && !shift && !ctrl {
            if is_dir {
                if self.is_network_server_pane(pane) {
                    self.navigate_entry(pane, path);
                } else {
                    self.process_actions([Action::ToggleTreeExpand(path)]);
                }
            } else {
                let archive_root = self.state.tab_states.get(&pane)
                    .and_then(|tab| tab.visible_tree_rows_snapshot().get(index).map(|row| row.0.archive_root()))
                    .flatten();
                self.activate_file_path(pane, path, archive_root);
            }
        } else {
            let selected = self.state.tab_states.get(&pane)
                .is_some_and(|tab| tab.selection.selected.contains(&index));
            let selected_click = selected && self.state.tab_states.get(&pane).is_some_and(|tab| tab.selection.selected.len() > 1);
            if (!selected || selected_click) && !shift && !ctrl {
                self.begin_rubber(pane, pos, false);
                if selected_click { if let Some(r) = self.rubber.as_mut() { r.selected_click = Some(index); } }
            }
            if let Some(tab) = self.state.tab_states.get_mut(&pane) {
                let sole = selected && tab.selection.selected.len() == 1;
                let slow = tab.selection.slow_rename_click(index, std::time::Instant::now(), !shift && !ctrl);
                if slow && sole {
                    self.pending_rename = Some((pane, path, false));
                }
                if !selected || shift || ctrl {
                    let visible: Vec<_> = (0..tab.visible_tree_rows_snapshot().len()).collect();
                    tab.selection.select(index, &visible, shift, ctrl);
                }
            }
        }
        self.notify_pane(pane, cx);
        cx.notify();
    }

    pub(super) fn empty_pane_message(
        &self,
        pane_id: TabId,
        empty_message: String,
    ) -> Option<String> {
        let load_state = self.state.tab_states.get(&pane_id).map(|t| &t.load_state);
        let is_local_dir = self
            .state
            .pane_tree
            .tiles
            .get(pane_id)
            .and_then(|tile| match tile {
                Tile::Pane(pane) => Some(&pane.location),
                _ => None,
            })
            .is_some_and(should_suppress_loading);
        match load_state {
            // Still loading or not yet started — suppress for local dirs (avoids
            // a flash of "Empty folder" before the async listing arrives).
            Some(LoadState::Loading) | Some(LoadState::NotLoaded) => {
                (!is_local_dir).then(|| rust_i18n::t!("miller_loading").into_owned())
            }
            Some(LoadState::Error(error)) => Some(if error.is_empty() {
                rust_i18n::t!("miller_error").into_owned()
            } else {
                error.clone()
            }),
            _ => Some(if self.state.tab_states.get(&pane_id).is_some_and(|state|
                !state.entries.is_empty() || state.has_excluded_items) {
                rust_i18n::t!("view_all_items_hidden").into_owned()
            } else if self.is_network_server_pane(pane_id) {
                "No visible shares".to_string()
            } else { empty_message }),
        }
    }
}

pub(crate) mod detail_separators;

fn item_opacity(hidden: bool, dimmed: bool) -> Option<f32> {
    if dimmed { Some(rename::DIM_OPACITY) } else { hidden.then_some(0.73) }
}

#[test]
fn rc2_item_opacity() {
    assert_eq!(item_opacity(false, false), None);
    assert_eq!(item_opacity(true, false), Some(0.73));
    assert_eq!(item_opacity(true, true), Some(rename::DIM_OPACITY));
}
