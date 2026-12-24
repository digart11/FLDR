//! gpui UI layer.

pub const RADIUS: f32 = 6.0;
pub const SIDE_PANEL_VERTICAL_INSET: f32 = 8.0;

/// Base rem size in px — matches the zoom baseline set in `app/theme.rs`
/// (`Theme.font_size = BASE_PX * global_zoom`).
pub const BASE_PX: f32 = 16.0;

/// Zoom-aware replacement for `px(n)` in any `Styled` call
/// (`.w`/`.h`/`.gap`/`.p`/`.text_size`/`.size`/`.min_w`/`.max_w`/...).
/// Scales with the window's rem_size the same way gpui's own `.p_1()`/`.gap_2()`
/// shorthand already does, so it composes with the app's global zoom.
pub fn rem_px(n: f32) -> gpui::Rems {
    gpui::rems(n / BASE_PX)
}

/// Same idea, but resolved to raw `Pixels` for `canvas()` paint closures, where
/// gpui's length system (`Rems`/`DefiniteLength`) doesn't apply.
pub fn rem_px_abs(n: f32, window: &gpui::Window) -> gpui::Pixels {
    gpui::px(n * f32::from(window.rem_size()) / BASE_PX)
}

pub(crate) mod typography;
pub mod breadcrumb_menu;
pub mod chrome;
pub(crate) mod navigation_policy;
pub(crate) mod address_bar;
pub(crate) mod address_policy;
pub(crate) mod address_surface;
pub(crate) mod path_completion;
pub(crate) mod tab_shape;
pub(crate) mod parent_entry;
pub(crate) mod grid_presentation;
pub(crate) mod status_layout;
pub(crate) mod glass_ink;
pub(crate) mod chrome_geometry;
pub(crate) mod tab_overflow;
pub(crate) mod appearance_policy;
pub(crate) mod window_geometry;
pub(crate) mod window_placement;
pub mod cleanup;
pub mod chrome_dg;
pub mod dg;
pub(crate) mod current_bounds;
pub(crate) mod converter;
pub mod dock;
pub mod dock_host;
pub(crate) mod dir_ring;
pub mod drag;
pub mod drag_hover;
pub mod edge_autoscroll;
pub mod file_icons;
pub(crate) mod file_filter;
pub mod glass;
pub(crate) mod icon_requests;
pub mod icons;
pub mod inspector;
#[cfg(feature = "ui-lab")]
pub(crate) mod preview_lab;
pub(crate) mod preview_image;
pub(crate) mod quick_view;
pub(crate) mod preview_delay;
// Historical layout fixtures; the application uses the retained preview.
#[cfg(test)]
mod inspector_dg;
pub mod interactions;
pub(crate) mod click_navigation;
pub mod layout_region;
pub(crate) mod loading_spinner;
pub mod motion;
pub(crate) mod operation_feedback;
pub(crate) mod reveal;
pub(crate) mod group_header;
pub mod overlay_focus;
pub mod overlays;
pub mod palette;
pub mod palette_host;
pub mod pane_panel;
pub mod root;
pub mod search_shell;
pub mod selection_checkbox;
pub(crate) mod selection_text;
pub(crate) mod settings_palette;
pub(crate) mod pointer_state;
pub(crate) mod view_selector_policy;
pub(crate) mod view_mode_selector;
pub(crate) mod details_geometry;
pub(crate) mod context_metadata;
mod folder_size_notice;
mod folder_header;
mod folder_stats_presentation;
pub mod shell_context_menu;
pub mod sidebar;
pub(crate) mod sidebar_layout;
pub(crate) mod sidebar_bookmarks;
pub(crate) mod sidebar_collection;
pub(crate) mod sidebar_feedback;
pub(crate) mod sidebar_ink;
// Historical layout fixture; production uses the composed sidebar + RowInk.
#[cfg(test)]
mod sidebar_dg;
pub(crate) mod sidebar_places;
pub(crate) mod sidebar_network;
pub(crate) mod network;
pub(crate) mod folder_compare;
pub(crate) mod sidebar_presentation;
pub mod size_filter_menu;
pub mod surface;
pub(crate) mod tab_reorder;
pub mod syntax_provider;
pub mod tag_picker_menu;
pub mod text_input;
pub(crate) mod theme_editor;
#[cfg(windows)]
pub(crate) mod shell_overlays;
pub mod thumbs;
pub(crate) mod thumbnail_demand;
pub(crate) mod thumbnail_cache;
pub mod tooltips;
pub mod type_filter_menu;
pub mod views;
pub(crate) mod view_continuity;
pub mod window_chrome;
