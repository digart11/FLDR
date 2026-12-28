//! Phase B: left sidebar as a Dock `left_dock` panel.
//!
//! `SidebarPanel` is its own gpui `Entity` (like `FilePanel`) so it can live in the
//! `DockArea`'s left dock. It reads `AppState` through a weak handle and navigates
//! the focused pane on click. Places + Bookmarks land here; Tags/Drives/Cloud are
//! added with their subsystems (Phase H).

use crate::app::nav::NavKind;
use crate::app::App as FldrApp;
use crate::input::action::Action;
use crate::ui::drag_hover::{
    drag_hover_recorder, drag_hover_recorder_with_drop, sidebar_scroll_recorder, DragHoverCommand,
    DragHoverDropCommand, DragHoverId, DragHoverKind,
};
use crate::ui::glass::{control_colors, control_hover};
use crate::ui::icons::{themed_fldr_logo, file_type_icon, icon, is_windows_theme, FldrIcon};
use crate::ui::root::DraggedFiles;
#[cfg(all(feature = "provider-host", windows))]
use crate::InstallWinFspForRemote;
use crate::{
    OpenPropertiesForPath, OpenSpaceLensForPath, OpenThisPcProperties, SidebarDeleteTag,
    SidebarHideSection, SidebarMoveSectionDown, SidebarMoveSectionUp, SidebarNewGlobalTag,
    SidebarNewProfileTag, SidebarRemoveBookmark, SidebarRenameTag, SidebarResetSections,
    SidebarToggleSection,
};
#[cfg(feature = "provider-host")]
use crate::{RemoveCloudRemote, StartRenameCloudRemote};
use fldr_model::file_entry::FileKind;
use fldr_model::location::Location;
use fldr_model::profiles::{SectionKind, SidebarSection};
use fldr_model::tag_cache::TagId;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{
    auto, div, hsla, img, point, px, Anchor, AnimationExt, AnyElement, App, Context,
    Entity, EventEmitter, FocusHandle, Focusable, Hsla, MouseButton, MouseDownEvent, RenderOnce,
    SharedString, Styled, WeakEntity, Window,
};
use gpui_component::dock::{Panel, PanelControl, PanelEvent};
use gpui_component::menu::{ContextMenuExt, PopupMenu};
use gpui_component::menu::PopupMenuItem;
use crate::ui::sidebar_ink::{RowInk, RowIcon, icon_or_texture};
use crate::ui::sidebar_network::CloudLabel;
use gpui_component::popover::{Popover, PopoverState};
use gpui_component::scroll::ScrollableElement;
use gpui_component::tooltip::Tooltip;
use gpui_component::StyledExt as _;
use gpui_component::{h_flex, kbd::Kbd, v_flex, ActiveTheme, ElementExt, Selectable};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct SidebarStyle {
    pub hover: Hsla,
    pub active_bg: Hsla,
    /// Text/icon ink of the active row (theme `sidebar.accent.foreground`).
    pub active_fg: Hsla,
    pub accent: Hsla,
    pub fg: Hsla,
    pub muted: Hsla,
    pub windows_theme: bool,
}

#[derive(Clone, Copy)]
pub struct MenuColors {
    pub fg: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_fg: Hsla,
    pub hover: Hsla,
    pub action_hover: Hsla,
    pub danger: Hsla,
}

const FLDR_LAUNCHER_MENU_WIDTH: f32 = 260.0;
const PROFILE_MENU_WIDTH: f32 = 236.0;

pub struct SidebarPanel {
    app: WeakEntity<FldrApp>,
    focus_handle: FocusHandle,
    scroll: gpui::ScrollHandle,
    dropzone_scroll: gpui::ScrollHandle,
    compact_scroll: gpui::ScrollHandle,
    upper_height: f32,
    navigation_scroll: [gpui::ScrollHandle; 2],
    navigation_natural: [f32; 2],
    fixed_header_height: f32,
    navigation_drag: Option<(usize, f32, f32)>,
    navigation_visible: [f32; 2],
    navigation_budget: f32,
    allocated_height: f32,
    /// App is intentionally observed broadly so state changes made by actions,
    /// background drains, and filesystem notifications remain visible. This
    /// fingerprint gates the expensive retained-element rebuild: split/hover
    /// updates that do not change sidebar-visible state do not notify this view.
    sidebar_fingerprint: u64,
    #[cfg(windows)]
    devices_collapsed: bool,
}

impl SidebarPanel {
    pub(crate) fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    fn finish_navigation_resize(&mut self, cx: &mut Context<Self>) {
        if self.navigation_drag.take().is_some() {
            if let Some(app) = self.app.upgrade() { app.update(cx, |app, _| app.commit_settings()); }
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn navigation_section(&mut self, index: usize, header: gpui::AnyElement, body: gpui::AnyElement,
        height: f32, collapsed: bool, zoom: f32, style: SidebarStyle, cx: &mut Context<Self>) -> gpui::AnyElement {
        let panel = cx.entity();
        let content = div().w_full().h_auto().flex_none().child(body)
            .on_prepaint_child(move |bounds, _, cx| {
                panel.update(cx, |this, cx| {
                    let natural = f32::from(bounds.size.height) / zoom + 34.0;
                    if (this.navigation_natural[index] - natural).abs() > 0.5 {
                        this.navigation_natural[index] = natural; cx.notify();
                    }
                });
            });
        let scroll = self.navigation_scroll[index].clone();
        let body = div().id(SharedString::from(format!("navigation-scroll-{index}")))
            .flex_1().min_h_0().w_full().relative().overflow_y_scroll().track_scroll(&scroll)
            .child(content).vertical_scrollbar(&scroll);
        let handle = div().id(SharedString::from(format!("navigation-resize-{index}")))
            .w_full().h(crate::ui::rem_px(6.)).flex_none().cursor(gpui::CursorStyle::ResizeUpDown)
            .flex().justify_center().items_center()
            .child(div().w(crate::ui::rem_px(28.)).h(px(1.)).bg(style.muted.opacity(0.35)))
            .hover(move |s| s.bg(style.hover))
            .tooltip(|window, cx| Tooltip::new(rust_i18n::t!("sidebar_resize_hint").into_owned()).build(window, cx))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                if event.click_count == 2 {
                    this.navigation_drag = None;
                    if let Some(app) = this.app.upgrade() {
                        app.update(cx, |app, cx| {
                            if index == 0 { app.state.settings.sidebar_places_height = None; }
                            else { app.state.settings.sidebar_drives_height = None; }
                            app.commit_settings(); cx.notify();
                        });
                    }
                } else { this.navigation_drag = Some((index, f32::from(event.position.y), height)); }
                cx.notify();
            }));
        v_flex().w_full().flex_none().child(div().w_full().flex_none().child(header))
            .when(!collapsed, |section| section.h(px(height * zoom)).child(body).child(handle))
            .into_any_element()
    }

    /// `names`/`active_idx` are passed in by the caller (which holds `App` directly):
    /// reading the `app` entity here would re-enter `App` while it is mid-update.
    pub fn new(
        app: Entity<FldrApp>,
        names: Vec<String>,
        active_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&app, |this: &mut Self, app, cx| {
            let next = sidebar_fingerprint(app.read(cx));
            if this.sidebar_fingerprint != next {
                this.sidebar_fingerprint = next;
                crate::perf::count("sidebar.invalidate.changed");
                cx.notify();
            } else {
                crate::perf::count("sidebar.invalidate.skipped");
            }
        })
        .detach();

        // Discovery workers can finish while App is otherwise idle. Poll their
        // cached snapshots at low frequency; unchanged snapshots never repaint.
        cx.spawn(async move |this, cx| loop {
            smol::Timer::after(std::time::Duration::from_secs(1)).await;
            if this.update(cx, |this, cx| {
                let Some(app) = this.app.upgrade() else { return; };
                let next = sidebar_fingerprint(app.read(cx));
                if next != this.sidebar_fingerprint {
                    this.sidebar_fingerprint = next;
                    cx.notify();
                }
            }).is_err() { break; }
        }).detach();

        let _ = (names, active_idx, window);

        Self {
            app: app.downgrade(),
            focus_handle: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            dropzone_scroll: gpui::ScrollHandle::new(),
            compact_scroll: gpui::ScrollHandle::new(),
            upper_height: 0.0,
            navigation_scroll: Default::default(),
            navigation_natural: [180.0, 100.0],
            fixed_header_height: 64.0,
            navigation_drag: None,
            navigation_visible: [180.0, 100.0],
            navigation_budget: 280.0,
            allocated_height: 0.0,
            // `new` is called while App is leased by its root render, so the
            // initial value is filled by the first observer callback.
            sidebar_fingerprint: 0,
            #[cfg(windows)]
            devices_collapsed: false,
        }
    }
}

/// Hash only state that can alter the sidebar's visual tree or active markers.
///
/// This is deliberately not a revision counter on `App`: App is also updated
/// for pane animation, hover, preview decoding, and other state that should not
/// invalidate the sidebar. The observer can stay broad while the render
/// invalidation remains narrow.
fn sidebar_fingerprint(app: &FldrApp) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let state = &app.state;

    serde_json::to_string(&state.profiles.active().scoped::<fldr_model::places::PlacesFeature>()).unwrap_or_default().hash(&mut hasher);
    serde_json::to_string(&state.profiles.active().scoped::<fldr_model::places::SidebarFeature>()).unwrap_or_default().hash(&mut hasher);
    #[cfg(windows)]
    app.portable_devices().hash(&mut hasher);
    state.settings.sidebar_collapsed.hash(&mut hasher);
    state.settings.places_layout.hash(&mut hasher);
    state.settings.drop_zone_expanded.hash(&mut hasher);
    state.settings.sidebar_places_height.map(f32::to_bits).hash(&mut hasher);
    state.settings.sidebar_drives_height.map(f32::to_bits).hash(&mut hasher);
    app.sidebar_visual_collapsed.hash(&mut hasher);
    state.settings.global_zoom.to_bits().hash(&mut hasher);
    state.settings.disable_animations.hash(&mut hasher);
    state.settings.font_family.hash(&mut hasher);
    app.recycle_bin_full.hash(&mut hasher);
    #[cfg(windows)]
    app.shell_recycle_bin_icon().map(|texture| texture.id).hash(&mut hasher);
    #[cfg(windows)]
    app.grid_thumbnail(&FldrApp::this_pc_icon_key()).map(|texture| texture.id).hash(&mut hasher);
    state.settings.scroll_smoothness.to_bits().hash(&mut hasher);
    state.settings.glass_opacity.to_bits().hash(&mut hasher);
    dropzone_drag_over(app).hash(&mut hasher);
    app.drag_hover_maybe_active().hash(&mut hasher);
    match app.active_drag_hover_drop_command() {
        Some(DragHoverDropCommand::InsertBookmarks(index)) => Some(index),
        _ => None,
    }.hash(&mut hasher);
    state.profiles.active_idx.hash(&mut hasher);

    for profile in &state.profiles.profiles {
        profile.name.hash(&mut hasher);
        profile.theme.hash(&mut hasher);
        for bookmark in &profile.bookmarks {
            bookmark.name.hash(&mut hasher);
            bookmark.path.hash(&mut hasher);
        }
        for section in &profile.sidebar_sections {
            section.kind.label().hash(&mut hasher);
            section.collapsed.hash(&mut hasher);
            section.hidden.hash(&mut hasher);
        }
    }

    state
        .profile_ui
        .fldr_launcher_profiles_open
        .hash(&mut hasher);
    state.profile_ui.confirming_delete_profile.hash(&mut hasher);

    if let Some(tab) = state.active_tab_data() {
        tab.location.hash(&mut hasher);
        tab.preview_enabled.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }

    let dock_visible = !state.profiles.active().scoped::<fldr_model::places::SidebarFeature>().hide_file_dock
        && !state.settings.sidebar_collapsed;
    let dock_items_visible = dock_visible && state.settings.drop_zone_expanded;
    if dock_visible {
        state.sidebar_drop_zone.len().hash(&mut hasher);
    }
    if dock_items_visible {
        for item in &state.sidebar_drop_zone {
            item.path.hash(&mut hasher);
            item.from_self.hash(&mut hasher);
        }
        // Sorting keeps the retained view fingerprint independent of hash iteration order.
        let mut selected: Vec<_> = app.dropzone_selection.selected.iter().collect();
        selected.sort_unstable();
        selected.hash(&mut hasher);
    }

    // Recent folders are capped in the renderer, so hash only the same visible
    // suffix rather than making every historical entry invalidate the panel.
    let recent = app.recent_folders();
    recent.len().hash(&mut hasher);
    for path in recent.iter().rev().take(8) {
        path.hash(&mut hasher);
    }

    // These are sidebar resources, not the entire file-pane thumbnail cache.
    // A delivered sidebar image/tag must invalidate its host even if navigation
    // did not change; unrelated file thumbnails must leave the sidebar cached.
    for tag in state.tag_cache.visible_defs(&state.profiles.active().name) {
        tag.id.hash(&mut hasher);
        tag.name.hash(&mut hasher);
        tag.color.hash(&mut hasher);
        tag.profile.hash(&mut hasher);
    }
    for path in state.profiles.active().bookmarks.iter().map(|b| &b.path)
        .chain(recent.iter().rev().take(8))
        .chain(dock_items_visible.then_some(state.sidebar_drop_zone.as_slice()).into_iter().flatten().map(|item| &item.path)) {
        app.grid_thumbnail(path).map(|image| image.id).hash(&mut hasher);
    }
    for path in [dirs::home_dir(), dirs::desktop_dir(), dirs::document_dir(), dirs::download_dir(), dirs::picture_dir(), dirs::audio_dir(), dirs::video_dir()].into_iter().flatten() {
        app.grid_thumbnail(&path).map(|image| image.id).hash(&mut hasher);
    }
    #[cfg(windows)]
    for place in &app.discovered_places {
        place.label.hash(&mut hasher);
        place.icon.hash(&mut hasher);
        if let fldr_model::places::PlaceTarget::Folder(path) = &place.target {
            path.hash(&mut hasher);
            let icon = app.grid_thumbnail(path);
            icon.map(|image| image.id).hash(&mut hasher);
        }
    }
    for drive in fldr_core::fs::mounts::list_drives() {
        drive.mount_point.hash(&mut hasher);
        drive.label.hash(&mut hasher);
        drive.total_bytes.hash(&mut hasher);
        drive.available_bytes.hash(&mut hasher);
        drive.is_network.hash(&mut hasher);
        app.grid_thumbnail(&drive.mount_point).map(|image| image.id).hash(&mut hasher);
    }
    for profile in app.network_profiles() {
        profile.id.hash(&mut hasher);
        profile.name.hash(&mut hasher);
        profile.protocol.label().hash(&mut hasher);
        app.net.connected(&profile.id).hash(&mut hasher);
    }
    #[cfg(feature = "provider-host")]
    for remote in &state.cloud.remotes {
        use fldr_model::cloud_model::RemoteStatus;
        remote.id.hash(&mut hasher);
        remote.name.hash(&mut hasher);
        #[cfg(feature = "provider-host")]
        state.cloud.connected_ftp.contains(&remote.id).hash(&mut hasher);
        std::mem::discriminant(&remote.status).hash(&mut hasher);
        match &remote.status {
            RemoteStatus::Mounted(path) => path.hash(&mut hasher),
            RemoteStatus::BrowseFallback(message) | RemoteStatus::Error(message) => message.hash(&mut hasher),
            _ => {}
        }
    }

    // Cloud is extension-driven rather than AppState-driven, but its presence
    // changes whether the Network section is emitted.
    app.ext_registry
        .has_sidebar_section("cloud")
        .hash(&mut hasher);

    #[cfg(target_os = "linux")]
    {
        for dev in fldr_core::fs::udisks::list_removable() {
            dev.dev.hash(&mut hasher);
            dev.label.hash(&mut hasher);
            dev.mount_point.hash(&mut hasher);
        }
    }

    hasher.finish()
}

fn profile_menu_panel(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    cx: &mut Context<PopoverState>,
    framed: bool,
    keep_profiles_open_on_hover: bool,
) -> gpui::AnyElement {
    let Some(app_entity) = app.upgrade() else {
        return div().into_any_element();
    };

    let (profiles, active_idx, confirming_delete) = {
        let app = app_entity.read(cx);
        (
            app.state
                .profiles
                .profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect::<Vec<_>>(),
            app.state.profiles.active_idx,
            app.state.profile_ui.confirming_delete_profile,
        )
    };

    let fg = cx.theme().popover_foreground;
    let muted = cx.theme().muted_foreground;
    let border = cx.theme().border;
    let accent = cx.theme().accent;
    let accent_fg = cx.theme().accent_foreground;
    let hover = control_hover(fg);
    let action_hover = fg.opacity(0.12);
    let danger = hsla(0., 0.72, 0.52, 1.0);

    let menu_app = app.clone();
    let mut menu = v_flex()
        .w(crate::ui::rem_px(PROFILE_MENU_WIDTH))
        .flex_none()
        .p(crate::ui::rem_px(4.))
        .gap(crate::ui::rem_px(2.))
        .text_sm()
        .text_color(fg)
        .when(framed, |s| s.popover_style(cx))
        .when(!framed, |s| s.rounded(px(7.)))
        .occlude();
    if keep_profiles_open_on_hover {
        menu = menu.on_mouse_move(move |_ev, _window, cx| {
            if let Some(app) = menu_app.upgrade() {
                app.update(cx, |this, cx| {
                    if !this.state.profile_ui.fldr_launcher_profiles_open {
                        this.state.profile_ui.fldr_launcher_profiles_open = true;
                        cx.notify();
                    }
                });
            }
        });
    }

    let colors = MenuColors {
        fg,
        muted,
        accent,
        accent_fg,
        hover,
        action_hover,
        danger,
    };

    for (index, name) in profiles.into_iter().enumerate() {
        menu = menu.child(profile_menu_profile_row(
            app.clone(),
            popover.clone(),
            index,
            name,
            index == active_idx,
            confirming_delete == Some(index),
            colors,
        ));
    }

    menu.child(
        div()
            .h(px(1.))
            .w_full()
            .mx(crate::ui::rem_px(8.))
            .my(crate::ui::rem_px(4.))
            .bg(border),
    )
    .child(profile_menu_new_row(app, popover, fg, muted, hover))
    .with_animation(
        SharedString::from("sidebar-profile-menu-appear"),
        crate::ui::motion::animation(crate::ui::motion::DROPDOWN_MS),
        |this, t| this.opacity(t).paint_offset(point(px(-8.0 * (1.0 - t)), px(0.0))),
    )
    .into_any_element()
}

fn profile_menu_profile_row(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    index: usize,
    name: String,
    active: bool,
    confirming: bool,
    colors: MenuColors,
) -> gpui::AnyElement {
    let MenuColors {
        fg,
        muted,
        accent,
        accent_fg,
        hover,
        ..
    } = colors;
    let row_group = SharedString::from(format!("profile-menu-row-{index}"));
    let row_text = if active { accent_fg } else { fg };
    let row_icon = if active { accent_fg } else { muted };
    let actions = [
        (
            "rename",
            FldrIcon::PencilSimple,
            rust_i18n::t!("sidebar_profile_rename").to_string(),
        ),
        (
            "duplicate",
            FldrIcon::Copy,
            rust_i18n::t!("sidebar_profile_duplicate").to_string(),
        ),
        (
            "delete",
            FldrIcon::Trash,
            if confirming {
                rust_i18n::t!("sidebar_profile_confirm_delete").to_string()
            } else {
                rust_i18n::t!("sidebar_profile_delete").to_string()
            },
        ),
    ];
    let buttons = actions
        .into_iter()
        .map(|(id, glyph, tooltip)| {
            profile_menu_action_button(
                app.clone(),
                popover.clone(),
                row_group.clone(),
                index,
                id,
                glyph,
                tooltip,
                confirming,
                row_icon,
                colors,
            )
        })
        .collect::<Vec<_>>();

    let row_app = app.clone();
    let row_popover = popover.clone();
    h_flex()
        .id(SharedString::from(format!("profile-menu-row-{index}")))
        .group(row_group)
        .w_full()
        .h(crate::ui::rem_px(30.))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(row_text)
        .when(active, |s| {
            s.bg(accent).font_weight(gpui::FontWeight::MEDIUM)
        })
        .when(!active, |s| s.hover(move |h| h.bg(hover)))
        .child(RowInk::new(name, RowIcon::None, row_text, false).into_element())
        .children(buttons)
        .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
            cx.stop_propagation();
            if let Some(app) = row_app.upgrade() {
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::SwitchProfile(index)]);
                    this.state.profile_ui.confirming_delete_profile = None;
                    cx.notify();
                });
            }
            row_popover.update(cx, |state, cx| state.dismiss(window, cx));
        })
        .into_any_element()
}

fn profile_menu_action_button(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    row_group: SharedString,
    index: usize,
    id: &'static str,
    glyph: FldrIcon,
    tooltip: String,
    confirming: bool,
    icon_color: Hsla,
    colors: MenuColors,
) -> gpui::AnyElement {
    let MenuColors {
        action_hover,
        danger,
        ..
    } = colors;
    let is_delete = id == "delete";
    let is_rename = id == "rename";
    let is_duplicate = id == "duplicate";
    div()
        .id(SharedString::from(format!("profile-menu-row-{index}-{id}")))
        .size(crate::ui::rem_px(22.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .cursor_pointer()
        // Opacity, not `invisible()`: gpui registers no mouse listeners on
        // hidden elements, so a click landing before the hover repaint fell
        // through to the row and switched profile instead of deleting.
        .when(!confirming, |s| {
            s.opacity(0.0)
                .group_hover(row_group.clone(), |s| s.opacity(1.0))
        })
        .when(confirming && !is_delete, |s| s.invisible())
        .when(confirming && is_delete, |s| {
            s.bg(danger.opacity(0.14)).text_color(danger)
        })
        .hover(move |h| h.bg(action_hover))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(icon(
            glyph,
            13.0,
            if confirming && is_delete {
                danger
            } else {
                icon_color
            },
        ))
        .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
            cx.stop_propagation();
            let Some(app) = app.upgrade() else {
                return;
            };
            app.update(cx, |this, cx| {
                if is_rename {
                    this.process_actions(vec![Action::OpenRenameProfileAt(index)]);
                } else if is_duplicate {
                    this.process_actions(vec![Action::DuplicateProfile(index)]);
                } else if confirming {
                    // Rendered in confirm mode: the live flag may already have been
                    // cleared by the popover's mouse-down-out, so trust the render.
                    this.process_actions(vec![Action::DeleteProfile(index)]);
                } else {
                    this.state.profile_ui.confirming_delete_profile = Some(index);
                }
                cx.notify();
            });
            if is_rename || is_duplicate || (is_delete && confirming) {
                popover.update(cx, |state, cx| state.dismiss(window, cx));
            } else if is_delete {
                // The profiles flyout sits outside the launcher popover's bounds,
                // so its mouse-down-out (capture phase) has already closed the
                // launcher and cleared the confirm state. Re-open it in confirm
                // mode so the second click can actually delete.
                popover.update(cx, |state, cx| state.show(window, cx));
                app.update(cx, |this, cx| {
                    this.state.profile_ui.confirming_delete_profile = Some(index);
                    this.state.profile_ui.fldr_launcher_profiles_open = true;
                    cx.notify();
                });
            }
        })
        .into_any_element()
}

fn profile_menu_new_row(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    fg: Hsla,
    muted: Hsla,
    hover: Hsla,
) -> gpui::AnyElement {
    h_flex()
        .id("profile-menu-new")
        .w_full()
        .h(crate::ui::rem_px(30.))
        .px_2()
        .gap_2()
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(fg)
        .hover(move |h| h.bg(hover))
        .child(
            div()
                .w(crate::ui::rem_px(16.))
                .h(crate::ui::rem_px(16.))
                .flex_none()
                .child(icon(FldrIcon::Plus, 14.0, muted)),
        )
        .child(
            div()
                .flex_1()
                .truncate()
                .child(rust_i18n::t!("sidebar_profile_new").to_string()),
        )
        .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
            cx.stop_propagation();
            if let Some(app) = app.upgrade() {
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::CreateProfile(String::new())]);
                    cx.notify();
                });
            }
            popover.update(cx, |state, cx| state.dismiss(window, cx));
        })
        .into_any_element()
}

fn fldr_launcher_content(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    _window: &mut Window,
    cx: &mut Context<PopoverState>,
) -> gpui::AnyElement {
    let Some(app_entity) = app.upgrade() else {
        return div().into_any_element();
    };

    let (profiles_open, sidebar_collapsed, profiles_anchor) = {
        let app = app_entity.read(cx);
        (
            app.state.profile_ui.fldr_launcher_profiles_open,
            app.state.settings.sidebar_collapsed,
            app.fldr_launcher_profiles_anchor,
        )
    };
    let fg = cx.theme().popover_foreground;
    let muted = cx.theme().muted_foreground;
    let accent = cx.theme().accent;
    let accent_fg = cx.theme().accent_foreground;
    let hover = control_hover(fg);
    let colors = MenuColors {
        fg,
        muted,
        accent,
        accent_fg,
        hover,
        action_hover: hover,
        danger: hover,
    };

    let menu = v_flex()
        .id("fldr-launcher-menu")
        .w(crate::ui::rem_px(FLDR_LAUNCHER_MENU_WIDTH))
        .p(crate::ui::rem_px(4.))
        .popover_style(cx)
        .text_sm()
        .text_color(fg)
        .occlude()
        .gap(crate::ui::rem_px(2.))
        .on_prepaint_child({
            let anchor_app = app.clone();
            move |bounds, _window, cx| {
                if let Some(app) = anchor_app.upgrade() {
                    app.update(cx, |this, _cx| {
                        this.fldr_launcher_profiles_anchor =
                            point(bounds.size.width + px(6.), px(0.));
                    });
                }
            }
        })
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-profiles",
            FldrIcon::UserSwitch,
            rust_i18n::t!("fldr_menu_profiles").to_string(),
            Some(rust_i18n::t!("fldr_menu_profiles_hint").to_string()),
            profiles_open,
            true,
            None,
            None,
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-toggle-sidebar",
            FldrIcon::SidebarSimple,
            if sidebar_collapsed {
                rust_i18n::t!("sidebar_expand").to_string()
            } else {
                rust_i18n::t!("sidebar_collapse").to_string()
            },
            None,
            false,
            false,
            Some(Action::ToggleSidebarCollapsed),
            app_entity
                .read(cx)
                .command_shortcut_keystroke("view.sidebar-collapse"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-settings",
            FldrIcon::Gear,
            rust_i18n::t!("settings_title").to_string(),
            None,
            false,
            false,
            Some(Action::OpenSettings),
            app_entity
                .read(cx)
                .command_shortcut_keystroke("sys.settings"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-goto",
            FldrIcon::Search,
            rust_i18n::t!("cmd_nav_goto_title").to_string(),
            None,
            false,
            false,
            Some(Action::OpenGotoBar),
            app_entity.read(cx).command_shortcut_keystroke("nav.goto"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-palette",
            FldrIcon::Lightning,
            rust_i18n::t!("fldr_menu_command_palette").to_string(),
            None,
            false,
            false,
            Some(Action::OpenPalette),
            app_entity
                .read(cx)
                .command_shortcut_keystroke("sys.palette"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-extensions",
            FldrIcon::PuzzlePiece,
            rust_i18n::t!("ext_manager_title").to_string(),
            None,
            false,
            false,
            Some(Action::OpenExtManager),
            app_entity
                .read(cx)
                .command_shortcut_keystroke("ext.manager"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-toggle-preview",
            if crate::ui::inspector::LEGACY_CONTENT { FldrIcon::Eye } else { FldrIcon::Info },
            rust_i18n::t!(if crate::ui::inspector::LEGACY_CONTENT { "cmd_view_inspector_title" } else { "settings_inspector" }).to_string(),
            None,
            false,
            false,
            Some(Action::ToggleInspector),
            app_entity
                .read(cx)
                .command_shortcut_keystroke("view.inspector"),
            colors,
        ))
        .child(fldr_launcher_row(
            app.clone(),
            popover.clone(),
            "fldr-launcher-about",
            FldrIcon::House,
            rust_i18n::t!("settings_about").to_string(),
            None,
            false,
            false,
            Some(Action::OpenSettingsAbout),
            None,
            colors,
        ));

    // The Popover itself provides the shared dropdown reveal.

    div()
        .relative()
        .w(crate::ui::rem_px(FLDR_LAUNCHER_MENU_WIDTH))
        .child(menu)
        .when(profiles_open && profiles_anchor.x > px(0.), |s| {
            let submenu = profile_menu_panel(app, popover, cx, true, true);
            s.child(
                div()
                    .absolute()
                    .top_0()
                    .left(profiles_anchor.x)
                    .child(submenu),
            )
        })
        .into_any_element()
}

fn fldr_launcher_row(
    app: WeakEntity<FldrApp>,
    popover: Entity<PopoverState>,
    id: &'static str,
    glyph: FldrIcon,
    label: String,
    detail: Option<String>,
    selected: bool,
    opens_profiles: bool,
    action: Option<Action>,
    shortcut: Option<gpui::Keystroke>,
    colors: MenuColors,
) -> gpui::AnyElement {
    let MenuColors {
        fg,
        muted,
        accent,
        accent_fg,
        hover,
        ..
    } = colors;
    let row_icon = if selected { accent_fg } else { muted };
    let row_text = if selected { accent_fg } else { fg };
    let has_detail = detail.as_ref().is_some_and(|detail| !detail.is_empty());
    let label_col = RowInk::new(label, RowIcon::Theme(glyph, row_icon), row_text, false)
        .detail(detail.unwrap_or_default(), if selected { accent_fg.opacity(0.72) } else { muted }, true).into_element();

    let hover_app = app.clone();
    let click_app = app.clone();
    let row = h_flex()
        .id(id)
        .w_full()
        .min_h(crate::ui::rem_px(34.))
        .h(crate::ui::rem_px(if has_detail { 48.0 } else { 34.0 }))
        .px_2()
        .py(crate::ui::rem_px(5.))
        .gap_2()
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(row_text)
        .when(selected, |s| {
            s.bg(accent).font_weight(gpui::FontWeight::MEDIUM)
        })
        .when(!selected, |s| s.hover(move |h| h.bg(hover)))
        .child(label_col)
        .when_some(shortcut, |s, shortcut| s.child(Kbd::new(shortcut)))
        .when(opens_profiles, |s| {
            s.child(icon(
                FldrIcon::CaretRight,
                12.0,
                if selected {
                    accent_fg.opacity(0.78)
                } else {
                    muted.opacity(0.72)
                },
            ))
        })
        .on_mouse_move(move |_ev, _window, cx| {
            if let Some(app) = hover_app.upgrade() {
                app.update(cx, |this, cx| {
                    if this.state.profile_ui.fldr_launcher_profiles_open != opens_profiles {
                        this.state.profile_ui.fldr_launcher_profiles_open = opens_profiles;
                        this.state.profile_ui.confirming_delete_profile = None;
                        cx.notify();
                    }
                });
            }
        });

    if let Some(action) = action {
        row.on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
            cx.stop_propagation();
            if let Some(app) = click_app.upgrade() {
                app.update(cx, |this, cx| {
                    this.process_actions(vec![action.clone()]);
                    this.flush_dirty_panes(cx);
                });
            }
            popover.update(cx, |state, cx| state.dismiss(window, cx));
        })
        .into_any_element()
    } else {
        row.into_any_element()
    }
}

#[derive(IntoElement)]
struct FldrLauncherTrigger {
    app: WeakEntity<FldrApp>,
    profile_name: String,
    selected: bool,
    collapsed: bool,
    fg: Hsla,
    muted: Hsla,
    bg: Hsla,
    hover: Hsla,
    active: Hsla,
}

impl Selectable for FldrLauncherTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl RenderOnce for FldrLauncherTrigger {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let fill = if self.selected { self.active } else { self.bg };
        let rename_app = self.app.clone();
        h_flex()
            .id("sidebar-fldr-trigger")
            .w_full()
            .h(crate::ui::rem_px(34.))
            .px(crate::ui::rem_px(6.))
            .gap(crate::ui::rem_px(6.))
            .items_center()
            .justify_center()
            .rounded(px(9.))
            .bg(fill)
            .hover(move |s| s.bg(self.hover))
            .text_color(self.fg)
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &MouseDownEvent, _window, cx| {
                    if ev.click_count < 2 {
                        return;
                    }
                    cx.stop_propagation();
                    if let Some(app) = rename_app.upgrade() {
                        app.update(cx, |this, cx| {
                            this.process_actions(vec![Action::OpenRenameProfile]);
                            cx.notify();
                        });
                    }
                },
            )
            .when(self.collapsed, |s| {
                s.child(
                    div()
                        .size(crate::ui::rem_px(24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(themed_fldr_logo(22.0, cx.theme().mode.is_dark())),
                )
            })
            .when(!self.collapsed, |s| {
                let initial = self
                    .profile_name
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .map_or_else(|| "A".to_string(), |c| c.to_uppercase().collect());
                s.justify_start()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(
                        div()
                            .size(crate::ui::rem_px(22.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(cx.theme().primary)
                            .text_color(cx.theme().primary_foreground)
                            .text_xs()
                            .font_weight(gpui::FontWeight::EXTRA_BOLD)
                            .child(initial),
                    )
                    .child(RowInk::new(self.profile_name, RowIcon::None, self.fg, false).into_element())
                    .child(icon(FldrIcon::CaretDown, 11.0, self.muted.opacity(0.78)))
            })
    }
}

impl EventEmitter<PanelEvent> for SidebarPanel {}

impl Focusable for SidebarPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for SidebarPanel {
    fn panel_name(&self) -> &'static str {
        "Sidebar"
    }

    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SharedString::from(rust_i18n::t!("sidebar_places"))
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    /// Hide the dock tab/title bar: the sidebar already shows its own section
    /// headers ("Lugares", "Marcadores", …), so the dock title would be a redundant
    /// duplicate. The hosting TabPanel still provides the rounded glass card.
    fn show_title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for SidebarPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::perf::count("render.sidebar");
        let Some(app) = self.app.upgrade() else {
            return div().into_any_element();
        };
        // Replace geometry only when this retained view rebuilds. App renders
        // alone must preserve the dropzone's occlusion and selection rectangles.
        app.update(cx, |this, _| {
            this.dropzone_rects.clear();
            this.pending_drag_hover_targets.retain(|target| !matches!(target.id, DragHoverId::Sidebar(_)));
        });
        let (fg, muted, accent, sidebar_accent, sidebar_accent_fg) = {
            let t = cx.theme();
            (t.foreground, t.muted_foreground, t.accent, t.sidebar_accent, t.sidebar_accent_foreground)
        };
        let active_theme = app.read(cx).state.profiles.active().theme.clone();
        let (smooth_ease, smooth_boost) =
            crate::app::scroll_smooth_params(app.read(cx).state.settings.scroll_smoothness);
        self.scroll.set_smooth(smooth_ease, smooth_boost);
        let windows_theme = is_windows_theme(&active_theme);
        let is_glass = active_theme.ends_with(" Glass");
        let muted = if is_glass { crate::ui::glass::secondary_ink(cx.theme()) } else { muted };
        let hover = control_hover(fg);
        // Active rows follow the theme's sidebar accent pair, so a neutral
        // highlight (e.g. Atlas Ember) is possible next to a colored accent.
        let active_bg = sidebar_accent;
        let style = SidebarStyle {
            hover,
            active_bg,
            active_fg: sidebar_accent_fg,
            accent,
            fg,
            muted,
            windows_theme,
        };
        // The focused pane's current location — used to mark matching place/virtual row active.
        let current_location = app
            .read(cx)
            .state
            .active_tab_data()
            .map(|t| t.location.clone());
        let current_path = current_location
            .as_ref()
            .and_then(|l| l.fs_dir().map(|p| p.to_path_buf()));

        let (active_profile_name, sidebar_collapsed) = {
            let app_ref = app.read(cx);
            (
                app_ref.state.profiles.active().name.clone(),
                // The visual layout, not the setting: it flips mid-animation.
                app_ref.sidebar_visual_collapsed,
            )
        };

        // Production sidebar composes direct RowInk with native gesture/focus
        // wrappers. The old monolithic prototype is not a selectable route.
        let launcher_bg = hsla(0., 0., 1., 0.0);
        let fldr_launcher_popover = Popover::new("sidebar-fldr-launcher")
            .appearance(false)
            .anchor(Anchor::TopLeft)
            // Open below the trigger so the profile name stays visible.
            .mt(crate::ui::rem_px(34.))
            .trigger(FldrLauncherTrigger {
                app: app.downgrade(),
                profile_name: active_profile_name.clone(),
                selected: false,
                collapsed: sidebar_collapsed,
                fg,
                muted,
                bg: launcher_bg,
                hover,
                active: fg.opacity(0.12),
            })
            .content({
                let app = app.downgrade();
                move |_popover, window, cx| {
                    fldr_launcher_content(app.clone(), cx.entity(), window, cx)
                }
            })
            .on_open_change({
                let app = app.downgrade();
                move |_open, _window, cx| {
                    if let Some(app) = app.upgrade() {
                        app.update(cx, |this, cx| {
                            this.state.profile_ui.confirming_delete_profile = None;
                            this.state.profile_ui.fldr_launcher_profiles_open = false;
                            cx.notify();
                        });
                    }
                }
            });
        let collapse_button = {
            let app = app.clone();
            let label = if sidebar_collapsed {
                rust_i18n::t!("sidebar_expand").to_string()
            } else {
                rust_i18n::t!("sidebar_collapse").to_string()
            };
            div()
                .id("sidebar-collapse-toggle")
                .block_mouse_except_scroll()
                .size(crate::ui::rem_px(26.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(hsla(0., 0., 1., 0.0))
                .hover(move |s| s.bg(hover).text_color(fg))
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .child(icon(FldrIcon::SidebarSimple, 16.0, muted))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    app.update(cx, |this, cx| {
                        this.process_actions(vec![Action::ToggleSidebarCollapsed]);
                        cx.notify();
                    });
                })
        };
        // macOS-style pill groups for the header's quick actions.
        let capsule = move |children: Vec<gpui::AnyElement>| {
            h_flex()
                .flex_none()
                .h(crate::ui::rem_px(30.))
                .p(px(2.))
                .gap(px(1.))
                .items_center()
                .rounded_full()
                .bg(fg.opacity(0.06))
                .border_1()
                .border_color(fg.opacity(0.08))
                .children(children)
        };
        let capsule_button = |id: &'static str,
                              glyph: FldrIcon,
                              label_key: &'static str,
                              command_id: &'static str,
                              action: Action| {
            let shortcut = app
                .read(cx)
                .command_shortcut_keystroke(command_id)
                .map(|key| gpui_component::kbd::Kbd::format(&key));
            let label = match shortcut {
                Some(key) => format!("{}  {key}", rust_i18n::t!(label_key)),
                None => rust_i18n::t!(label_key).to_string(),
            };
            let app = app.clone();
            div()
                .id(id)
                .block_mouse_except_scroll()
                .size(crate::ui::rem_px(26.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .hover(move |s| s.bg(hover))
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                .child(icon(glyph, 14.0, muted))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    let action = action.clone();
                    app.update(cx, |this, cx| {
                        this.process_actions(vec![action]);
                        cx.notify();
                    });
                })
                .into_any_element()
        };
        let fldr_header = if sidebar_collapsed {
            v_flex()
                .w_full()
                .pb(crate::ui::rem_px(8.))
                .gap(crate::ui::rem_px(4.))
                .items_center()
                .justify_center()
                .child(
                    div()
                        .block_mouse_except_scroll()
                        .child(fldr_launcher_popover),
                )
                .child(capsule(vec![collapse_button.into_any_element()]))
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .pb(crate::ui::rem_px(8.))
                .gap(crate::ui::rem_px(5.))
                // `min_w(0)` overrides flexbox's default `min-width: auto`, which
                // otherwise refuses to shrink this item below the trigger's natural
                // content width — without it, a long profile name grows the whole
                // row past the sidebar and gets hard-clipped upstream instead of
                // eliding via the trigger's own `.truncate()`.
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .block_mouse_except_scroll()
                        .child(fldr_launcher_popover),
                )
                .child(capsule(vec![
                    capsule_button("sidebar-open-goto", FldrIcon::Search, "cmd_nav_goto_title", "nav.goto", Action::OpenGotoBar),
                    capsule_button("sidebar-open-palette", FldrIcon::Command, "fldr_menu_command_palette", "sys.palette", Action::OpenPalette),
                ]))
                .child(capsule(vec![collapse_button.into_any_element()]))
                .into_any_element()
        };
        let customize_app = app.clone();
        let fldr_header = div().id("sidebar-customization").w_full().text_sm().child(fldr_header)
            .context_menu(move |menu, _, cx| crate::ui::sidebar_network::customization_menu(menu, &customize_app, cx));
        let sidebar_app = app.clone();
        let mut col = v_flex()
            .track_focus(&self.focus_handle)
            .capture_any_mouse_down(move |_, _, cx| {
                sidebar_app.update(cx, |app, _| app.delete_owner = fldr_model::places::DeleteOwner::SidebarReference);
            })
            .size_full()
            .p_2()
            .gap(crate::ui::rem_px(if windows_theme { 3.0 } else { 4.0 }))
            .text_color(fg)
            .text_sm()
            .on_action(
                cx.listener(|this, action: &SidebarToggleSection, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let index = action.index;
                        app.update(cx, |app, cx| {
                            app.process_actions(vec![Action::ToggleSidebarSection(index)]);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &SidebarHideSection, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let index = action.index;
                        app.update(cx, |app, cx| {
                            app.process_actions(vec![Action::SetSidebarSectionHidden {
                                index,
                                hidden: true,
                            }]);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &SidebarMoveSectionUp, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let index = action.index;
                        app.update(cx, |app, cx| {
                            app.process_actions(vec![Action::MoveSidebarSectionUp(index)]);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, action: &SidebarMoveSectionDown, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let index = action.index;
                        app.update(cx, |app, cx| {
                            app.process_actions(vec![Action::MoveSidebarSectionDown(index)]);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &SidebarResetSections, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::ResetSidebarSections]);
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &SidebarNewGlobalTag, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::OpenCreateTagOverlay { global: true }]);
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &SidebarNewProfileTag, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::OpenCreateTagOverlay { global: false }]);
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, action: &SidebarDeleteTag, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    let tag = action.tag;
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::DeleteTag(tag)]);
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, action: &SidebarRenameTag, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    let tag = action.tag;
                    let name = action.name.clone();
                    let color = action.color;
                    let global = action.global;
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::OpenRenameTagOverlay {
                            tag,
                            name,
                            color,
                            global,
                        }]);
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, action: &SidebarRemoveBookmark, _window, cx| {
                if let Some(app) = this.app.upgrade() {
                    let index = action.index;
                    app.update(cx, |app, cx| {
                        app.process_actions(vec![Action::RemoveBookmark(index)]);
                        cx.notify();
                    });
                }
            }))
            .on_action(
                cx.listener(|this, action: &OpenSpaceLensForPath, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let path = action.path.clone();
                        app.update(cx, |app, cx| {
                            app.open_disk_cleanup(path, cx);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|_this, action: &OpenPropertiesForPath, _window, _cx| {
                    let path = action.path.clone();
                    #[cfg(windows)]
                    crate::ui::shell_context_menu::show_properties(&path);
                    #[cfg(not(windows))]
                    if let Some(app) = _this.app.upgrade() {
                        app.update(_cx, |app, cx| {
                            app.open_properties(vec![path]);
                            cx.notify();
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|_this, _: &OpenThisPcProperties, _window, _cx| {
                    crate::ui::shell_context_menu::show_this_pc_properties();
                }),
            );
        #[cfg(feature = "provider-host")]
        {
            col = col.on_action(
                cx.listener(|this, action: &RemoveCloudRemote, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let id = action.id.clone();
                        app.update(cx, |app, cx| {
                            app.handle_cloud_action(crate::app::cloud::CloudAction::RemoveRemote(
                                id,
                            ));
                            cx.notify();
                        });
                    }
                }),
            );
            col = col.on_action(cx.listener(
                |this, action: &StartRenameCloudRemote, _window, cx| {
                    if let Some(app) = this.app.upgrade() {
                        let id = action.id.clone();
                        app.update(cx, |app, cx| {
                            app.handle_cloud_action(
                                crate::app::cloud::CloudAction::StartRenameRemote(id),
                            );
                            cx.notify();
                        });
                    }
                },
            ));
            #[cfg(windows)]
            {
                col = col.on_action(cx.listener(
                    |this, action: &InstallWinFspForRemote, _window, cx| {
                        if let Some(app) = this.app.upgrade() {
                            let id = action.id.clone();
                            app.update(cx, |app, _cx| {
                                let _ =
                                    app.cloud_tx
                                        .send(fldr_core::cloud::CloudCmd::InstallWinFsp {
                                            retry_id: Some(id),
                                        });
                            });
                        }
                    },
                ));
            }
        }
        app.update(cx, |this, _| this.sidebar_recent_scroll_region = None);
        if sidebar_collapsed {
            col = render_collapsed_sections(
                col.child(fldr_header),
                &app,
                style,
                current_path.as_deref(),
                current_location.as_ref(),
                cx,
            );
            return div()
                .id("sidebar-scroll")
                .size_full()
                .relative()
                .on_prepaint_child(sidebar_scroll_recorder(app.clone(), self.scroll.clone()))
                .child(
                    col.id("sidebar-scroll-content")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll),
                )
                .into_any_element();
        }
        let sections = crate::ui::sidebar_network::sections(app.read(cx));
        let section_count = app.read(cx).state.profiles.active().sidebar_sections.len();
        let zoom = f32::from(_window.rem_size()) / crate::ui::BASE_PX;
        let available = if self.allocated_height > 0.0 { self.allocated_height / zoom }
            else { f32::from(_window.viewport_size().height) / zoom };
        let show_dock = !app.read(cx).state.profiles.active().scoped::<fldr_model::places::SidebarFeature>().hide_file_dock;
        let expanded = app.read(cx).state.settings.drop_zone_expanded;
        if !show_dock || !expanded {
            app.update(cx, |this, _| {
                this.clear_dropzone_item_interaction();
                if !show_dock {
                    this.dropzone_bounds = None;
                }
            });
        }
        let settings = &app.read(cx).state.settings;
        let shelf = if show_dock {
            crate::ui::sidebar_layout::sidebar_layout(app.read(cx).state.sidebar_drop_zone.len(),
                settings.drop_zone_expanded, available, self.fixed_header_height + 104.0).shelf_height
        } else { 0.0 };
        let shelf_margin = if show_dock && expanded { 12.0 } else { 0.0 };
        self.navigation_budget = available - self.fixed_header_height - 24.0 - shelf - 64.0 - shelf_margin;
        let heights = crate::ui::sidebar_layout::navigation_heights(self.navigation_natural,
            [settings.sidebar_places_height, settings.sidebar_drives_height], self.navigation_budget);
        self.navigation_visible = heights;
        let panel = cx.entity();
        let fixed = v_flex().w_full().h_auto().flex_none().child(fldr_header).on_prepaint_child(move |bounds, _, cx| {
            panel.update(cx, |this, cx| {
                let height = f32::from(bounds.size.height) / zoom;
                if (this.fixed_header_height - height).abs() > 0.5 { this.fixed_header_height = height; cx.notify(); }
            });
        });
        let mut navigation = v_flex().w_full().h_auto().flex_none().p_2().gap(crate::ui::rem_px(3.)).child(fixed);
        let mut middle = v_flex().w_full().h_auto().flex_none();
        let mut rendered_sections = false;
        // Drives finish the fixed navigation stack. Keep transient devices first
        // in the scrollable area, without creating a saved profile section.
        #[cfg(windows)]
        if !app.read(cx).portable_devices().is_empty() {
            rendered_sections = true;
            let open = !self.devices_collapsed;
            let header = sidebar_disclosure_header(
                "sidebar-devices".into(), "sidebar-chevron-devices".into(),
                "Devices", open, muted, hover,
            ).on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.devices_collapsed = !this.devices_collapsed;
                cx.notify();
            }));
            let body = div().w_full().flex().flex_col().gap_1()
                .children(portable_rows(&app, style, current_location.as_ref(), false, cx));
            middle = middle.child(v_flex().w_full().h_auto().flex_none().child(header)
                .child(crate::ui::reveal::DisclosureBody::new("sidebar-devices-body", open, body)));
        }
        for (idx, section) in sections {
            if section.hidden { continue; }
            if section.kind == SectionKind::Linux { continue; }
            rendered_sections = true;
            let header = section_header(idx, section_count, &section, &app, muted, hover, cx);
            let body = render_section_body(div().w_full().flex().flex_col().gap_1(),
                &section.kind, &app, style, current_path.as_deref(), current_location.as_ref(), cx);
            if matches!(section.kind, SectionKind::Places | SectionKind::Drives) {
                let index = usize::from(section.kind == SectionKind::Drives);
                navigation = navigation.child(self.navigation_section(index, header.into_any_element(), body.into_any_element(),
                    heights[index], section.collapsed, zoom, style, cx));
            } else {
                let section_view = v_flex().w_full().h_auto().flex_none().child(header)
                    .child(crate::ui::reveal::DisclosureBody::new(
                        SharedString::from(format!("sidebar-disclosure-{}-{:?}", active_profile_name, section.kind)),
                        !section.collapsed, body));
                middle = middle.child(section_view);
            }
        }
        if !rendered_sections {
            navigation = navigation.child(div().px_2().py_2().text_xs().text_color(muted)
                .child(rust_i18n::t!("sidebar_all_sections_hidden")));
        }
        let sidebar = cx.entity();
        let upper = navigation.id("sidebar-fixed-navigation").flex_none().w_full().h_auto()
            .on_prepaint_child(move |bounds, _, cx| {
                sidebar.update(cx, |this, cx| {
                    let height = f32::from(bounds.size.height);
                    if (this.upper_height - height).abs() > 0.5 {
                        this.upper_height = height;
                        cx.notify();
                    }
                });
            });
        let zoom = f32::from(_window.rem_size()) / crate::ui::BASE_PX;
        let available = if self.allocated_height > 0.0 { self.allocated_height }
            else { f32::from(_window.viewport_size().height) };
        let layout = crate::ui::sidebar_layout::sidebar_layout(app.read(cx).state.sidebar_drop_zone.len(),
            expanded, available / zoom, self.upper_height / zoom);
        let events = cx.entity();
        let resize_events = gpui::canvas(|_, _, _| {}, move |_, _, window, _| {
            let panel = events.clone();
            window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                if phase != gpui::DispatchPhase::Bubble { return; }
                panel.update(cx, |this, cx| {
                    let Some((index, start, height)) = this.navigation_drag else { return; };
                    if event.pressed_button != Some(MouseButton::Left) {
                        this.finish_navigation_resize(cx); return;
                    }
                    if let Some(app) = this.app.upgrade() {
                        app.update(cx, |app, cx| {
                            let maximum = (this.navigation_budget - this.navigation_visible[1 - index]).max(52.);
                            let value = Some((height + (f32::from(event.position.y) - start) / zoom).clamp(52., maximum));
                            if index == 0 { app.state.settings.sidebar_places_height = value; }
                            else { app.state.settings.sidebar_drives_height = value; }
                            cx.notify();
                        });
                    }
                    cx.notify();
                });
            });
            let panel = events.clone();
            window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                if phase == gpui::DispatchPhase::Bubble { panel.update(cx, |this, cx| this.finish_navigation_resize(cx)); }
            });
        }).absolute().inset_0();
        let sidebar = cx.entity();
        // A/C are siblings of the only normal scroll owner (B). Overflow of the
        // whole layout is reserved for a window too small to fit the fixed controls.
        col.id("sidebar-three-regions").p_0().gap_0().size_full().relative().overflow_hidden()
            .child(resize_events)
            .when(layout.overflow && show_dock, |outer| outer.overflow_y_scroll().track_scroll(&self.compact_scroll))
            .on_prepaint_child(move |bounds, _, cx| {
                sidebar.update(cx, |this, cx| {
                    let height = f32::from(bounds.size.height);
                    if (this.allocated_height - height).abs() > 0.5 {
                        this.allocated_height = height;
                        cx.notify();
                    }
                });
            })
            .child(v_flex().w_full().h_full()
                .when(layout.overflow && show_dock, |layout_view| layout_view.min_h(px(layout.minimum_height * zoom)))
                .child(upper)
                .child(div().id("sidebar-middle-scroll").flex_1().min_h_0().w_full().relative()
                    .overflow_y_scroll().track_scroll(&self.scroll)
                    .on_prepaint_child(sidebar_scroll_recorder(app.clone(), self.scroll.clone()))
                    .child(middle).vertical_scrollbar(&self.scroll))
                .when(show_dock, |column| column.child(sidebar_drop_zone(&app, &self.dropzone_scroll,
                    current_path.clone(), accent, fg, muted, hover, windows_theme, is_glass, layout.shelf_height, cx))))
            .into_any_element()
    }
}

fn dropzone_drag_over(app: &FldrApp) -> bool {
    app.drag_hover_maybe_active()
        && app
            .dropzone_bounds
            .zip(app.drag_hover.cursor)
            .is_some_and(|(bounds, cursor)| bounds.contains(&cursor))
}

fn sidebar_drop_zone(
    app: &Entity<FldrApp>,
    scroll: &gpui::ScrollHandle,
    current_path: Option<PathBuf>,
    accent: Hsla,
    fg: Hsla,
    muted: Hsla,
    hover: Hsla,
    windows_theme: bool,
    is_glass: bool,
    shelf_height: f32,
    cx: &mut Context<SidebarPanel>,
) -> impl IntoElement {
    let app_ref = app.read(cx);
    let count = app_ref.state.sidebar_drop_zone.len();
    let expanded = app_ref.state.settings.drop_zone_expanded;
    if expanded {
        app.update(cx, |this, _| this.dropzone_scroll = Some(scroll.clone()));
    }
    let toggle_app = app.clone();
    let app_drop = app.clone();
    let app_drop_ext = app.clone();
    let app_prime = app.clone();
    let app_place = app.clone();
    let app_move = app.clone();
    let move_dest = current_path.clone();
    let app_clear_all = app.clone();
    let dest = current_path.clone();
    let place_tip = "Copy All".to_string();
    let clear_tip = rust_i18n::t!("sidebar_drop_zone_clear").to_string();
    let mut staged_paths = Vec::new();
    let grid = expanded.then(|| {
        let app_ref = app.read(cx);
        let mut reference_items = Vec::with_capacity(count);
        for (index, item) in app_ref.state.sidebar_drop_zone.iter().enumerate() {
            let (kind, extension) = staged_file_meta(&item.path);
            staged_paths.push((item.path.clone(), kind.clone(), extension.clone()));
            let (thumb_tex, icon_tex) = {
                (
                    app_ref.grid_thumbnail(&item.path),
                    app_ref.icon_tex_for_entry(&kind, extension.as_deref()),
                )
            };
            let label = item.path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            reference_items.push(crate::ui::sidebar_collection::ReferenceItem { path: item.path.clone(), label, content: drop_zone_item(
                app,
                item.path.clone(),
                index,
                kind,
                extension,
                thumb_tex,
                icon_tex,
                fg,
                muted,
                hover,
                accent,
                app_ref.dropzone_selection.selected.contains(&item.path),
                true,
            ).into_any_element() });
        }
        crate::ui::sidebar_collection::ReferenceCollection {
            id: SharedString::from(format!("shelf-reference-motion-{}", app.read(cx).state.profiles.active().name)),
            app: app.clone(), items: reference_items, extent: 84.0, gap: 4.0,
            horizontal: false, icon: FldrIcon::File, color: muted, windows: windows_theme,
            // The hint wraps (min_w 0 + flex_1) so a narrow sidebar never clips it.
            empty: Some(h_flex().w_full().h_full().min_w(px(0.)).overflow_hidden().items_center().justify_center().gap_2().text_xs().text_color(muted)
                .child(div().flex_none().child(icon(FldrIcon::TrayArrowDown, 13.0, muted)))
                .child(div().min_w(px(0.)).flex_shrink(1.0).child(rust_i18n::t!("sidebar_drop_zone_hint").to_string())).into_any_element()),
        }
    });
    let controls = control_colors(cx.theme(), is_glass);
    let drop_bg = cx.theme().foreground.opacity(0.025);
    let mut drop_border = cx.theme().border;
    drop_border.saturation = 0.0;
    drop_border.lightness = (cx.theme().background.lightness * 0.65 + fg.lightness * 0.35).clamp(0.18, 0.45);
    drop_border.alpha = 0.55;
    let drag_over = dropzone_drag_over(app.read(cx));
    let action_color = muted;
    let can_place = count > 0 && current_path.is_some();
    let app_start_rubber = app.clone();
    let app_record_bounds = app.clone();

    let content = div()
        .id("sidebar-drop-zone")
        .relative()
        .flex_shrink_0()
        .w(auto())
        .mx(crate::ui::rem_px(8.))
        .my(crate::ui::rem_px(if expanded { 6. } else { 0. }))
        .px(crate::ui::rem_px(if expanded { 10. } else { 6. }))
        .py(crate::ui::rem_px(if expanded { 10. } else { 0. }))
        .overflow_hidden()
        .rounded(px(8.))
        .border_1().border_color(drop_border.opacity(if drag_over { 0.85 } else { 0.55 }))
        .bg(if drag_over {
            accent.opacity(0.05)
        } else {
            drop_bg
        })
        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(accent.opacity(0.05)))
        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(accent.opacity(0.05)))
        .occlude()
        .when(expanded, |dock| dock.on_scroll_wheel(|_, _, cx| cx.stop_propagation()))
        .when(expanded, |dock| dock.on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let additive = ev.modifiers.control || ev.modifiers.platform || ev.modifiers.shift;
            let pos = window.mouse_position();
            app_start_rubber.update(cx, |this, cx| {
                this.selection_left_mouse_down(crate::app::RubberTarget::Dropzone, None, pos, ev.modifiers.shift, additive && !ev.modifiers.shift, ev.click_count, cx);
                cx.notify();
            });
        }))
        .on_prepaint_child(move |bounds, _window, cx| {
            app_record_bounds.update(cx, |this, _cx| {
                this.dropzone_bounds = Some(bounds);
            });
        })
        .when(expanded, |dock| dock.on_prepaint_child(move |_, _, cx| {
            app_prime.update(cx, |this, _| {
                prime_drop_zone_thumbnails(this, &staged_paths, windows_theme);
            });
        }))
        .child(
            v_flex()
                .relative()
                .size_full()
                .gap(crate::ui::rem_px(7.))
                .child(
                    h_flex()
                        .id("file-dock-header")
                        .w_full()
                        .flex_none()
                        .when(!expanded, |row| row.h(crate::ui::rem_px(28.)).gap(crate::ui::rem_px(2.)))
                        .when(expanded, |row| row.gap_1())
                        .items_center()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            toggle_app.update(cx, |this, cx| {
                                this.state.settings.drop_zone_expanded = !this.state.settings.drop_zone_expanded;
                                if !this.state.settings.drop_zone_expanded {
                                    this.clear_dropzone_item_interaction();
                                }
                                cx.notify();
                            });
                        })
                        .text_color(muted)
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(div().id("file-dock-heading").min_w_0().flex_1().truncate().child("File Dock")
                            .tooltip(|window, cx| Tooltip::new(rust_i18n::t!("file_dock_description").into_owned()).build(window, cx)))
                        .when(count > 0, |row| {
                            row.child(div().flex_none().rounded_full().px_1().bg(accent.opacity(0.12)).child(count.to_string()))
                            .child(
                                div()
                                    .id("sidebar-drop-zone-copy").flex_none()
                                    .px_1()
                                    .h(crate::ui::rem_px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .text_color(action_color)
                                    .when(can_place, |s| {
                                        s.cursor_pointer()
                                            .hover(move |s| s.bg(controls.hover).text_color(fg))
                                    })
                                    .when(count > 0 && !can_place, |s| s.opacity(0.4))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(place_tip.clone()).build(window, cx)
                                    })
                                    .child(icon(FldrIcon::Copy, 13.0, action_color))
                                    .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                        cx.stop_propagation();
                                        if !can_place {
                                            return;
                                        }
                                        let Some(dest) = dest.clone() else {
                                            return;
                                        };
                                        app_place.update(cx, |this, cx| {
                                            transfer_sidebar_drop_zone(this, dest, false);
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                div().id("sidebar-drop-zone-move").flex_none().px_1()
                                    .h(crate::ui::rem_px(24.)).flex().items_center().rounded(px(6.))
                                    .text_color(action_color).child(icon(FldrIcon::Scissors, 13.0, action_color))
                                    .tooltip(|window, cx| Tooltip::new("Move All").build(window, cx))
                                    .when(!can_place, |s| s.opacity(0.4))
                                    .when(can_place, |s| s.cursor_pointer().hover(move |s| s.bg(controls.hover).text_color(fg)))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        if can_place {
                                            if let Some(dest) = move_dest.clone() {
                                                app_move.update(cx, |this, cx| {
                                                    transfer_sidebar_drop_zone(this, dest, true);
                                                    cx.notify();
                                                });
                                            }
                                        }
                                    }),
                            )
                            .child(
                                div()
                                    .id("sidebar-drop-zone-clear").flex_none()
                                    .size(crate::ui::rem_px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .text_color(action_color)
                                    .hover(move |s| s.bg(controls.hover).text_color(fg))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(clear_tip.clone()).build(window, cx)
                                    })
                                    .child(icon(FldrIcon::X, 13.0, action_color))
                                    .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                        cx.stop_propagation();
                                        app_clear_all.update(cx, |this, cx| {
                                            this.state.sidebar_drop_zone.clear();
                                            this.dropzone_selection.clear();
                                            this.dropzone_rects.clear();
                                            this.dropzone_pending_tags.clear();
                                            this.cancel_dropzone_file_drag();
                                            cx.notify();
                                        });
                                    }),
                            )
                        })
                        .child(div().id("sidebar-drop-zone-expand").flex_none().size(crate::ui::rem_px(22.))
                            .flex().items_center().justify_center()
                            .child(icon(if expanded { FldrIcon::CaretDown } else { FldrIcon::CaretRight }, 13.0, muted))
                            .tooltip(move |window, cx| Tooltip::new(rust_i18n::t!(if expanded { "file_dock_collapse" } else { "file_dock_expand" }).into_owned()).build(window, cx))),
                )
                .children(grid.map(|grid| div()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            .child(
                                div()
                                    .id("sidebar-drop-zone-items")
                                    .size_full()
                                    .flex().flex_col()
                                    .overflow_y_scroll()
                                    .restrict_scroll_to_axis()
                                    .track_scroll(scroll)
                                    .child(grid),
                            )
                            .vertical_scrollbar(scroll))),
        )
        .on_drop::<DraggedFiles>(move |d, _window, cx| {
            app_drop.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::StageInSidebar,
                    d.paths.clone(),
                    true,
                );
                cx.notify();
            });
            cx.stop_propagation();
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, _window, cx| {
            app_drop_ext.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::StageInSidebar,
                    paths.paths().to_vec(),
                    false,
                );
                cx.notify();
            });
            cx.stop_propagation();
        });
    crate::ui::reveal::AnimatedHeight {
        id: "sidebar-shelf-height".into(),
        height: shelf_height,
        instant: app.read(cx).is_drag_active(cx.has_active_drag()),
        content,
    }
}

fn staged_file_meta(path: &std::path::Path) -> (FileKind, Option<String>) {
    let kind = if path.is_dir() {
        FileKind::Dir
    } else {
        FileKind::File
    };
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    (kind, extension)
}

fn prime_drop_zone_thumbnails(app: &mut FldrApp, items: &[(PathBuf, FileKind, Option<String>)], windows_theme: bool) {
    app.thumb_demand.replace(&app.thumb_wanted, crate::ui::thumbnail_demand::Owner::Dock,
        items.iter().map(|(path, _, _)| path));
    for (path, kind, extension) in items {
        if app.thumb_textures.contains_key(path) {
            continue;
        }
        #[cfg(target_os = "windows")]
        if windows_theme && *kind == FileKind::Dir {
            app.request_shell_thumbnail_or_icon(path);
            continue;
        }
        if *kind != FileKind::File {
            continue;
        }
        if extension.as_deref().is_some_and(|ext| {
            fldr_model::preview_cache::is_image_ext(ext)
                || fldr_model::preview_cache::is_audio_ext(ext)
        }) {
            app.request_thumbnail(path);
        } else {
            #[cfg(target_os = "windows")]
            app.request_shell_thumbnail(path);
            #[cfg(not(target_os = "windows"))]
            app.request_thumbnail(path);
        }
    }
}

fn drop_zone_item(
    app: &Entity<FldrApp>,
    path: PathBuf,
    index: usize,
    kind: FileKind,
    extension: Option<String>,
    thumb_tex: Option<Arc<gpui::RenderImage>>,
    icon_tex: Option<Arc<gpui::RenderImage>>,
    fg: Hsla,
    muted: Hsla,
    hover: Hsla,
    accent: Hsla,
    selected: bool,
    expanded: bool,
) -> impl IntoElement {
    let group = SharedString::from(format!("drop-zone-item-{index}"));
    let remove_app = app.clone();
    let app_record_item = app.clone();
    let select_app = app.clone();
    let remove_path = path.clone();
    let drag_path = path.clone();
    let rect_path = path.clone();
    let select_path = path.clone();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    div()
        .id(group.clone())
        .group(group.clone())
        .relative()
        .flex_none()
        .w(crate::ui::rem_px(84.))
        .when(expanded, |item| item.w_full())
        .min_h(crate::ui::rem_px(74.))
        .p(crate::ui::rem_px(6.))
        .flex()
        .flex_col()
        .items_center()
        .gap(crate::ui::rem_px(5.))
        .rounded(px(8.))
        .cursor_pointer()
        .when(selected, |s| s.bg(accent.opacity(0.18)))
        .when(!selected, |s| s.hover(move |s| s.bg(hover)))
        .on_prepaint_child(move |bounds, _window, cx| {
            app_record_item.update(cx, |this, _cx| {
                if let Some((_, old)) = this
                    .dropzone_rects
                    .iter_mut()
                    .find(|(path, _)| path == &rect_path)
                {
                    *old = bounds;
                } else {
                    this.dropzone_rects.push((rect_path.clone(), bounds));
                }
            });
        })
        .child(drop_zone_preview(
            kind, extension, thumb_tex, icon_tex, accent,
        ))
        .child(div().w_full().h(crate::ui::rem_px(16.0)).flex().text_xs()
            .child(RowInk::new(name, RowIcon::None, fg, false).into_element()))
        .on_mouse_down(MouseButton::Left, move |ev, _window, cx| {
            cx.stop_propagation();
            select_app.update(cx, |this, cx| {
                let idx = this
                    .state
                    .sidebar_drop_zone
                    .iter()
                    .position(|item| item.path == select_path);
                this.selection_left_mouse_down(
                    crate::app::RubberTarget::Dropzone,
                    idx,
                    ev.position,
                    ev.modifiers.shift,
                    ev.modifiers.control || ev.modifiers.platform,
                    ev.click_count,
                    cx,
                );
            });
        })
        .child(
            div()
                .absolute()
                .top(crate::ui::rem_px(3.))
                .right(crate::ui::rem_px(3.))
                .size(crate::ui::rem_px(18.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .bg(hsla(0., 0., 0., 0.18))
                .text_color(muted)
                .invisible()
                .group_hover(group, gpui::Styled::visible)
                .child(icon(FldrIcon::X, 10.0, fg))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    remove_app.update(cx, |this, cx| {
                        if let Some(pos) = this
                            .state
                            .sidebar_drop_zone
                            .iter()
                            .position(|item| item.path == remove_path)
                        {
                            this.state.sidebar_drop_zone.remove(pos);
                            this.dropzone_selection.selected.remove(&remove_path);
                            this.dropzone_pending_tags.remove(&remove_path);
                            this.dropzone_rects.retain(|(path, _)| path != &remove_path);
                        }
                        cx.notify();
                    });
                }),
        )
        .on_drag_alt({
            let app = app.clone();
            let drag_path = drag_path.clone();
            move |_cursor_offset, cursor_style, _window, cx| {
                if !app.update(cx, |app, _| app.prepare_selection_file_drag()) {
                    return crate::ui::drag::empty_any_drag(cx);
                }
                let paths = {
                    let app = app.read(&*cx);
                    sidebar_drop_drag_paths(
                        &app.state.sidebar_drop_zone,
                        &app.dropzone_selection.selected,
                        &drag_path,
                    )
                };
                app.update(cx, |app, cx| {
                    app.begin_dropzone_file_drag(&paths);
                    app.begin_drag_hover();
                    cx.notify();
                });
                #[cfg(windows)]
                {
                    app.read(&*cx).trigger_os_drag_copy_only(paths.clone());
                    gpui::AnyDrag::new(crate::ui::root::DragNoop, cx.new(|_| crate::ui::root::DragNoop))
                        .cursor_style(cursor_style)
                }
                #[cfg(not(windows))]
                {
                    let ext_app = app.clone();
                    let ext_paths = paths.clone();
                    app.update(cx, |app, _cx| {
                        app.active_external_drag = Some(crate::ui::drag::ActiveExternalDrag {
                            paths: paths.clone(),
                            archive_items: None,
                        });
                    });
                    let payload = DraggedFiles { paths: paths.clone() };
                    let ghost = cx.new(|_| DraggedFiles { paths });
                    gpui::AnyDrag::new(payload, ghost)
                        .offset(gpui::point(gpui::px(-12.0), gpui::px(-12.0)))
                        .cursor_style(cursor_style)
                        .external_payload(move |_window, cx| {
                            crate::ui::drag::resolve_external_drag_payload(
                                &ext_app,
                                &DraggedFiles { paths: ext_paths },
                                cx,
                            )
                        })
                }
            }
        })
}

fn drop_zone_preview(
    kind: FileKind,
    extension: Option<String>,
    thumb_tex: Option<Arc<gpui::RenderImage>>,
    icon_tex: Option<Arc<gpui::RenderImage>>,
    accent: Hsla,
) -> AnyElement {
    let area = div()
        .w(crate::ui::rem_px(72.))
        .h(crate::ui::rem_px(44.))
        .flex()
        .items_center()
        .justify_center();
    match thumb_tex {
        Some(tex) => area
            .child(
                img(tex)
                    .max_w(crate::ui::rem_px(72.))
                    .max_h(crate::ui::rem_px(44.))
                    .rounded(px(3.)),
            )
            .into_any_element(),
        None => match icon_tex {
            Some(tex) => area
                .child(
                    img(tex)
                        .max_w(crate::ui::rem_px(38.))
                        .max_h(crate::ui::rem_px(38.))
                        .flex_none(),
                )
                .into_any_element(),
            None => area
                .child(file_type_icon(&kind, extension.as_deref(), 38.0))
                .text_color(accent)
                .into_any_element(),
        },
    }
}



fn sidebar_drop_drag_paths(
    staged: &[fldr_model::app_state::StagedDrop],
    selected: &HashSet<PathBuf>,
    path: &std::path::Path,
) -> Vec<PathBuf> {
    if selected.contains(path) {
        let paths = staged
            .iter()
            .filter(|item| selected.contains(&item.path))
            .map(|item| item.path.clone())
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            return paths;
        }
    }
    vec![path.to_path_buf()]
}

#[cfg(test)]
mod dropzone_selection_tests {
    use super::sidebar_drop_drag_paths;
    use fldr_model::app_state::StagedDrop;
    use fldr_model::tab::SelectionState;
    use std::path::PathBuf;

    #[test]
    fn dropzone_modifiers_select_offscreen_paths_without_consuming_references() {
        let paths: Vec<_> = (0..100).map(|i| PathBuf::from(format!("item-{i}"))).collect();
        let mut selection = SelectionState::default();
        selection.select(paths[1].clone(), &paths, false, false);
        selection.select(paths[99].clone(), &paths, false, true);
        assert_eq!(selection.selected.len(), 2);
        selection.select(paths[50].clone(), &paths, true, false);
        assert_eq!(selection.selected.len(), 50);
        assert!(selection.selected.contains(&paths[99]));
        assert!(selection.selected.contains(&paths[50]));
        assert!(!selection.selected.contains(&paths[1]));
        assert_eq!(paths.len(), 100);
    }

    #[test]
    fn dropzone_drag_preserves_the_complete_group_in_shelf_order() {
        let staged: Vec<_> = ["c.txt", "a.txt", "b.txt"]
            .map(|name| StagedDrop {
                path: PathBuf::from(name),
                from_self: true,
            })
            .into();
        let visible: Vec<_> = staged.iter().map(|item| item.path.clone()).collect();
        let mut selection = SelectionState::default();
        selection.select(visible[0].clone(), &visible, false, false);
        selection.select(visible[2].clone(), &visible, true, false);
        assert_eq!(
            sidebar_drop_drag_paths(&staged, &selection.selected, &visible[1]),
            visible
        );
    }

    #[test]
    fn dropzone_drag_ignores_removed_paths_and_unselected_groups() {
        let staged = [StagedDrop {
            path: PathBuf::from("a.txt"),
            from_self: true,
        }];
        let selected = [PathBuf::from("removed.txt"), PathBuf::from("a.txt")].into();
        assert_eq!(
            sidebar_drop_drag_paths(&staged, &selected, &staged[0].path),
            [PathBuf::from("a.txt")]
        );
        let other = PathBuf::from("other.txt");
        assert_eq!(sidebar_drop_drag_paths(&staged, &selected, &other), [other]);
    }
}

pub(crate) fn place_sidebar_drop_zone(app: &mut FldrApp, dest: PathBuf) {
    transfer_sidebar_drop_zone(app, dest, false);
}

fn transfer_sidebar_drop_zone(app: &mut FldrApp, dest: PathBuf, move_all: bool) {
    let paths = app.state.sidebar_drop_zone.iter().map(|item| item.path.clone()).collect::<Vec<_>>();
    if !paths.is_empty() {
        // One request means one conflict dialog, including mixed-origin shelves.
        // Completion removes only the sources that actually transferred.
        app.execute_drag_hover_drop_with_modifiers(DragHoverDropCommand::TransferTo(dest), paths, true, !move_all, move_all);
    }
}

/// A 16px Phosphor icon (`icons/ph/<name>.svg`), tinted with `color`.
fn ph(name: &str, color: Hsla) -> impl IntoElement {
    icon(ph_icon(name), 16.0, color)
}

pub(crate) fn sidebar_shell_tex(
    app: &Entity<FldrApp>,
    path: &std::path::Path,
    windows_theme: bool,
    cx: &gpui::App,
) -> Option<Arc<gpui::RenderImage>> {
    windows_theme
        .then(|| app.read(cx).grid_thumbnail(path))
        .flatten()
}

fn pc_shell_tex(app: &Entity<FldrApp>, cx: &gpui::App) -> Option<Arc<gpui::RenderImage>> {
    #[cfg(windows)]
    { app.read(cx).grid_thumbnail(&FldrApp::this_pc_icon_key()) }
    #[cfg(not(windows))]
    { None }
}

fn place_shell_tex(
    app: &Entity<FldrApp>,
    path: &std::path::Path,
    cx: &gpui::App,
) -> Option<Arc<gpui::RenderImage>> {
    sidebar_shell_tex(app, path, cfg!(target_os = "windows"), cx)
}

#[inline]
pub(crate) fn sidebar_drives(removable: &[fldr_core::fs::udisks::RemovableDevice]) -> Vec<fldr_core::fs::mounts::DriveInfo> {
    fldr_core::fs::mounts::list_drives().into_iter()
        .filter(|drive| !drive.is_network)
        .filter(|drive| !removable.iter().any(|device| device.mount_point.as_ref() == Some(&drive.mount_point)))
        .collect()
}

pub(crate) fn drive_icon(drive: &fldr_core::fs::mounts::DriveInfo) -> FldrIcon {
    if drive.is_network {
        FldrIcon::GlobeSimple
    } else if drive.is_removable {
        FldrIcon::Usb
    } else if drive.is_system {
        FldrIcon::HardDriveSystem
    } else {
        FldrIcon::HardDrive
    }
}

#[inline]
pub(crate) fn drive_icon_name(drive: &fldr_core::fs::mounts::DriveInfo) -> &'static str {
    if drive.is_network {
        "globe-simple"
    } else if drive.is_removable {
        "usb"
    } else if drive.is_system {
        "hard-drive-system"
    } else {
        "hard-drive"
    }
}

#[inline]
fn ph_icon(name: &str) -> FldrIcon {
    match name {
        "house" => FldrIcon::House,
        "monitor" => FldrIcon::Monitor,
        "file-text" => FldrIcon::TextFile,
        "download-simple" => FldrIcon::Download,
        "image" => FldrIcon::Image,
        "music-notes" => FldrIcon::Audio,
        "film-strip" => FldrIcon::Video,
        "folder" => FldrIcon::Folder,
        "cloud" => FldrIcon::Cloud,
        "dropbox" => FldrIcon::Dropbox,
        "onedrive" => FldrIcon::OneDrive,
        "google-drive" => FldrIcon::GoogleDrive,
        "seafile" => FldrIcon::Seafile,
        "globe-simple" => FldrIcon::GlobeSimple,
        "hard-drives" => FldrIcon::HardDrive,
        "hard-drive" => FldrIcon::HardDrive,
        "hard-drive-system" => FldrIcon::HardDriveSystem,
        "usb" => FldrIcon::Usb,
        "terminal-window" => FldrIcon::TerminalWindow,
        "caret-down" => FldrIcon::CaretDown,
        "caret-right" => FldrIcon::CaretRight,
        "trash" => FldrIcon::Trash,
        _ => FldrIcon::File,
    }
}

fn render_collapsed_sections(
    mut col: gpui::Div,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    current: Option<&std::path::Path>,
    current_location: Option<&Location>,
    cx: &mut Context<SidebarPanel>,
) -> gpui::Div {
    let SidebarStyle {
        hover,
        windows_theme,
        ..
    } = style;
    let sections = crate::ui::sidebar_network::sections(app.read(cx));
    let mut drew_section = false;
    #[cfg(windows)]
    let mut devices = portable_rows(app, style, current_location, true, cx);
    for (_, section) in sections {
        if section.hidden { continue; }
        #[cfg(windows)]
        if !matches!(section.kind, SectionKind::Places | SectionKind::Drives) && !devices.is_empty() {
            if drew_section { col = col.child(collapsed_divider()); }
            col = col.children(devices.drain(..));
            drew_section = true;
        }
        let before = drew_section;
        let mut section_has_items = false;
        match section.kind {
            SectionKind::Places => {
                let places = crate::ui::sidebar_places::rows(app.read(cx));
                if before && places.iter().any(|(p, _)| !p.hidden) { col = col.child(collapsed_divider()); }
                for (entry, discovered) in places.into_iter().filter(|(p, _)| !p.hidden) {
                    let icon = crate::ui::sidebar_places::icon(&entry);
                    let cloud = crate::ui::sidebar_places::cloud_label(&entry, app.read(cx));
                    let prefix = if discovered { "rail-discovered" } else { "rail-place" };
                    let id = SharedString::from(format!("{prefix}-{}", entry.key().unwrap_or_default()));
                    match entry.target {
                        fldr_model::places::PlaceTarget::Folder(path) => {
                            let active = current.is_some_and(|c| c == path.as_path());
                            let shell_tex = place_shell_tex(app, &path, cx);
                            col = col.child(collapsed_nav_row(id, entry.label, icon, path, shell_tex, app, style, active, cloud));
                        }
                        fldr_model::places::PlaceTarget::ThisPc => {
                            let active = matches!(current_location, Some(Location::ThisPc));
                            col = col.child(collapsed_virtual_nav_row(id, entry.label, "monitor", Location::ThisPc, pc_shell_tex(app, cx), app, style, active));
                        }
                        fldr_model::places::PlaceTarget::RecycleBin => {
                            let active = matches!(current_location, Some(Location::RecycleBin));
                            #[cfg(target_os = "windows")]
                            let shell_tex = windows_theme.then(|| app.read(cx).shell_recycle_bin_icon()).flatten();
                            #[cfg(not(target_os = "windows"))]
                            let shell_tex = None;
                            col = col.child(collapsed_virtual_nav_row(id, entry.label, "trash", Location::RecycleBin, shell_tex, app, style, active));
                        }
                    }
                }
            }
            SectionKind::Bookmarks => {
                let bookmarks: Vec<(String, PathBuf)> = app
                    .read(cx)
                    .state
                    .profiles
                    .active()
                    .bookmarks
                    .iter()
                    .map(|b| (b.name.clone(), b.path.clone()))
                    .collect();
                if !bookmarks.is_empty() && before {
                    col = col.child(collapsed_divider());
                }
                for (idx, (name, path)) in bookmarks.into_iter().enumerate() {
                    let active = current.is_some_and(|c| c == path.as_path());
                    let shell_tex = sidebar_shell_tex(app, &path, windows_theme, cx);
                    col = col.child(collapsed_bookmark_row(
                        idx,
                        SharedString::from(format!("rail-bm-{}", path.display())),
                        name,
                        path,
                        shell_tex,
                        app,
                        style,
                        active,
                    ));
                    section_has_items = true;
                }
            }
            SectionKind::Tags => {
                let tags: Vec<(String, [u8; 3], TagId, bool)> = {
                    let app_ref = app.read(cx);
                    let profile = app_ref.state.profiles.active().name.clone();
                    app_ref
                        .state
                        .tag_cache
                        .visible_defs(&profile)
                        .map(|d| (d.name.clone(), d.color, d.id, d.profile.is_none()))
                        .collect()
                };
                if !tags.is_empty() && before {
                    col = col.child(collapsed_divider());
                }
                for (name, color, id, _global) in tags {
                    col = col.child(collapsed_tag_row(name, color, id, app, hover));
                    section_has_items = true;
                }
            }
            SectionKind::Linux => {} // Legacy serialized section; no discovery or UI.
            SectionKind::Drives => {
                #[cfg(target_os = "linux")]
                let removable = fldr_core::fs::udisks::list_removable();
                #[cfg(not(target_os = "linux"))]
                let removable: Vec<fldr_core::fs::udisks::RemovableDevice> = Vec::new();

                let drives = sidebar_drives(&removable);

                let has_items = !drives.is_empty() || !removable.is_empty();
                if has_items && before {
                    col = col.child(collapsed_divider());
                }
                for drive in drives {
                    let active = current.is_some_and(|c| c == drive.mount_point.as_path());
                    let shell_tex = sidebar_shell_tex(app, &drive.mount_point, windows_theme, cx);
                    col = col.child(collapsed_drive_row(drive, shell_tex, app, style, active));
                    section_has_items = true;
                }
                for device in removable {
                    let active = current.is_some_and(|c| {
                        device.mount_point.as_ref().map_or(false, |mp| c == mp.as_path())
                    });
                    col = col.child(collapsed_removable_device_row(device, app, style, active));
                    section_has_items = true;
                }
            }
            SectionKind::Recent => {
                let recent: Vec<PathBuf> = app
                    .read(cx)
                    .recent_folders()
                    .iter()
                    .rev()
                    .take(8)
                    .cloned()
                    .collect();
                if !recent.is_empty() && before {
                    col = col.child(collapsed_divider());
                }
                for path in recent {
                    let label = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let active = current.is_some_and(|c| c == path.as_path());
                    let shell_tex = sidebar_shell_tex(app, &path, windows_theme, cx);
                    col = col.child(collapsed_nav_row(
                        SharedString::from(format!("rail-recent-{}", path.display())),
                        label,
                        "folder",
                        path,
                        shell_tex,
                        app,
                        style,
                        active,
                        None,
                    ));
                    section_has_items = true;
                }
            }
            SectionKind::Cloud => {
                let locations = crate::ui::sidebar_network::references(app.read(cx));
                let show_provider = app.read(cx).ext_registry.has_sidebar_section("cloud");
                if before && (!locations.is_empty() || show_provider || !app.read(cx).network_profiles().is_empty()) {
                    col = col.child(collapsed_divider());
                }
                for profile in app.read(cx).network_profiles() {
                    col=col.child(native_row(profile,current_location,app,style,true));
                    section_has_items=true;
                }
                for (location, editable) in locations {
                    col = col.child(network_location_row(location, editable, current_location, app, style, true));
                    section_has_items = true;
                }
                #[cfg(feature = "provider-host")]
                if show_provider {
                    let remotes: Vec<fldr_model::cloud_model::CloudRemote> =
                        app.read(cx).state.cloud.remotes.clone();
                    for remote in remotes {
                        let connected = app.read(cx).state.cloud.connected_ftp.contains(&remote.id);
                        let label = remote_sidebar_label(&remote, app.read(cx));
                        col = col.child(collapsed_cloud_remote_row(remote, label, app, style, connected));
                        section_has_items = true;
                    }
                }
            }
        }
        drew_section |= section_has_items;
    }
    #[cfg(windows)]
    if !devices.is_empty() {
        if drew_section { col = col.child(collapsed_divider()); }
        col = col.children(devices);
    }
    col
}

fn collapsed_divider() -> impl IntoElement {
    div()
        .h(px(1.))
        .w_full()
        .my(crate::ui::rem_px(6.))
        .bg(hsla(0., 0., 1., 0.08))
}

fn network_location_row(
    location: fldr_model::places::NetworkLocation,
    editable: bool,
    current: Option<&Location>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    collapsed: bool,
) -> AnyElement {
    let nav = Location::from_path(location.path.clone());
    let active = current.is_some_and(|current| current == &nav);
    let label = location.name.clone();
    let ink = protocol_ink("SMB", &label, style, collapsed);
    let menu_app = app.clone();
    let app = app.clone();
    let row = h_flex().id(SharedString::from(format!("network-location-{}", location.key().unwrap_or_default())))
        .w_full().h(crate::ui::rem_px(if collapsed { 32. } else { 25. }))
        .items_center().rounded(px(7.)).cursor_pointer()
        .when(collapsed, |row| row.justify_center())
        .when(!collapsed, |row| row.px_2())
        .when(active, |row| row.bg(style.active_bg))
        .hover(move |row| row.bg(style.hover))
        .child(ink)
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            app.update(cx, |app, cx| {
                let tab = app.state.focused_tile;
                app.process_actions([Action::NavigateLocation { tab, location: nav.clone() }]);
                app.flush_dirty_panes(cx);
                cx.notify();
            });
            cx.stop_propagation();
        });
    if editable {
        row.context_menu(move |menu, _, _| {
            crate::ui::sidebar_network::edit_menu(menu, &menu_app, location.clone())
        }).into_any_element()
    } else {
        row.into_any_element()
    }
}

pub(crate) fn is_sidebar_drop_allowed(
    app: &Entity<FldrApp>,
    pos: gpui::Point<gpui::Pixels>,
    cx: &gpui::App,
) -> bool {
    let app_ref = app.read(cx);
    if app_ref.dropzone_bounds.is_some_and(|b| b.contains(&pos)) {
        return false;
    }
    if let Some((scroll_bounds, _)) = app_ref.sidebar_scroll_region {
        if !scroll_bounds.contains(&pos) {
            return false;
        }
    }
    true
}

fn collapsed_nav_row(
    id: SharedString,
    label: String,
    icon_name: &'static str,
    path: PathBuf,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
    cloud: Option<CloudLabel>,
) -> impl IntoElement {
    let provider_icon = cloud.is_some();
    let native_place_icon = id.starts_with("place-")
        || id.starts_with("discovered-")
        || id.starts_with("rail-place-")
        || id.starts_with("rail-discovered-");
    let request_shell_icon = icon_name != "globe-simple"
        && (native_place_icon || !provider_icon || icon_name == "seafile")
        && !is_unc_path(&path);
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let is_place = id.starts_with("place-") || id.starts_with("rail-place-");
    let place_key = fldr_model::places::normalized_path(&path.to_string_lossy()).unwrap_or_default();
    let place_app = app.clone();
    let app = app.clone();
    let tooltip = cloud.as_ref().map_or(label, |cloud| cloud.tooltip.clone());
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let drop_path = path.clone();
    let drop_path_external = path.clone();
    let drop_app = app.clone();
    let drop_app_external = app.clone();
    let shell_path = path.clone();
    let cloud_path = path.clone();
    let shell_app = app.clone();
    let ctx_app = app.clone();
    let ctx_path = path.clone();
    let icon_color = if active {
        style.active_fg
    } else {
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.84,
        )
    };
    h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(32.))
        .block_mouse_except_scroll()
        .items_center()
        .justify_center()
        .rounded(px(9.))
        .cursor_pointer()
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(RowInk::new(String::new(), icon_or_texture(ph_icon(icon_name), shell_tex, icon_color), fg, windows_theme).centered().into_element())
        .on_prepaint_child(move |_bounds, _window, cx| {
            #[cfg(target_os = "windows")]
            if (windows_theme || provider_icon || native_place_icon) && request_shell_icon {
                shell_app.update(cx, |this, _cx| {
                    if icon_name == "seafile" && !native_place_icon {
                        this.request_seafile_icon(&shell_path);
                    } else {
                        this.request_shell_thumbnail_or_icon(&shell_path);
                    }
                });
            }
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Folder,
            DragHoverCommand::NavigatePath(path.clone()),
            DragHoverDropCommand::TransferTo(path.clone()),
            &app,
        ))
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                return;
            }
            let paths = d.paths.clone();
            drop_app.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path.clone()),
                    paths,
                    true,
                );
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app_external, window.mouse_position(), cx) {
                return;
            }
            let paths = paths.paths().to_vec();
            drop_app_external.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path_external.clone()),
                    paths,
                    false,
                );
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            let path = path.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate(tile, path);
                cx.notify();
            });
        })
        .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            if is_place || provider_icon { return; }
            ctx_app.update(cx, |this, cx| {
                this.open_ctx_menu(vec![ctx_path.clone()], ev.position, window, cx);
                cx.notify();
            });
            cx.stop_propagation();
        })
        .map(move |row| {
            if let Some(cloud) = cloud {
                row.context_menu(move |menu, _, _| cloud_menu(menu, &place_app, &cloud, &cloud_path)).into_any_element()
            } else if is_place {
                row.context_menu(move |menu, _, _| crate::ui::sidebar_places::menu_for_entry(menu, &place_app, place_key.clone(), false)).into_any_element()
            } else { row.into_any_element() }
        })
}

fn collapsed_virtual_nav_row(
    id: SharedString,
    label: String,
    icon_name: &'static str,
    loc: Location,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let place_app = app.clone();
    let app = app.clone();
    let tooltip = label.clone();
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let request_recycle_icon = loc == Location::RecycleBin;
    let recycle_icon_app = app.clone();
    let icon_color = if active {
        style.active_fg
    } else {
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.84,
        )
    };
    h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(32.))
        .block_mouse_except_scroll()
        .items_center()
        .justify_center()
        .rounded(px(9.))
        .cursor_pointer()
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(if loc == Location::RecycleBin {
            crate::ui::sidebar_feedback::RecycleIcon { app: app.clone(), texture: shell_tex, color: icon_color, windows: windows_theme, size: 18.0 }.into_any_element()
        } else {
            RowInk::new(String::new(), icon_or_texture(ph_icon(icon_name), shell_tex, icon_color), fg, windows_theme)
                .centered().into_element().into_any_element()
        })
        .when(loc == Location::ThisPc, |row| {
            let pc = app.clone();
            row.on_prepaint_child(move |_, _, cx| {
                #[cfg(windows)]
                pc.update(cx, |this, _| this.request_this_pc_icon());
            })
        })
        .when(request_recycle_icon, |row| {
            row.on_prepaint_child(move |_bounds, _window, cx| {
                recycle_icon_app.update(cx, |this, _cx| {
                    this.request_recycle_bin_status(false);
                    if windows_theme { this.request_shell_recycle_bin_icon(); }
                });
            })
        })
        .map(|row| {
            // Recycle Bin row doubles as a drop target: files dropped on it go
            // to the OS trash instead of just spring-navigating.
            if loc == Location::RecycleBin {
                row.on_prepaint_child(drag_hover_recorder_with_drop(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::NavigateLocation(loc.clone()),
                    DragHoverDropCommand::TrashPaths,
                    &app,
                ))
            } else {
                row.on_prepaint_child(drag_hover_recorder(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::NavigateLocation(loc.clone()),
                    &app,
                ))
            }
        })
        .on_click(move |_ev, _window, cx| {
            let loc = loc.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate_to(tile, loc, NavKind::Push);
                cx.notify();
            });
        })
        .context_menu(move |menu, _, _| {
            crate::ui::sidebar_places::menu_for_entry(menu, &place_app, (if request_recycle_icon { "recycle-bin" } else { "this-pc" }).into(), false)
        })
}

fn collapsed_bookmark_row(
    index: usize,
    id: SharedString,
    label: String,
    path: PathBuf,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let drop_dest = path.clone();
    let external_dest = path.clone();
    let app = app.clone();
    let tooltip = label.clone();
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let drop_app = app.clone();
    let drop_app_external = app.clone();
    let shell_path = path.clone();
    let shell_app = app.clone();
    let icon_color = if active {
        style.active_fg
    } else {
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.84,
        )
    };
    h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(32.))
        .block_mouse_except_scroll()
        .items_center()
        .justify_center()
        .rounded(px(9.))
        .cursor_pointer()
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(RowInk::new(String::new(), icon_or_texture(FldrIcon::Folder, shell_tex, icon_color), fg, windows_theme).centered().into_element())
        .on_prepaint_child(move |_bounds, _window, cx| {
            #[cfg(target_os = "windows")]
            if windows_theme {
                shell_app.update(cx, |this, _cx| {
                    this.request_shell_thumbnail_or_icon(&shell_path);
                });
            }
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Nav,
            DragHoverCommand::NavigatePath(path.clone()),
            DragHoverDropCommand::TransferTo(path.clone()),
            &app,
        ))
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                return;
            }
            let paths = d.paths.clone();
            drop_app.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_dest.clone()),
                    paths,
                    true,
                );
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app_external, window.mouse_position(), cx) {
                return;
            }
            let paths = paths.paths().to_vec();
            drop_app_external.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(external_dest.clone()),
                    paths,
                    false,
                );
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            let path = path.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate(tile, path);
                cx.notify();
            });
        })
        .context_menu(move |menu, _window, _cx| {
            menu.menu(
                rust_i18n::t!("sidebar_remove_bookmark"),
                Box::new(SidebarRemoveBookmark { index }),
            )
        })
}

fn collapsed_tag_row(
    name: String,
    color: [u8; 3],
    id: TagId,
    app: &Entity<FldrApp>,
    hover: Hsla,
) -> impl IntoElement {
    let app = app.clone();
    let tooltip = name.clone();
    let rgb =
        gpui::rgb((u32::from(color[0]) << 16) | (u32::from(color[1]) << 8) | u32::from(color[2]));
    let hover_id = DragHoverId::Sidebar(format!("rail-tag-{}", id.0));
    h_flex()
        .id(SharedString::from(format!("rail-tag-{}", id.0)))
        .block_mouse_except_scroll()
        .w_full()
        .h(crate::ui::rem_px(32.))
        .items_center()
        .justify_center()
        .rounded(px(9.))
        .cursor_pointer()
        .hover(|s| s.bg(hover))
        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(RowInk::new(String::new(), RowIcon::Swatch(gpui::rgb_to_hsla(rgb)), gpui::rgb_to_hsla(rgb), false).centered().into_element())
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Nav,
            DragHoverCommand::OpenTag(id),
            DragHoverDropCommand::AssignTag(id),
            &app,
        ))
        .on_drop::<DraggedFiles>({
            let app = app.clone();
            move |d, window, cx| {
                if !is_sidebar_drop_allowed(&app, window.mouse_position(), cx) {
                    return;
                }
                let paths = d.paths.clone();
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::AssignTagToFiles { tag: id, paths }]);
                    cx.notify();
                });
            }
        })
        .on_drop::<gpui::ExternalPaths>({
            let app = app.clone();
            move |paths, window, cx| {
                if !is_sidebar_drop_allowed(&app, window.mouse_position(), cx) {
                    return;
                }
                let paths = paths.paths().to_vec();
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::AssignTagToFiles { tag: id, paths }]);
                    cx.notify();
                });
            }
        })
        .on_click(move |_ev, _window, cx| {
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.open_tag_results(tile, id);
                cx.notify();
            });
        })
        .context_menu(move |menu, _window, _cx| {
            menu.menu(
                rust_i18n::t!("tag_delete"),
                Box::new(SidebarDeleteTag { tag: id }),
            )
        })
}

#[cfg(windows)]
fn portable_rows(
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    current: Option<&Location>,
    compact: bool,
    cx: &App,
) -> Vec<AnyElement> {
    use crate::ui::rem_px;
    use fldr_core::util::display::format_size;

    app.read(cx).portable_devices().iter().enumerate().map(|(index, device)| {
        let app = app.clone();
        let interface = device.id().to_owned();
        let active = matches!(current, Some(Location::Portable(p)) if p.device.eq_ignore_ascii_case(&interface));
        let color = if active { style.active_fg } else { style.fg };
        let mut ink = RowInk::new(
            if compact { String::new() } else { device.name.clone() },
            RowIcon::Theme(FldrIcon::Phone, color), color, style.windows_theme,
        );
        let mut tooltip = device.name.clone();
        let space = device.capacity.zip(device.free);
        if let Some((total, free)) = space {
            tooltip.push('\n');
            tooltip.push_str(&rust_i18n::t!("pc_capacity", free = format_size(free), total = format_size(total)));
            if !compact {
                let used = (total.saturating_sub(free) as f64 / total as f64) as f32;
                let bar = if used > 0.9 { hsla(0., 0.70, 0.55, 1.) } else { style.accent };
                let gb = free as f64 / 1_073_741_824.;
                ink = ink.detail(rust_i18n::t!("sidebar_free_space", gb = format!("{gb:.0}")).to_string(),
                    style.muted, false).progress(used, bar);
            }
        }
        if compact { ink = ink.centered(); }
        let height = if compact { 32. } else if space.is_some() { 44. } else { 28. };
        v_flex()
            .id(("sidebar-device", index))
            .block_mouse_except_scroll()
            .w_full()
            .h(rem_px(height))
            .when(!compact, |s| s.px_2())
            .rounded(px(if compact { 9. } else { 7. }))
            .cursor_pointer()
            .when(active, |s| s.bg(style.active_bg))
            .when(!active, |s| s.hover(|h| h.bg(style.hover)))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(ink.into_element())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                app.update(cx, |app, cx| {
                    // The snapshot can change before a retained row is replaced.
                    let device = app.portable_devices().iter()
                        .find(|d| d.id().eq_ignore_ascii_case(&interface)).cloned();
                    if let Some(device) = device {
                        app.open_portable_device(app.state.focused_tile, device, window, cx);
                        cx.notify();
                    }
                });
            })
            .into_any_element()
    }).collect()
}

fn collapsed_drive_row(
    drive: fldr_core::fs::mounts::DriveInfo,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> impl IntoElement {
    let tooltip = if drive.total_bytes == 0 {
        drive.label.clone()
    } else {
        let free_gb = drive.available_bytes as f64 / 1_073_741_824.0;
        format!(
            "{} · {}",
            drive.label,
            rust_i18n::t!("sidebar_free_space", gb = format!("{free_gb:.0}"))
        )
    };
    collapsed_nav_row(
        SharedString::from(format!("rail-drive-{}", drive.mount_point.display())),
        tooltip,
        drive_icon_name(&drive),
        drive.mount_point,
        shell_tex,
        app,
        style,
        active,
        None,
    )
}

fn collapsed_removable_device_row(
    device: fldr_core::fs::udisks::RemovableDevice,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        ..
    } = style;
    let app = app.clone();
    let is_mounted = device.mount_point.is_some();
    let mount_path = device.mount_point.clone();
    let dev = device.dev.clone();
    let icon_color = hsla(
        fg.hue.into_positive_degrees() / 360.0,
        fg.saturation,
        fg.lightness,
        if is_mounted { 0.85 } else { 0.5 },
    );

    let tooltip = if is_mounted {
        format!("{} ({})", device.label, device.size)
    } else {
        format!("{} [{}]", device.label, rust_i18n::t!("cloud_ctx_mount"))
    };

    let click_app = app.clone();
    let click_mount_path = mount_path.clone();
    let click_dev = dev.clone();

    div()
        .id(SharedString::from(format!("rail-removable-{}", device.dev)))
        .block_mouse_except_scroll()
        .w_full()
        .h(crate::ui::rem_px(32.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.))
        .cursor_pointer()
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(icon(FldrIcon::Usb, 16.0, icon_color))
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            if let Some(target) = click_mount_path.clone() {
                click_app.update(cx, |this, cx| {
                    let pane = this.state.focused_tile;
                    this.navigate(pane, target);
                    cx.notify();
                });
            } else {
                let dev = click_dev.clone();
                click_app.update(cx, |this, _cx| {
                    this.mount_device(dev);
                });
            }
        })
}

#[cfg(feature = "provider-host")]
fn collapsed_cloud_remote_row(
    remote: fldr_model::cloud_model::CloudRemote,
    label: CloudLabel,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    connected: bool,
) -> AnyElement {
    let SidebarStyle {
        hover,
        active_bg,
        accent,
        fg,
        windows_theme,
        ..
    } = style;
    use crate::app::cloud::CloudAction;
    use fldr_model::cloud_model::RemoteStatus;

    let is_mounted = matches!(remote.status, RemoteStatus::Mounted(_));
    let target = if is_mounted {
        Action::Cloud(CloudAction::OpenMount(remote.id.clone()))
    } else {
        Action::Cloud(CloudAction::OpenAccess(remote.id.clone()))
    };
    let app_click = app.clone();
    let menu_app = app.clone();
    let remote_id = remote.id.clone();
    let is_ftp = remote.kind.is_ftp();
    let id = SharedString::from(format!("rail-cloud-{}", remote.id));
    let tooltip = label.tooltip.clone();
    let provider_icon = remote_sidebar_icon(&remote.kind);
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let row = h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(32.))
        .block_mouse_except_scroll()
        .items_center()
        .justify_center()
        .rounded(px(9.))
        .cursor_pointer()
        .when(is_mounted, |s| s.bg(active_bg))
        .when(!is_mounted, |s| s.hover(|h| h.bg(hover)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(RowInk::new(String::new(), RowIcon::Theme(provider_icon, if is_mounted { accent } else { fg.opacity(0.84) }), fg, windows_theme).centered().into_element())
        .when(!is_ftp || connected, |row| row.on_prepaint_child(drag_hover_recorder(
            hover_id,
            DragHoverKind::Nav,
            DragHoverCommand::Process(target.clone()),
            app,
        )))
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            app_click.update(cx, |this, cx| {
                this.process_actions(vec![target.clone()]);
                cx.notify();
            });
        });
    row.context_menu(move |menu, _, _| {
        let menu = if is_ftp { ftp_connection_menu(menu, &menu_app, remote_id.clone(), connected) } else { menu };
        label.menu(menu, &menu_app)
    }).into_any_element()
}

fn render_section_body(
    mut col: gpui::Div,
    kind: &SectionKind,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    current: Option<&std::path::Path>,
    current_location: Option<&Location>,
    cx: &mut Context<SidebarPanel>,
) -> gpui::Div {
    let SidebarStyle {
        hover,
        fg,
        muted,
        windows_theme,
        ..
    } = style;
    match kind {
        SectionKind::Places => {
            let places = crate::ui::sidebar_places::rows(app.read(cx));
            let grid = app.read(cx).state.settings.places_layout == fldr_model::settings::PlacesLayout::Icons;
            let mut entries = if grid {
                h_flex().w_full().h_auto().flex_none().flex_wrap().gap_1()
            } else {
                v_flex().w_full().gap_1()
            };
            for (entry, discovered) in places.into_iter().filter(|(p, _)| !p.hidden) {
                let icon = crate::ui::sidebar_places::icon(&entry);
                let cloud = crate::ui::sidebar_places::cloud_label(&entry, app.read(cx));
                let prefix = if discovered { "discovered" } else { "place" };
                let id = SharedString::from(format!("{prefix}-{}", entry.key().unwrap_or_default()));
                match entry.target {
                    fldr_model::places::PlaceTarget::Folder(path) => {
                        let active = current.is_some_and(|c| c == path.as_path());
                        let shell_tex = place_shell_tex(app, &path, cx);
                        entries = entries.child(nav_row(id, entry.label, icon, path, shell_tex, app, style, active, grid, cloud));
                    }
                    fldr_model::places::PlaceTarget::ThisPc => {
                        let active = matches!(current_location, Some(Location::ThisPc));
                        entries = entries.child(virtual_nav_row(id, entry.label, "monitor", Location::ThisPc, pc_shell_tex(app, cx), app, style, active, grid));
                    }
                    fldr_model::places::PlaceTarget::RecycleBin => {
                        let active = matches!(current_location, Some(Location::RecycleBin));
                        #[cfg(target_os = "windows")]
                        let shell_tex = (windows_theme || grid).then(|| app.read(cx).shell_recycle_bin_icon()).flatten();
                        #[cfg(not(target_os = "windows"))]
                        let shell_tex = None;
                        entries = entries.child(virtual_nav_row(id, entry.label, "trash", Location::RecycleBin, shell_tex, app, style, active, grid));
                    }
                }
            }
            col = col.child(entries);
        }
        SectionKind::Bookmarks => {
            let bookmarks: Vec<(String, PathBuf)> = app
                .read(cx)
                .state
                .profiles
                .active()
                .bookmarks
                .iter()
                .map(|b| (b.name.clone(), b.path.clone()))
                .collect();
            if bookmarks.is_empty() {
                let drop_app = app.clone();
                let drop_app_ext = app.clone();
                let bm_app = app.clone();
                let hover_id = DragHoverId::Sidebar("empty-bookmarks".to_string());
                col = col.child(
                    div()
                        .w_full()
                        .rounded(px(7.))
                        .hover(|s| s.bg(hover))
                        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
                        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
                        .on_prepaint_child(drag_hover_recorder_with_drop(
                            hover_id,
                            DragHoverKind::Nav,
                            DragHoverCommand::Process(Action::CloseOverlays),
                            DragHoverDropCommand::AddBookmarks,
                            &bm_app,
                        ))
                        .on_drop::<DraggedFiles>(move |d, window, cx| {
                            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                                return;
                            }
                            let paths = d.paths.clone();
                            drop_app.update(cx, |this, cx| {
                                this.execute_drag_hover_drop_command(
                                    DragHoverDropCommand::AddBookmarks,
                                    paths,
                                    true,
                                );
                                cx.notify();
                            });
                        })
                        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
                            if !is_sidebar_drop_allowed(&drop_app_ext, window.mouse_position(), cx) {
                                return;
                            }
                            let paths = paths.paths().to_vec();
                            drop_app_ext.update(cx, |this, cx| {
                                this.execute_drag_hover_drop_command(
                                    DragHoverDropCommand::AddBookmarks,
                                    paths,
                                    false,
                                );
                                cx.notify();
                            });
                        })
                        .child(empty_row(
                            rust_i18n::t!("sidebar_no_bookmarks").to_string(),
                            muted,
                        )),
                );
            }
            col = col.child(crate::ui::sidebar_bookmarks::BookmarkCollection { items: bookmarks, app: app.clone(), style, current: current.map(std::path::Path::to_path_buf) });
        }
        SectionKind::Tags => {
            let tags: Vec<(String, [u8; 3], TagId, bool)> = {
                let app_ref = app.read(cx);
                let profile = app_ref.state.profiles.active().name.clone();
                app_ref
                    .state
                    .tag_cache
                    .visible_defs(&profile)
                    .map(|d| (d.name.clone(), d.color, d.id, d.profile.is_none()))
                    .collect()
            };
            if tags.is_empty() {
                col = col.child(empty_row(
                    rust_i18n::t!("sidebar_no_tags").to_string(),
                    muted,
                ));
            } else {
                for (name, color, id, global) in tags {
                    col = col.child(tag_row(name, color, id, global, app, style));
                }
            }
        }
        SectionKind::Linux => {} // Legacy serialized section; no discovery or UI.
        SectionKind::Drives => {
            #[cfg(target_os = "linux")]
            let removable = fldr_core::fs::udisks::list_removable();
            #[cfg(not(target_os = "linux"))]
            let removable: Vec<fldr_core::fs::udisks::RemovableDevice> = Vec::new();

            let drives = sidebar_drives(&removable);

            if drives.is_empty() && removable.is_empty() {
                col = col.child(empty_row(
                    rust_i18n::t!("sidebar_no_drives").to_string(),
                    muted,
                ));
            } else {
                for drive in drives {
                    let active = current.is_some_and(|c| c == drive.mount_point.as_path());
                    let shell_tex = sidebar_shell_tex(app, &drive.mount_point, windows_theme, cx);
                    col = col.child(drive_row(drive, shell_tex, app, style, active));
                }
                for device in removable {
                    let active = current.is_some_and(|c| {
                        device.mount_point.as_ref().map_or(false, |mp| c == mp.as_path())
                    });
                    col = col.child(removable_device_row(device, app, style, active));
                }
            }
        }
        SectionKind::Recent => {
            let recent: Vec<PathBuf> = app
                .read(cx)
                .recent_folders()
                .iter()
                .rev()
                .take(8)
                .cloned()
                .collect();
            let mut items = Vec::with_capacity(recent.len());
            for path in recent {
                    let label = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let active = current.is_some_and(|c| c == path.as_path());
                    let shell_tex = sidebar_shell_tex(app, &path, windows_theme, cx);
                    let key = path.clone();
                    let content = nav_row(
                        SharedString::from(format!("recent-{}", path.display())),
                        label.clone(),
                        "folder",
                        path,
                        shell_tex,
                        app,
                        style,
                        active,
                        false,
                        None,
                    ).into_any_element();
                    items.push(crate::ui::sidebar_collection::ReferenceItem { path: key, label, content });
            }
            col = col.child(crate::ui::sidebar_collection::ReferenceCollection {
                id: SharedString::from(format!("recent-reference-motion-{}", app.read(cx).state.profiles.active().name)),
                app: app.clone(), items, extent: if windows_theme { 28.0 } else { 24.0 }, gap: 4.0,
                horizontal: false, icon: FldrIcon::Folder, color: muted, windows: windows_theme,
                empty: Some(empty_row(rust_i18n::t!("sidebar_no_recent").to_string(), muted).into_any_element()),
            });
        }
        SectionKind::Cloud => {
            for profile in app.read(cx).network_profiles() {
                col=col.child(native_row(profile,current_location,app,style,false));
            }
            for (location, editable) in crate::ui::sidebar_network::references(app.read(cx)) {
                col = col.child(network_location_row(location, editable, current_location, app, style, false));
            }
            let add_app = app.clone();
            col = col.child(h_flex().id("add-network-location").w_full().h(crate::ui::rem_px(24.))
                .px_2().gap_2().items_center().rounded(px(7.)).cursor_pointer()
                .hover(|row| row.bg(hover))
                .child(icon(FldrIcon::Plus, 13., muted)).child("Add network location")
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    add_app.update(cx, |app, cx| app.begin_network_editor(None, window, cx));
                }));
            #[cfg(feature = "provider-host")]
            if app.read(cx).ext_registry.has_sidebar_section("cloud") {
                let remotes: Vec<fldr_model::cloud_model::CloudRemote> =
                    app.read(cx).state.cloud.remotes.clone();
                for remote in remotes {
                    let connected = app.read(cx).state.cloud.connected_ftp.contains(&remote.id);
                    let label = remote_sidebar_label(&remote, app.read(cx));
                    col = col.child(cloud_remote_row(remote, label, app, style, connected));
                }
                col = col.child(add_cloud_row(app, hover, muted, fg));
            }
        }
    }
    col
}

/// One clickable tag row that opens its virtual "tag results" tab.
fn tag_row(
    name: String,
    color: [u8; 3],
    id: TagId,
    global: bool,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        fg,
        windows_theme,
        ..
    } = style;
    let app = app.clone();
    let edit_app = app.clone();
    let delete_app = app.clone();
    let edit_name = name.clone();
    let group = SharedString::from(format!("tag-row-{}", id.0));
    let rgb =
        gpui::rgb((u32::from(color[0]) << 16) | (u32::from(color[1]) << 8) | u32::from(color[2]));
    let hover_id = DragHoverId::Sidebar(format!("tag-{}", id.0));
    h_flex()
        .id(SharedString::from(format!("tag-{}", id.0)))
        .block_mouse_except_scroll()
        .group(group.clone())
        .w_full()
        .px_2()
        .h(crate::ui::rem_px(if windows_theme { 28.0 } else { 24.0 }))
        .gap(crate::ui::rem_px(if windows_theme { 10.0 } else { 8.0 }))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(fg)
        .hover(|s| s.bg(hover))
        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
        .child(RowInk::new(name.clone(), RowIcon::Swatch(gpui::rgb_to_hsla(rgb)), fg, windows_theme).into_element())
        .child(
            div()
                .id(SharedString::from(format!("tag-{}-rename", id.0)))
                .size(crate::ui::rem_px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .invisible()
                .group_hover(group.clone(), gpui::Styled::visible)
                .hover(|h| h.bg(hover))
                .tooltip(|window, cx| {
                    Tooltip::new(rust_i18n::t!("tag_rename").to_string()).build(window, cx)
                })
                .child(icon(FldrIcon::PencilSimple, 12.0, fg))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    edit_app.update(cx, |this, cx| {
                        this.process_actions(vec![Action::OpenRenameTagOverlay {
                            tag: id,
                            name: edit_name.clone(),
                            color,
                            global,
                        }]);
                        cx.notify();
                    });
                }),
        )
        .child(
            div()
                .id(SharedString::from(format!("tag-{}-delete", id.0)))
                .size(crate::ui::rem_px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .invisible()
                .group_hover(group, gpui::Styled::visible)
                .hover(|h| h.bg(hover))
                .tooltip(|window, cx| {
                    Tooltip::new(rust_i18n::t!("tag_delete").to_string()).build(window, cx)
                })
                .child(icon(FldrIcon::Trash, 12.0, fg))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    delete_app.update(cx, |this, cx| {
                        this.process_actions(vec![Action::DeleteTag(id)]);
                        cx.notify();
                    });
                }),
        )
        .when(global, |s| {
            s.child(
                div()
                    .id(SharedString::from(format!("tag-{}-global", id.0)))
                    .flex_none()
                    .child(icon(FldrIcon::GlobeSimple, 12.0, fg.opacity(0.6)))
                    .tooltip(|window, cx| {
                        Tooltip::new(rust_i18n::t!("tag_global_hint").to_string()).build(window, cx)
                    }),
            )
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Nav,
            DragHoverCommand::OpenTag(id),
            DragHoverDropCommand::AssignTag(id),
            &app,
        ))
        .on_drop::<DraggedFiles>({
            let app = app.clone();
            move |d, window, cx| {
                if !is_sidebar_drop_allowed(&app, window.mouse_position(), cx) {
                    return;
                }
                let paths = d.paths.clone();
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::AssignTagToFiles { tag: id, paths }]);
                    cx.notify();
                });
            }
        })
        .on_drop::<gpui::ExternalPaths>({
            let app = app.clone();
            move |paths, window, cx| {
                if !is_sidebar_drop_allowed(&app, window.mouse_position(), cx) {
                    return;
                }
                let paths = paths.paths().to_vec();
                app.update(cx, |this, cx| {
                    this.process_actions(vec![Action::AssignTagToFiles { tag: id, paths }]);
                    cx.notify();
                });
            }
        })
        .on_click(move |_ev, _window, cx| {
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.open_tag_results(tile, id);
                cx.notify();
            });
        })
        .context_menu({
            let rename_name = name;
            move |menu, _window, _cx| {
                menu.menu(
                    rust_i18n::t!("tag_rename"),
                    Box::new(SidebarRenameTag {
                        tag: id,
                        name: rename_name.clone(),
                        color,
                        global,
                    }),
                )
                .menu(
                    rust_i18n::t!("tag_delete"),
                    Box::new(SidebarDeleteTag { tag: id }),
                )
            }
        })
}

/// One mounted volume: clickable row that navigates to its mount point, with a thin
/// fullness bar (used fraction). The bar turns red when the volume is nearly full
/// (>90%). Taller than a `nav_row` to fit the label + bar (the Figma mock had no bars).
fn drive_row(
    drive: fldr_core::fs::mounts::DriveInfo,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> gpui::AnyElement {
    let SidebarStyle {
        hover,
        active_bg,
        accent,
        fg,
        muted,
        windows_theme,
        ..
    } = style;
    let app = app.clone();
    let frac = drive.used_fraction();
    // Alert color when nearly full, otherwise the accent.
    let bar_color = if frac > 0.9 {
        hsla(0., 0.70, 0.55, 1.0)
    } else {
        accent
    };
    let free_label = if drive.total_bytes == 0 {
        String::new()
    } else {
        let free_gb = drive.available_bytes as f64 / 1_073_741_824.0;
        rust_i18n::t!("sidebar_free_space", gb = format!("{free_gb:.0}")).to_string()
    };
    let network = drive.is_network;
    let capacity_tip = if drive.total_bytes == 0 {
        drive_display_label(&drive.mount_point, &drive.label)
    } else {
        format!("{}\n{} free of {}", drive.mount_point.display(),
            fldr_core::util::display::format_size(drive.available_bytes),
            fldr_core::util::display::format_size(drive.total_bytes))
    };
    let path = drive.mount_point.clone();
    let drop_path = path.clone();
    let drop_path_external = path.clone();
    let id = SharedString::from(format!("drive-{}", drive.mount_point.display()));
    let hover_id = DragHoverId::Sidebar(format!("drive-{}", drive.mount_point.display()));
    let icon_color = hsla(
        fg.hue.into_positive_degrees() / 360.0,
        fg.saturation,
        fg.lightness,
        0.85,
    );
    let drop_app = app.clone();
    let drop_app_external = app.clone();
    let shell_path = path.clone();
    let shell_app = app.clone();
    let row = v_flex()
        .id(id)
        .block_mouse_except_scroll()
        .w_full()
        .px_2()
        .py(crate::ui::rem_px(if windows_theme { 6.0 } else { 4.0 }))
        .gap(crate::ui::rem_px(3.))
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(fg)
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .h(crate::ui::rem_px(44.0))
        .tooltip(move |window, cx| Tooltip::new(capacity_tip.clone()).build(window, cx))
        .child({
            let ink = RowInk::new(drive_display_label(&drive.mount_point, &drive.label), icon_or_texture(drive_icon(&drive), shell_tex, icon_color), fg, windows_theme)
                .detail(free_label, muted, false);
            if drive.total_bytes > 0 { ink.progress(frac, bar_color) } else { ink }.into_element()
        })
        .on_prepaint_child(move |_bounds, _window, cx| {
            #[cfg(target_os = "windows")]
            if windows_theme && !network {
                shell_app.update(cx, |this, _cx| {
                    this.request_shell_thumbnail_or_icon(&shell_path);
                });
            }
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Folder,
            DragHoverCommand::NavigatePath(path.clone()),
            DragHoverDropCommand::TransferTo(path.clone()),
            &app,
        ))
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                return;
            }
            let paths = d.paths.clone();
            drop_app.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path.clone()),
                    paths,
                    true,
                );
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app_external, window.mouse_position(), cx) {
                return;
            }
            let paths = paths.paths().to_vec();
            drop_app_external.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path_external.clone()),
                    paths,
                    false,
                );
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            let path = path.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate(tile, path);
                cx.notify();
            });
        });
    #[cfg(target_os = "windows")]
    {
        row.context_menu({
            let lens_path = drive.mount_point.clone();
            let properties_path = drive.mount_point.clone();
            move |menu, _window, _cx| {
                menu.menu(
                    rust_i18n::t!("sidebar_analyze_space"),
                    Box::new(OpenSpaceLensForPath {
                        path: lens_path.clone(),
                    }),
                )
                .menu(
                    rust_i18n::t!("root_properties"),
                    Box::new(OpenPropertiesForPath {
                        path: properties_path.clone(),
                    }),
                )
            }
        })
        .into_any_element()
    }
    #[cfg(not(target_os = "windows"))]
    {
        row.into_any_element()
    }
}

fn removable_device_row(
    device: fldr_core::fs::udisks::RemovableDevice,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
) -> gpui::AnyElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        muted,
        windows_theme,
        ..
    } = style;
    let app = app.clone();
    let is_mounted = device.mount_point.is_some();
    let mount_path = device.mount_point.clone();
    let dev = device.dev.clone();
    let id = SharedString::from(format!("removable-{}", device.dev));
    let icon_color = hsla(
        fg.hue.into_positive_degrees() / 360.0,
        fg.saturation,
        fg.lightness,
        if is_mounted { 0.85 } else { 0.5 },
    );

    let mount_app = app.clone();
    let dev_action = dev.clone();
    let action_tooltip = if is_mounted {
        rust_i18n::t!("cloud_ctx_unmount").to_string()
    } else {
        rust_i18n::t!("cloud_ctx_mount").to_string()
    };

    let click_app = app.clone();
    let click_mount_path = mount_path.clone();
    let click_dev = dev.clone();

    let subtitle = if is_mounted {
        device.size.clone()
    } else if device.size.is_empty() {
        rust_i18n::t!("cloud_ctx_mount").to_string()
    } else {
        format!("{} · {}", device.size, rust_i18n::t!("cloud_ctx_mount"))
    };

    let row = h_flex()
        .id(id)
        .block_mouse_except_scroll()
        .w_full()
        .px_2()
        .py(crate::ui::rem_px(if windows_theme { 6.0 } else { 4.0 }))
        .gap(crate::ui::rem_px(if windows_theme { 10.0 } else { 8.0 }))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(fg)
        .when(active, |s| s.bg(active_bg))
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .h(crate::ui::rem_px(44.0))
        .child(RowInk::new(device.label.clone(), RowIcon::Theme(FldrIcon::Usb, icon_color), fg, windows_theme)
            .detail(subtitle, muted, true).into_element())
        .child(
            div()
                .id(SharedString::from(format!("eject-btn-{}", dev)))
                .size(crate::ui::rem_px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .hover(|h| h.bg(control_hover(fg)))
                .tooltip(move |window, cx| Tooltip::new(action_tooltip.clone()).build(window, cx))
                .child(icon(
                    if is_mounted { FldrIcon::Minus } else { FldrIcon::Plus },
                    12.0,
                    if is_mounted { muted } else { fg },
                ))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    let dev = dev_action.clone();
                    mount_app.update(cx, |this, _cx| {
                        if is_mounted {
                            this.unmount_device(dev);
                        } else {
                            this.mount_device(dev);
                        }
                    });
                }),
        )
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            if let Some(target) = click_mount_path.clone() {
                click_app.update(cx, |this, cx| {
                    let pane = this.state.focused_tile;
                    this.navigate(pane, target);
                    cx.notify();
                });
            } else {
                let dev = click_dev.clone();
                click_app.update(cx, |this, _cx| {
                    this.mount_device(dev);
                });
            }
        });

    row.into_any_element()
}

fn sidebar_disclosure_header(
    id: SharedString,
    chevron_id: SharedString,
    label: &str,
    open: bool,
    muted: Hsla,
    hover: Hsla,
) -> gpui::Stateful<gpui::Div> {
    let chevron = crate::ui::reveal::chevron(chevron_id, open, muted);
    h_flex()
        .id(id)
        .block_mouse_except_scroll()
        .w_full()
        .mt(crate::ui::rem_px(10.))
        .px_2()
        .py(crate::ui::rem_px(4.))
        .gap_1()
        .items_center()
        .text_color(muted)
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .cursor_pointer()
        .rounded(px(6.))
        .hover(|s| s.bg(hover))
        .h(crate::ui::rem_px(28.0))
        // Small-caps section labels ("PLACES") read as structure, not as rows.
        .text_size(crate::ui::rem_px(crate::ui::typography::UI_COMPACT))
        .child(RowInk::new(label.to_uppercase(), RowIcon::None, muted, false).into_element())
        .child(chevron)
}

fn section_header(
    idx: usize,
    section_count: usize,
    section: &SidebarSection,
    app: &Entity<FldrApp>,
    muted: Hsla,
    hover: Hsla,
    _cx: &Context<SidebarPanel>,
) -> impl IntoElement {
    let label = sidebar_label(&section.kind);
    let app_click = app.clone();
    let menu_kind = section.kind.clone();
    let menu_collapsed = section.collapsed;
    sidebar_disclosure_header(
        SharedString::from(format!("sidebar-section-{idx}")),
        SharedString::from(format!("sidebar-chevron-{:?}", section.kind)),
        &label, !section.collapsed, muted, hover,
    )
        .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
            app_click.update(cx, |this, cx| {
                this.process_actions(vec![Action::ToggleSidebarSection(idx)]);
                cx.notify();
            });
        })
        .when(section.kind == SectionKind::Bookmarks, |row| {
            let drop_app = app.clone();
            let drop_app_ext = app.clone();
            let hover_id = DragHoverId::Sidebar("bookmarks-header".to_string());
            let bm_app = app.clone();
            row.on_prepaint_child(drag_hover_recorder_with_drop(
                hover_id,
                DragHoverKind::Nav,
                DragHoverCommand::Process(Action::CloseOverlays),
                DragHoverDropCommand::AddBookmarks,
                &bm_app,
            ))
            .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
            .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
            .on_drop::<DraggedFiles>(move |d, window, cx| {
                if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                    return;
                }
                let paths = d.paths.clone();
                drop_app.update(cx, |this, cx| {
                    this.execute_drag_hover_drop_command(
                        DragHoverDropCommand::AddBookmarks,
                        paths,
                        true,
                    );
                    cx.notify();
                });
            })
            .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
                if !is_sidebar_drop_allowed(&drop_app_ext, window.mouse_position(), cx) {
                    return;
                }
                let paths = paths.paths().to_vec();
                drop_app_ext.update(cx, |this, cx| {
                    this.execute_drag_hover_drop_command(
                        DragHoverDropCommand::AddBookmarks,
                        paths,
                        false,
                    );
                    cx.notify();
                });
            })
        })
        .context_menu({
            let app = app.clone();
            move |menu, window, cx| {
                let menu = sidebar_context_menu(menu, idx, section_count, menu_kind.clone(), menu_collapsed);
                let customize_app = app.clone();
                let menu = menu.submenu("Customize Sidebar", window, cx, move |menu, _, cx| {
                    crate::ui::sidebar_network::customization_menu(menu, &customize_app, cx)
                });
                if menu_kind == SectionKind::Places { crate::ui::sidebar_places::customize_menu(menu.separator(), &app, window, cx) } else { menu }
            }
        })
}

pub(crate) fn sidebar_context_menu(
    menu: PopupMenu,
    idx: usize,
    _section_count: usize,
    kind: SectionKind,
    collapsed: bool,
) -> PopupMenu {
    if crate::ui::sidebar_presentation::rank(&kind).is_none() { return menu; }
    let mut menu = menu
        .menu(
            if collapsed {
                rust_i18n::t!("sidebar_expand")
            } else {
                rust_i18n::t!("sidebar_collapse")
            },
            Box::new(SidebarToggleSection { index: idx }),
        )
        .menu(
            rust_i18n::t!("sidebar_hide_section"),
            Box::new(SidebarHideSection { index: idx }),
        )
        .separator();
    menu = menu.menu(
        rust_i18n::t!("sidebar_restore_order"),
        Box::new(SidebarResetSections),
    );
    if kind == SectionKind::Drives {
        menu = menu
            .separator()
            .menu("This PC Properties", Box::new(OpenThisPcProperties));
    }
    menu
}

pub(crate) fn sidebar_label(kind: &SectionKind) -> String {
    match kind {
        SectionKind::Places => rust_i18n::t!("sidebar_places").to_string(),
        SectionKind::Bookmarks => rust_i18n::t!("sidebar_bookmarks").to_string(),
        SectionKind::Tags => rust_i18n::t!("sidebar_tags").to_string(),
        SectionKind::Linux => rust_i18n::t!("sidebar_linux").to_string(),
        SectionKind::Drives => rust_i18n::t!("sidebar_drives").to_string(),
        SectionKind::Cloud => rust_i18n::t!("sidebar_cloud").to_string(),
        SectionKind::Recent => rust_i18n::t!("sidebar_recent").to_string(),
    }
}

pub(crate) fn linux_root_label(path: &std::path::Path) -> String {
    fldr_core::fs::paths::wsl_distro_name(path).unwrap_or_else(|| path.display().to_string())
}

fn empty_row(label: String, muted: Hsla) -> impl IntoElement {
    div().px_2().h(crate::ui::rem_px(24.0)).flex().text_xs().text_color(muted).child(RowInk::new(label, RowIcon::None, muted, false).into_element())
}

pub(crate) fn bookmark_row(
    index: usize,
    id: SharedString,
    label: String,
    path: PathBuf,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
    profile: String,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let drag = crate::ui::sidebar_bookmarks::BookmarkDrag { path: path.clone(), profile, label: label.clone() };
    let drag_app = app.clone();
    let drop_dest = path.clone();
    let external_dest = path.clone();
    let app = app.clone();
    let remove_app = app.clone();
    let drop_app = app.clone();
    let drop_app_external = app.clone();
    let shell_path = path.clone();
    let shell_app = app.clone();
    let group = SharedString::from(format!("bm-row-{index}"));
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let content = if active { style.active_fg } else { fg };
    let icon_color = if active {
        style.active_fg
    } else {
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.85,
        )
    };
    h_flex()
        .id(id)
        .group(group.clone())
        .w_full()
        .h(crate::ui::rem_px(if windows_theme { 28.0 } else { 24.0 }))
        .block_mouse_except_scroll()
        .px_2()
        .gap(crate::ui::rem_px(if windows_theme { 10.0 } else { 8.0 }))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(content)
        .when(active, |s| {
            s.bg(active_bg).font_weight(gpui::FontWeight::MEDIUM)
        })
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .on_drag_over::<DraggedFiles>(move |s, _, _, _| s.bg(hover))
        .on_drag_over::<gpui::ExternalPaths>(move |s, _, _, _| s.bg(hover))
        .on_drag(drag, move |drag, _, _, cx| {
            drag_app.update(cx, |app, cx| { app.begin_bookmark_drag(); cx.notify(); });
            cx.new(|_| drag.clone())
        })
        .child(RowInk::new(label, icon_or_texture(FldrIcon::Folder, shell_tex, icon_color), content, windows_theme).into_element())
        .child(
            div()
                .id(SharedString::from(format!("bm-remove-{index}")))
                .size(crate::ui::rem_px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .invisible()
                .group_hover(group, gpui::Styled::visible)
                .hover(|h| h.bg(hover))
                .tooltip(|window, cx| {
                    Tooltip::new(rust_i18n::t!("sidebar_remove_bookmark").to_string()).build(window, cx)
                })
                .child(icon(FldrIcon::X, 11.0, fg))
                .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                    cx.stop_propagation();
                    remove_app.update(cx, |this, cx| {
                        this.process_actions(vec![Action::RemoveBookmark(index)]);
                        cx.notify();
                    });
                }),
        )
        .on_prepaint_child(move |_bounds, _window, cx| {
            #[cfg(target_os = "windows")]
            if windows_theme {
                shell_app.update(cx, |this, _cx| {
                    this.request_shell_thumbnail_or_icon(&shell_path);
                });
            }
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Nav,
            DragHoverCommand::NavigatePath(path.clone()),
            DragHoverDropCommand::TransferTo(path.clone()),
            &app,
        ))
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                return;
            }
            let paths = d.paths.clone();
            drop_app.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_dest.clone()),
                    paths,
                    true,
                );
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app_external, window.mouse_position(), cx) {
                return;
            }
            let paths = paths.paths().to_vec();
            drop_app_external.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(external_dest.clone()),
                    paths,
                    false,
                );
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            let path = path.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate(tile, path);
                cx.notify();
            });
        })
        .context_menu(move |menu, _window, _cx| {
            menu.menu(
                rust_i18n::t!("sidebar_remove_bookmark"),
                Box::new(SidebarRemoveBookmark { index }),
            )
        })
}

/// One clickable row that navigates the focused pane to `path`. Styled per the Figma
/// sidebar item: Phosphor icon + label, rounded, with hover and an active (current
/// folder) state that tints the icon/label with the accent.
fn nav_row(
    id: SharedString,
    label: String,
    icon_name: &'static str,
    path: PathBuf,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
    grid: bool,
    cloud: Option<CloudLabel>,
) -> impl IntoElement {
    let provider_icon = cloud.is_some();
    let native_place_icon = id.starts_with("place-")
        || id.starts_with("discovered-")
        || id.starts_with("rail-place-")
        || id.starts_with("rail-discovered-");
    let request_shell_icon = icon_name != "globe-simple"
        && (native_place_icon || !provider_icon || icon_name == "seafile")
        && !is_unc_path(&path);
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let is_place = id.starts_with("place-") || id.starts_with("rail-place-");
    let place_key = fldr_model::places::normalized_path(&path.to_string_lossy()).unwrap_or_default();
    let place_app = app.clone();
    let cloud_path = path.clone();
    let tooltip = cloud.as_ref().map(|cloud| cloud.tooltip.clone()).or_else(|| grid.then(|| label.clone()));
    let label = cloud.as_ref().map_or(label, |cloud| cloud.name.clone());
    let app = app.clone();
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let drop_path = path.clone();
    let drop_path_external = path.clone();
    let drop_app = app.clone();
    let drop_app_external = app.clone();
    let shell_path = path.clone();
    let shell_app = app.clone();
    let ctx_app = app.clone();
    let ctx_path = path.clone();
    let content = if active { style.active_fg } else { fg };
    let icon_color = if active {
        style.active_fg
    } else {
        // Slightly dimmed icon for inactive rows (Figma: ~85% ink).
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.85,
        )
    };
    let ink = RowInk::new(label, icon_or_texture(ph_icon(icon_name), shell_tex, icon_color), content, windows_theme);
    h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(if windows_theme { 28.0 } else { 24.0 }))
        .when(grid, |row| row.w(crate::ui::rem_px(66.0)).max_w_full().h(crate::ui::rem_px(62.0)).flex_none())
        .block_mouse_except_scroll()
        .px_2().when(grid, |row| row.px_1())
        .gap(crate::ui::rem_px(if windows_theme { 10.0 } else { 8.0 }))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(content)
        .when(active, |s| {
            s.bg(active_bg).font_weight(gpui::FontWeight::MEDIUM)
        })
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .when_some(tooltip, |row, tooltip| row.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)))
        .child(if grid { ink.stacked() } else { ink }.into_element())
        .on_prepaint_child(move |_bounds, _window, cx| {
            #[cfg(target_os = "windows")]
            if (windows_theme || provider_icon || grid || native_place_icon) && request_shell_icon {
                shell_app.update(cx, |this, _cx| {
                    if icon_name == "seafile" && !native_place_icon {
                        this.request_seafile_icon(&shell_path);
                    } else {
                        this.request_shell_thumbnail_or_icon(&shell_path);
                    }
                });
            }
        })
        .on_prepaint_child(drag_hover_recorder_with_drop(
            hover_id,
            DragHoverKind::Folder,
            DragHoverCommand::NavigatePath(path.clone()),
            DragHoverDropCommand::TransferTo(path.clone()),
            &app,
        ))
        .on_drop::<DraggedFiles>(move |d, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                return;
            }
            let paths = d.paths.clone();
            drop_app.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path.clone()),
                    paths,
                    true,
                );
                cx.notify();
            });
        })
        .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
            if !is_sidebar_drop_allowed(&drop_app_external, window.mouse_position(), cx) {
                return;
            }
            let paths = paths.paths().to_vec();
            drop_app_external.update(cx, |this, cx| {
                this.execute_drag_hover_drop_command(
                    DragHoverDropCommand::TransferTo(drop_path_external.clone()),
                    paths,
                    false,
                );
                cx.notify();
            });
        })
        .on_click(move |_ev, _window, cx| {
            let path = path.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate(tile, path);
                cx.notify();
            });
        })
        .on_mouse_down(MouseButton::Right, move |ev, window, cx| {
            if is_place || provider_icon { return; }
            ctx_app.update(cx, |this, cx| {
                this.open_ctx_menu(vec![ctx_path.clone()], ev.position, window, cx);
                cx.notify();
            });
            cx.stop_propagation();
        })
        .map(move |row| {
            if let Some(cloud) = cloud {
                row.context_menu(move |menu, _, _| cloud_menu(menu, &place_app, &cloud, &cloud_path)).into_any_element()
            } else if is_place {
                row.context_menu(move |menu, _, _| crate::ui::sidebar_places::menu_for_entry(menu, &place_app, place_key.clone(), false)).into_any_element()
            } else { row.into_any_element() }
        })
}

/// Like `nav_row` but navigates to an arbitrary `Location` (for virtual places
/// like RecycleBin that have no real `PathBuf`).
fn virtual_nav_row(
    id: SharedString,
    label: String,
    icon_name: &'static str,
    loc: Location,
    shell_tex: Option<Arc<gpui::RenderImage>>,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    active: bool,
    grid: bool,
) -> impl IntoElement {
    let SidebarStyle {
        hover,
        active_bg,
        fg,
        windows_theme,
        ..
    } = style;
    let place_app = app.clone();
    let app = app.clone();
    let hover_id = DragHoverId::Sidebar(id.to_string());
    let recycle_icon_app = app.clone();
    let request_recycle_icon = loc == Location::RecycleBin;
    let content = if active { style.active_fg } else { fg };
    let icon_color = if active {
        style.active_fg
    } else {
        hsla(
            fg.hue.into_positive_degrees() / 360.0,
            fg.saturation,
            fg.lightness,
            0.85,
        )
    };
    h_flex()
        .id(id)
        .w_full()
        .h(crate::ui::rem_px(if windows_theme { 28.0 } else { 24.0 }))
        .when(grid, |row| row.w(crate::ui::rem_px(66.0)).max_w_full().h(crate::ui::rem_px(62.0)).flex_none().flex_col().gap_1())
        .block_mouse_except_scroll()
        .px_2().when(grid, |row| row.px_1())
        .gap(crate::ui::rem_px(if windows_theme { 10.0 } else { 8.0 }))
        .items_center()
        .when(grid && loc == Location::ThisPc, |row| row.items_stretch())
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(content)
        .when(active, |s| {
            s.bg(active_bg).font_weight(gpui::FontWeight::MEDIUM)
        })
        .when(!active, |s| s.hover(|h| h.bg(hover)))
        .child(if loc == Location::RecycleBin {
            crate::ui::sidebar_feedback::RecycleIcon { app: app.clone(), texture: shell_tex, color: icon_color, windows: windows_theme, size: if grid { 28.0 } else if windows_theme { 18.0 } else { 16.0 } }.into_any_element()
        } else {
            let ink = RowInk::new(label.clone(), icon_or_texture(ph_icon(icon_name), shell_tex, icon_color), content, windows_theme);
            if grid { ink.stacked() } else { ink }.into_element().into_any_element()
        })
        .when(loc == Location::ThisPc, |row| {
            let pc = app.clone();
            row.on_prepaint_child(move |_, _, cx| {
                #[cfg(windows)]
                pc.update(cx, |this, _| this.request_this_pc_icon());
            })
        })
        .when(request_recycle_icon, |row| {
            row.on_prepaint_child(move |_bounds, _window, cx| {
                recycle_icon_app.update(cx, |this, _cx| {
                    this.request_recycle_bin_status(false);
                    if windows_theme || grid { this.request_shell_recycle_bin_icon(); }
                });
            })
        })
        .when(request_recycle_icon, |row| row.child(if grid {
            div().w_full().text_size(crate::ui::rem_px(crate::ui::typography::UI_COMPACT)).text_center().truncate().child(label).into_any_element()
        } else {
            RowInk::new(label, RowIcon::None, content, windows_theme).into_element().into_any_element()
        }))
        .map(|row| {
            // Recycle Bin row doubles as a drop target (drop = send to trash).
            if loc == Location::RecycleBin {
                row.on_prepaint_child(drag_hover_recorder_with_drop(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::NavigateLocation(loc.clone()),
                    DragHoverDropCommand::TrashPaths,
                    &app,
                ))
            } else {
                row.on_prepaint_child(drag_hover_recorder(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::NavigateLocation(loc.clone()),
                    &app,
                ))
            }
        })
        .on_click(move |_ev, _window, cx| {
            let loc = loc.clone();
            app.update(cx, |this, cx| {
                let tile = this.state.focused_tile;
                this.navigate_to(tile, loc, NavKind::Push);
                cx.notify();
            });
        })
        .context_menu(move |menu, _, _| {
            crate::ui::sidebar_places::menu_for_entry(menu, &place_app, (if request_recycle_icon { "recycle-bin" } else { "this-pc" }).into(), false)
        })
}

fn cloud_menu(menu: PopupMenu, app: &Entity<FldrApp>, label: &CloudLabel, path: &std::path::Path) -> PopupMenu {
    let menu = label.menu(menu, app);
    let app = app.clone();
    let path = path.to_path_buf();
    menu.separator().item(PopupMenuItem::new("Folder actions…").on_click(move |_, window, cx| {
        app.update(cx, |app, cx| {
            app.open_ctx_menu(vec![path.clone()], window.mouse_position(), window, cx);
            cx.notify();
        });
    }))
}

#[cfg(feature = "provider-host")]
fn remote_sidebar_label(remote: &fldr_model::cloud_model::CloudRemote, app: &FldrApp) -> CloudLabel {
    CloudLabel::new(app, format!("remote:{}", remote.id), &remote.name, remote.kind.label())
}

#[cfg(feature = "provider-host")]
fn remote_sidebar_icon(kind: &fldr_model::cloud_model::RemoteKind) -> FldrIcon {
    use fldr_model::cloud_model::RemoteKind;
    match kind {
        RemoteKind::GoogleDrive => FldrIcon::GoogleDrive,
        RemoteKind::OneDrive => FldrIcon::OneDrive,
        _ => FldrIcon::GlobeSimple,
    }
}

/// Row for a configured cloud remote. Status label on the right; click opens access/mount.
#[cfg(feature = "provider-host")]
fn cloud_remote_row(
    remote: fldr_model::cloud_model::CloudRemote,
    label: CloudLabel,
    app: &Entity<FldrApp>,
    style: SidebarStyle,
    connected: bool,
) -> impl IntoElement {
    let SidebarStyle {
        hover, fg, muted, ..
    } = style;
    use crate::app::cloud::CloudAction;
    use crate::input::action::Action;
    use fldr_model::cloud_model::RemoteStatus;

    let id = remote.id.clone();
    let name = label.name.clone();
    let status = remote.status.clone();
    let ftp = remote.kind.is_ftp();
    let connection_app = app.clone();
    let tooltip = label.tooltip.clone();
    let provider_icon = remote_sidebar_icon(&remote.kind);

    let (status_label, status_color): (Option<String>, Option<Hsla>) = match &status {
        RemoteStatus::Idle => (None, None),
        RemoteStatus::Connecting => (
            Some(rust_i18n::t!("cloud_status_connecting").to_string()),
            Some(muted),
        ),
        RemoteStatus::Mounting => (
            Some(rust_i18n::t!("cloud_status_mounting").to_string()),
            Some(muted),
        ),
        RemoteStatus::Mounted(_) => (
            Some(rust_i18n::t!("cloud_status_mounted").to_string()),
            Some(hsla(120. / 360., 0.55, 0.45, 1.0)),
        ),
        // Browse fallback: neutral badge, not an error. Click still opens Access tab.
        RemoteStatus::BrowseFallback(_) => (
            Some(rust_i18n::t!("cloud_status_browse").to_string()),
            Some(muted),
        ),
        RemoteStatus::Error(_) => (
            Some(rust_i18n::t!("cloud_status_error").to_string()),
            Some(hsla(0., 0.70, 0.55, 1.0)),
        ),
    };

    let is_mounted = matches!(status, RemoteStatus::Mounted(_));
    // Mounted remotes use their filesystem path; Access remotes upload to root.
    let mount_path = match &status {
        RemoteStatus::Mounted(p) => Some(p.clone()),
        _ => None,
    };
    let is_busy = matches!(status, RemoteStatus::Connecting | RemoteStatus::Mounting);
    let drop_dest = (!is_busy && (!ftp || connected))
        .then(|| mount_path.clone().unwrap_or_else(|| crate::app::cloud::remote_sentinel(&id, "")));
    let hover_action = if is_busy || (ftp && !connected) {
        None
    } else if is_mounted {
        Some(Action::Cloud(CloudAction::OpenMount(id.clone())))
    } else {
        Some(Action::Cloud(CloudAction::OpenAccess(id.clone())))
    };
    let hover_id = DragHoverId::Sidebar(format!("cloud-remote-{id}"));
    let icon_color = hsla(
        fg.hue.into_positive_degrees() / 360.0,
        fg.saturation,
        fg.lightness,
        0.85,
    );
    let app = app.clone();

    h_flex()
        .id(SharedString::from(format!("cloud-remote-{id}")))
        .block_mouse_except_scroll()
        .w_full()
        .h(crate::ui::rem_px(24.))
        .px_2()
        .gap(crate::ui::rem_px(8.))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(fg)
        .when(!is_busy, |s| s.hover(|h| h.bg(hover)))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .child(RowInk::new(name, RowIcon::Theme(provider_icon, icon_color), fg, style.windows_theme)
            .detail(status_label.unwrap_or_default(), status_color.unwrap_or(muted), false).into_element())
        .when_some(hover_action.clone(), |row, action| {
            match drop_dest.clone() {
                Some(dest) => row.on_prepaint_child(drag_hover_recorder_with_drop(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::Process(action),
                    DragHoverDropCommand::TransferTo(dest),
                    &app,
                )),
                None => row.on_prepaint_child(drag_hover_recorder(
                    hover_id,
                    DragHoverKind::Nav,
                    DragHoverCommand::Process(action),
                    &app,
                )),
            }
        })
        .when_some(drop_dest.clone(), |row, dest| {
            let drop_dest = dest.clone();
            let drop_dest_ext = dest;
            let drop_app = app.clone();
            let drop_app_ext = app.clone();
            row.on_drop::<DraggedFiles>(move |d, window, cx| {
                if !is_sidebar_drop_allowed(&drop_app, window.mouse_position(), cx) {
                    return;
                }
                let paths = d.paths.clone();
                drop_app.update(cx, |this, cx| {
                    this.execute_drag_hover_drop_command(
                        DragHoverDropCommand::TransferTo(drop_dest.clone()),
                        paths,
                        true,
                    );
                    cx.notify();
                });
            })
            .on_drop::<gpui::ExternalPaths>(move |paths, window, cx| {
                if !is_sidebar_drop_allowed(&drop_app_ext, window.mouse_position(), cx) {
                    return;
                }
                let paths = paths.paths().to_vec();
                drop_app_ext.update(cx, |this, cx| {
                    this.execute_drag_hover_drop_command(
                        DragHoverDropCommand::TransferTo(drop_dest_ext.clone()),
                        paths,
                        false,
                    );
                    cx.notify();
                });
            })
        })
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            if is_busy {
                return;
            }
            let action = if is_mounted {
                Action::Cloud(CloudAction::OpenMount(id.clone()))
            } else {
                Action::Cloud(CloudAction::OpenAccess(id.clone()))
            };
            app.update(cx, |this, cx| {
                this.process_actions(vec![action]);
                cx.notify();
            });
        })
        .context_menu({
            let id2 = remote.id.clone();
            let is_browse_fallback = matches!(status, RemoteStatus::BrowseFallback(_));
            move |menu, _window, _cx| {
                let menu = if ftp {
                    ftp_connection_menu(menu, &connection_app, id2.clone(), connected)
                } else { menu };
                let menu = label.menu(menu, &connection_app)
                    .menu(
                        rust_i18n::t!("cloud_ctx_remove"),
                        Box::new(RemoveCloudRemote { id: id2.clone() }),
                    );
                #[cfg(windows)]
                if is_browse_fallback {
                    return menu.menu(
                        rust_i18n::t!("cloud_ctx_install_winfsp"),
                        Box::new(InstallWinFspForRemote { id: id2.clone() }),
                    );
                }
                menu
            }
        })
}

#[cfg(feature = "provider-host")]
fn ftp_connection_menu(menu: PopupMenu, app: &Entity<FldrApp>, id: String, connected: bool) -> PopupMenu {
    use crate::app::cloud::CloudAction;
    let app = app.clone();
    menu.item(PopupMenuItem::new(if connected { "Disconnect" } else { "Connect" })
        .on_click(move |_, _, cx| app.update(cx, |app, cx| {
            let action = if connected { CloudAction::DisconnectFtp(id.clone()) } else { CloudAction::OpenAccess(id.clone()) };
            app.process_actions([Action::Cloud(action)]);
            app.flush_dirty_panes(cx);
            cx.notify();
        })))
}

/// Always-visible "+ Add cloud drive" row that incites the user to connect.
#[cfg(feature = "provider-host")]
fn add_cloud_row(app: &Entity<FldrApp>, hover: Hsla, muted: Hsla, fg: Hsla) -> impl IntoElement {
    use crate::app::cloud::CloudAction;
    use crate::input::action::Action;

    let app = app.clone();
    let icon_color = hsla(
        muted.hue.into_positive_degrees() / 360.0,
        muted.saturation,
        muted.lightness,
        0.7,
    );
    h_flex()
        .id("cloud-add-row")
        .block_mouse_except_scroll()
        .w_full()
        .h(crate::ui::rem_px(24.))
        .px_2()
        .gap(crate::ui::rem_px(8.))
        .items_center()
        .rounded(px(7.))
        .cursor_pointer()
        .text_color(muted)
        .hover(|s| s.bg(hover).text_color(fg))
        .child(RowInk::new(rust_i18n::t!("cloud_add_remote").to_string(), RowIcon::Theme(FldrIcon::Cloud, icon_color), muted, false).into_element())
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            app.update(cx, |this, cx| {
                this.process_actions(vec![Action::Cloud(CloudAction::ShowAddFtpDialog)]);
                cx.notify();
            });
        })
}

fn is_unc_path(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

pub(crate) fn drive_display_label(path: &std::path::Path, label: &str) -> String {
    let root = path.to_string_lossy();
    let bytes = root.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = &root[..2];
        if label.to_ascii_lowercase().starts_with(&letter.to_ascii_lowercase()) { label.to_string() }
        else { format!("{letter} {label}") }
    } else { label.to_string() }
}

fn protocol_ink(protocol:&str,name:&str,style:SidebarStyle,collapsed:bool)->AnyElement{
    h_flex().gap_2().overflow_hidden().text_color(style.fg)
        .child(gpui::svg().path(format!("icons/{protocol}.svg")).w(px(32.)).h(px(14.)).flex_shrink_0().text_color(style.fg))
        .when(!collapsed,|row|row.child(div().truncate().child(name.to_owned()))).into_any_element()
}
fn native_row(p:fldr_model::network::Profile,current:Option<&Location>,app:&Entity<FldrApp>,style:SidebarStyle,collapsed:bool)->AnyElement{
    use super::network::Target;
    let active=matches!(current,Some(Location::Network(id,_)) if *id==p.id);
    let label=p.name.clone();
    let menu_app=app.clone();let click_app=app.clone();let click_p=p.clone();
    h_flex().id(SharedString::from(format!("native-{}",p.id.0))).w_full().h(crate::ui::rem_px(if collapsed{32.}else{25.}))
        .items_center().rounded(px(7.)).cursor_pointer()
        .when(collapsed,|r|r.justify_center()).when(!collapsed,|r|r.px_2()).when(active,|r|r.bg(style.active_bg))
        .hover(move|r|r.bg(style.hover)).child(protocol_ink(p.protocol.label(),&label,style,collapsed))
        .tooltip(move|w,cx|Tooltip::new(label.clone()).build(w,cx))
        .on_click(move|_,w,cx|click_app.update(cx,|a,cx|a.open_network(click_p.clone(),click_p.initial.clone(),Target::Here,None,w,cx)))
        .context_menu(move|mut menu,_,_|{
            for (n,label) in ["Connect","Open in new tab","Open in other pane","Disconnect","Edit","Remove"].into_iter().enumerate(){
                let p=p.clone();let app=menu_app.clone();
                menu=menu.item(gpui_component::menu::PopupMenuItem::new(label).on_click(move|_,w,cx|app.update(cx,|a,cx|match n{
                    3=>a.disconnect_network(&p.id,cx),4=>a.edit_native(p.clone(),Target::Here,None,w,cx),5=>a.remove_native(p.clone(),cx),
                    _=>a.open_network(p.clone(),p.initial.clone(),[Target::Here,Target::Tab,Target::Other][n],None,w,cx),
                })));
            }
            menu
        }).into_any_element()
}
