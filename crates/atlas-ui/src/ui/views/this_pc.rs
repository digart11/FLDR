//! This PC keeps drive selection outside the filesystem operation selection.
use crate::app::App;
use crate::ui::{rem_px, root::pane_bounds_recorder, sidebar::drive_icon};
use atlas_core::fs::mounts::list_drives;
use atlas_core::util::display::format_size;
use atlas_model::{location::Location, pane::TabId, settings::PcView};
use gpui::prelude::*;
use gpui::{
    div, img, px, AnyElement, Bounds, ColorExt as _, Context, MouseButton, MouseDownEvent, Pixels,
    ScrollHandle, SharedString, Window,
};
use gpui_component::{h_flex, v_flex, ActiveTheme, ElementExt};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

#[derive(Default)]
pub(crate) struct PcPane {
    selection: Option<PathBuf>,
    scroll: ScrollHandle,
    items: Rc<RefCell<Vec<(PathBuf, Bounds<Pixels>)>>>,
}

impl App {
    pub(crate) fn is_pc_pane(&self, pane: TabId) -> bool {
        self.tab_data_for(pane)
            .is_some_and(|tab| tab.location == Location::ThisPc)
    }

    pub(crate) fn pc_selection(&self, pane: TabId) -> Option<PathBuf> {
        self.pc_panes.get(&pane)?.selection.clone()
    }

    pub(crate) fn set_pc_view(&mut self, mode: PcView) {
        if self.state.settings.pc_view == mode {
            return;
        }
        self.state.settings.pc_view = mode;
        self.commit_settings();
        for (&id, pane) in &self.pc_panes {
            pane.scroll.set_offset(Default::default());
            self.dirty_panes.insert(id);
        }
    }

    fn pc_mouse(
        &mut self,
        pane: TabId,
        root: Option<PathBuf>,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.activate_tab(pane);
        self.delete_owner = atlas_model::places::DeleteOwner::Content;
        window.focus(&self.focus_handle, cx);
        self.pc_panes.entry(pane).or_default().selection = root.clone();
        if ev.button == MouseButton::Right {
            if let Some(path) = root {
                self.open_ctx_menu(vec![path], ev.position, window, cx);
            } else {
                self.open_background_ctx_menu(None, ev.position, window, cx);
            }
        } else if ev.click_count == 2 {
            if let Some(path) = root {
                self.navigate(pane, path);
            }
        }
        self.notify_pane(pane, cx);
        cx.notify();
    }

    pub(crate) fn handle_pc_key(&mut self, key: &str) -> bool {
        let id = self.state.focused_tile;
        if !self.is_pc_pane(id) {
            return false;
        }
        if key == "enter" {
            self.open_cursor();
            return true;
        }
        let Some(pane) = self.pc_panes.get_mut(&id) else {
            return false;
        };
        if key == "escape" {
            return pane.selection.take().is_some();
        }
        if !matches!(
            key,
            "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
        ) {
            return false;
        }
        // Use the actual wrapped rows, including partial rows and section breaks.
        let items = pane.items.borrow();
        if items.is_empty() {
            return true;
        }
        let last = items.len() - 1;
        let current = items
            .iter()
            .position(|(path, _)| Some(path) == pane.selection.as_ref());
        let viewport = pane.scroll.bounds();
        let next = match (key, current) {
            ("home", _) => 0,
            ("end", _) => last,
            (_, None) => 0,
            ("left", Some(i)) => i.saturating_sub(1),
            ("right", Some(i)) => (i + 1).min(last),
            (_, Some(i)) => {
                let center = items[i].1.center();
                let down = matches!(key, "down" | "pagedown");
                let distance = if matches!(key, "pageup" | "pagedown") {
                    viewport.size.height
                } else {
                    px(0.)
                };
                items
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, b))| {
                        if down {
                            b.center().y > center.y
                        } else {
                            b.center().y < center.y
                        }
                    })
                    .min_by_key(|(_, (_, b))| {
                        let point = b.center();
                        (
                            ((point.y - center.y).abs() - distance).abs(),
                            (point.x - center.x).abs(),
                        )
                    })
                    .map_or(i, |(index, _)| index)
            }
        };
        let (path, bounds) = &items[next];
        pane.selection = Some(path.clone());
        let mut offset = pane.scroll.offset();
        if bounds.top() < viewport.top() {
            offset.y += viewport.top() - bounds.top();
        } else if bounds.bottom() > viewport.bottom() {
            offset.y -= bounds.bottom() - viewport.bottom();
        }
        pane.scroll.set_offset(offset);
        true
    }

    pub(crate) fn render_this_pc(&mut self, pane: TabId, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity();
        let theme = cx.theme();
        let (fg, muted, hover) = (theme.foreground, theme.muted_foreground, theme.list_active);
        let crumbs =
            self.render_crumb_strip(pane, &view, fg, muted, theme.border, theme.secondary, cx);
        let windows = crate::ui::icons::is_windows_theme(&self.state.profiles.active().theme);
        let drives = list_drives();
        let mode = self.state.settings.pc_view;
        let (accent, _) =
            self.selection_colors(pane, theme.accent, theme.accent_foreground, fg, muted);
        let selected_bg = self.file_selection_background(accent);
        self.pc_panes
            .retain(|id, _| self.state.tab_states.contains_key(id));
        let state = self.pc_panes.entry(pane).or_default();
        if state
            .selection
            .as_ref()
            .is_some_and(|root| !drives.iter().any(|d| &d.mount_point == root))
        {
            state.selection = None;
        }
        let selected = state.selection.clone();
        let scroll = state.scroll.clone();
        let items = Rc::new(RefCell::new(Vec::new()));
        state.items = items.clone();
        // The cache refreshes off-thread. Only invalidate PC panes on snapshot changes.
        if !self.watching_pc_drives {
            self.watching_pc_drives = true;
            let mut previous = drives.clone();
            cx.spawn(async move |this, cx| loop {
                smol::Timer::after(std::time::Duration::from_millis(if previous.is_empty() {
                    250
                } else {
                    1500
                }))
                .await;
                let watching = this
                    .update(cx, |app, cx| {
                        let panes: Vec<_> = app
                            .state
                            .pane_tree
                            .visible_panes()
                            .into_iter()
                            .filter(|id| {
                                app.tab_data_for(*id).is_some_and(|tab| {
                                    tab.location == atlas_model::location::Location::ThisPc
                                })
                            })
                            .collect();
                        app.watching_pc_drives = !panes.is_empty();
                        if app.watching_pc_drives {
                            let next = list_drives();
                            if next != previous {
                                previous = next;
                                app.dirty_panes.extend(panes);
                                cx.notify();
                            }
                        }
                        app.watching_pc_drives
                    })
                    .unwrap_or(false);
                if !watching {
                    break;
                }
            })
            .detach();
        }
        let mut list = v_flex()
            .id(("pc-drives", pane.0))
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, ev, window, cx| app.pc_mouse(pane, None, ev, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |app, ev, window, cx| app.pc_mouse(pane, None, ev, window, cx)),
            )
            .p_2()
            .gap_1()
            .on_prepaint_child(pane_bounds_recorder(pane, &view));
        if drives.is_empty() {
            list = list.child(
                div()
                    .text_color(muted)
                    .child(rust_i18n::t!("sidebar_no_drives").to_string()),
            );
        }
        for network in [false, true] {
            let mut group = drives
                .iter()
                .filter(|drive| drive.is_network == network)
                .peekable();
            if group.peek().is_none() {
                continue;
            }
            let title = if network {
                rust_i18n::t!("pc_network")
            } else {
                rust_i18n::t!("pc_devices")
            };
            let mut tiles = h_flex().w_full().flex_wrap().items_start().gap(rem_px(4.));
            if mode == PcView::Details {
                tiles = tiles.child(
                    h_flex()
                        .w_full()
                        .px(rem_px(6.))
                        .gap(rem_px(8.))
                        .text_xs()
                        .text_color(muted)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(rust_i18n::t!("pc_name").into_owned()),
                        )
                        .child(detail_cell(rust_i18n::t!("pc_total").into_owned()))
                        .child(detail_cell(rust_i18n::t!("pc_free").into_owned())),
                );
            }
            for drive in group {
                let root = drive.mount_point.clone();
                #[cfg(windows)]
                self.request_shell_thumbnail_or_icon(&root);
                let size = match mode {
                    PcView::Tiles => 44.,
                    PcView::Icons => 48.,
                    _ => 20.,
                };
                let image = match self.grid_thumbnail(&root) {
                    Some(tex) => img(tex).size(rem_px(size)).flex_none().into_any_element(),
                    None => crate::ui::icons::theme_icon(drive_icon(drive), size, muted, windows),
                };
                let path = root.to_string_lossy();
                let letter = path.trim_end_matches('\\');
                let volume = drive.label.trim().trim_end_matches('\\');
                let label = if volume.is_empty() || volume.eq_ignore_ascii_case(letter) {
                    letter.to_owned()
                } else {
                    format!("{volume} ({letter})")
                };
                let tile = h_flex()
                    .id(SharedString::from(format!(
                        "pc-{}-{}",
                        pane.0,
                        root.display()
                    )))
                    .max_w(gpui::relative(1.))
                    .flex_none()
                    .px(rem_px(6.))
                    .gap(rem_px(8.))
                    .items_center()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_color(fg)
                    .when(selected.as_ref() == Some(&root), |s| s.bg(selected_bg))
                    .when(selected.as_ref() != Some(&root), |s| {
                        s.hover(move |s| s.bg(hover))
                    });
                let tile = match mode {
                    PcView::List => tile
                        .w_full()
                        .h(rem_px(28.))
                        .child(image)
                        .child(div().truncate().child(label)),
                    PcView::Details => {
                        let size_text = |bytes| {
                            if drive.total_bytes == 0 {
                                "—".to_owned()
                            } else {
                                format_size(bytes)
                            }
                        };
                        tile.w_full()
                            .h(rem_px(30.))
                            .child(image)
                            .child(div().flex_1().min_w(px(0.)).truncate().child(label))
                            .child(detail_cell(size_text(drive.total_bytes)))
                            .child(detail_cell(size_text(drive.available_bytes)))
                    }
                    PcView::Icons => tile
                        .flex_col()
                        .justify_center()
                        .gap(rem_px(3.))
                        .w(rem_px(128.))
                        .h(rem_px(86.))
                        .child(image)
                        .child(div().w_full().truncate().text_center().child(label)),
                    PcView::Tiles => {
                        let mut text = v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(rem_px(2.))
                            .child(div().truncate().text_color(fg).child(label));
                        let capacity = if drive.total_bytes > 0 {
                            let used = drive.used_fraction();
                            let fill = if used >= 0.90 {
                                gpui::hsla(0., 0.78, 0.53, 1.)
                            } else {
                                gpui::hsla(202. / 360., 0.91, 0.52, 1.)
                            };
                            text = text.child(
                                div()
                                    .w_full()
                                    .h(rem_px(11.))
                                    .overflow_hidden()
                                    .bg(fg.opacity(0.13))
                                    .border_1()
                                    .border_color(fg.opacity(0.28))
                                    .child(div().h_full().w(gpui::relative(used)).bg(fill)),
                            );
                            rust_i18n::t!(
                                "pc_capacity",
                                free = format_size(drive.available_bytes),
                                total = format_size(drive.total_bytes)
                            )
                            .to_string()
                        } else {
                            rust_i18n::t!("pc_unknown").to_string()
                        };
                        text = text.child(
                            div()
                                .truncate()
                                .text_color(muted)
                                .text_size(rem_px(12.))
                                .child(capacity),
                        );
                        tile.w(rem_px(248.)).h(rem_px(58.)).child(image).child(text)
                    }
                };
                let index = items.borrow().len();
                items.borrow_mut().push((root.clone(), Bounds::default()));
                let geometry = items.clone();
                let left = root.clone();
                tiles = tiles.child(
                    tile.on_prepaint_child(move |bounds, _, _| {
                        geometry.borrow_mut()[index].1 = bounds
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |app, ev, window, cx| {
                            app.pc_mouse(pane, Some(left.clone()), ev, window, cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |app, ev, window, cx| {
                            app.pc_mouse(pane, Some(root.clone()), ev, window, cx)
                        }),
                    ),
                );
            }
            list = list.child(
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .gap(rem_px(4.))
                    .pb(rem_px(6.))
                    .child(div().text_color(fg).child(title.to_string()))
                    .child(tiles),
            );
        }
        v_flex()
            .size_full()
            .overflow_hidden()
            .child(crumbs)
            .child(list)
            .into_any_element()
    }
}

fn detail_cell(text: String) -> gpui::Div {
    div()
        .w(rem_px(96.))
        .max_w(gpui::relative(0.27))
        .truncate()
        .text_right()
        .child(text)
}
