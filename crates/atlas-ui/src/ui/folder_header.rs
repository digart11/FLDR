use crate::{app::App, ui::icons::{theme_icon, is_windows_theme, AtlasIcon}};
use atlas_model::{location::Location, pane::TabId, tab::{FolderSummary, LoadState}};
use gpui::{prelude::*, div, px, relative, rgb, AnyElement, Context, MouseButton, SharedString};
use gpui::ColorExt;
use gpui_component::{h_flex, v_flex, ActiveTheme};

const CATEGORIES: [(&str, u32); 9] = [
    ("Folders", 0xe5a335), ("Images", 0x349fde), ("Videos", 0x936fe3),
    ("Audio", 0xe66b99), ("Documents", 0x38b996), ("Archives", 0xd48042),
    ("Code", 0x6caf48), ("Executables", 0xdc5c55), ("Other", 0x8996a7),
];

impl App {
    pub(crate) fn set_folder_header(&mut self, enabled: bool) {
        self.state.settings.folder_header = enabled;
        let mut refresh = Vec::new();
        for (&id, ts) in &mut self.state.tab_states {
            ts.set_category(None);
            ts.hidden_override = None;
            self.dirty_panes.insert(id);
            if let Some(atlas_model::layout_tree::Tile::Pane(data)) = self.state.pane_tree.tiles.get(id) {
                if matches!(data.location, Location::Directory(_)) && !data.is_branch_view
                    && !(ts.search.active && ts.search.recursive) && ts.load_state != LoadState::NotLoaded {
                    refresh.push(id);
                }
            }
        }
        self.reset_network_headers();
        self.refresh_tabs(refresh);
        atlas_core::util::config::save_settings(&self.state.settings);
    }

    pub(crate) fn directory_header(&mut self, pane: TabId, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.state.settings.folder_header { return None; }
        let data = self.tab_data_for(pane)?;
        if data.is_branch_view {
            return None;
        }
        let (name, size) = match &data.location {
            Location::Directory(path) => {
                let size = match self.context_info.stats.cell(path, std::time::Instant::now()) {
                    atlas_model::folder_stats::SizeCell::Exact(bytes) =>
                        Some(atlas_core::util::display::format_size(bytes)),
                    _ => None,
                };
                (path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned(), size)
            }
            #[cfg(feature = "provider-host")]
            Location::Remote { path, .. } => (path.rsplit('/').next().filter(|v| !v.is_empty()).unwrap_or("/").into(), None),
            _ => return None,
        };
        let ts = self.state.tab_states.get_mut(&pane)?;
        if ts.load_state != LoadState::Loaded || (ts.search.active && ts.search.recursive) { return None; }
        if ts.entries.len() + ts.omitted.len() >= 4096 && !ts.summary_ready() {
            let (op, version) = (ts.last_nav_op_id, ts.entries_version);
            if ts.pending_summary.is_none() {
                ts.pending_summary = Some((op, version));
                let (entries, omitted, tx) = (ts.entries.clone(), ts.omitted.clone(), self.tx.clone());
                self.rt.spawn_blocking(move || {
                    let summary = FolderSummary::from_listing(&entries, &omitted);
                    let _ = tx.send(atlas_model::app_state::BgResult::FolderSummaryReady {
                        tab: pane, op, version, summary,
                    });
                });
            }
            return None;
        }
        let summary = ts.folder_summary();
        Some(self.folder_strip(pane, name, size, summary, cx))
    }

    pub(crate) fn folder_strip(&self, pane: TabId, name: String, size: Option<String>,
        summary: FolderSummary, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (fg, muted, accent, border) = (t.foreground, t.muted_foreground, t.accent, t.border);
        let ts = &self.state.tab_states[&pane];
        let op = ts.last_nav_op_id;
        let active = ts.category;
        let network = self.tab_data_for(pane).is_some_and(|d| matches!(d.location, Location::Network(..)));
        let showing = ts.hidden_override.unwrap_or(network || self.state.settings.show_hidden);
        let total: usize = summary.counts.iter().sum();
        let dirs = summary.counts[0];
        let files = total - dirs;
        let detail = format!("{dirs} folder{} · {files} file{}{}",
            if dirs == 1 { "" } else { "s" }, if files == 1 { "" } else { "s" },
            size.map_or_else(String::new, |v| format!(" · {v}")));
        let windows = is_windows_theme(&self.state.profiles.active().theme);
        let mut controls = h_flex().id(("folder-categories", pane.0)).gap_1()
            .flex_none().whitespace_nowrap();
        let mut bar = h_flex().w_full().flex_none().h(px(2.)).bg(border);
        for (id, (label, color)) in CATEGORIES.into_iter().enumerate() {
            let count = summary.counts[id];
            if count == 0 { continue; }
            let tint = gpui::rgb_to_hsla(rgb(color));
            bar = bar.child(div().flex_none().h_full().w(relative(count as f32 / total as f32)).bg(tint));
            controls = controls.child(h_flex().id(SharedString::from(format!("category-{}-{id}", pane.0)))
                .flex_none().gap_1().px_2().h(px(24.)).rounded_md().border_1()
                .border_color(if active == Some(id) { tint } else { border })
                .when(active == Some(id), |el| el.bg(tint.opacity(0.16)))
                .cursor_pointer().hover(move |el| el.bg(tint.opacity(0.2)))
                .child(div().size(px(6.)).rounded_full().bg(tint))
                .child(format!("{label} {count}"))
                .on_mouse_down(MouseButton::Left, cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.header_click(pane, op, Some(id), cx);
                })));
        }
        let hidden = summary.hidden_files + summary.hidden_dirs;
        let row = h_flex().h(px(42.)).w_full().min_w_0().overflow_hidden().gap_2().px_2()
            .text_xs().text_color(fg).whitespace_nowrap()
            .child(theme_icon(AtlasIcon::Folder, 18., fg, windows))
            .child(v_flex().flex_1().min_w(px(115.)).overflow_hidden()
                .child(div().truncate().font_weight(gpui::FontWeight::SEMIBOLD).child(name))
                .child(div().truncate().text_color(muted).child(detail)))
            .when(active.is_some(), |el| el.child(div().id(("category-all", pane.0)).flex_none()
                .cursor_pointer().rounded_md().px_1().bg(accent).text_color(t.accent_foreground)
                .child(format!("{} ×", active.map_or("All", |id| CATEGORIES[id].0)))
                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Show all categories").build(window, cx))
                .on_mouse_down(MouseButton::Left, cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.header_click(pane, op, active, cx);
                }))))
            .when(hidden > 0, |el| el.child(h_flex().id(("folder-hidden", pane.0)).flex_none()
                .cursor_pointer().gap_1().rounded_md().px_1().h(px(24.))
                .when(showing, |el| el.bg(fg.opacity(0.12)))
                .child(theme_icon(AtlasIcon::Eye, 14., fg, windows)).child(hidden.to_string())
                .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(format!(
                    "{} hidden files · {} hidden folders · System items excluded",
                    summary.hidden_files, summary.hidden_dirs)).build(window, cx))
                .on_mouse_down(MouseButton::Left, cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.header_click(pane, op, None, cx);
                }))))
            .child(CategoryStrip { pane, controls: controls.into_any_element() });
        v_flex().flex_none().h(px(44.)).w_full().min_w_0().bg(fg.opacity(0.035))
            .child(row).child(bar).into_any_element()
    }

    pub(super) fn header_click(&mut self, pane: TabId, op: u64, category: Option<usize>, cx: &mut Context<Self>) {
        if !self.state.settings.folder_header { return; }
        let network = self.tab_data_for(pane).is_some_and(|d| matches!(d.location, Location::Network(..)));
        let Some(ts) = self.state.tab_states.get_mut(&pane).filter(|ts| ts.last_nav_op_id == op) else { return };
        if let Some(id) = category {
            ts.set_category((ts.category != Some(id)).then_some(id));
        } else {
            ts.hidden_override = Some(!ts.hidden_override.unwrap_or(network || self.state.settings.show_hidden));
            ts.selection.clear();
        }
        if let Some(first) = ts.miller.columns.first_mut() {
            first.selection.clear();
            ts.miller.columns.truncate(1);
            ts.miller.focused = 0;
        }
        self.rubber = None;
        self.file_filter_projections.remove(&pane);
        self.state.clear_preview(pane);
        self.activate_tab(pane);
        if !self.project_network_header(pane) && category.is_none() {
            let global = self.state.settings.show_hidden;
            self.mutate_tab(pane, |ts| {
                let mut rows = ts.entries.to_vec();
                rows.append(&mut ts.omitted);
                ts.partition_hidden(&mut rows, global);
                ts.set_entries(rows.into());
            });
            if let Some(data) = self.tab_data_for(pane) {
                let order = (data.sort_col.clone(), data.sort_dir.clone(), data.folder_order);
                self.resort_entries_in_place(pane, &order.0, &order.1, order.2);
            }
        }
        self.notify_pane(pane, cx);
        cx.notify();
    }
}

#[derive(gpui::IntoElement)]
struct CategoryStrip {
    pane: TabId,
    controls: AnyElement,
}

impl gpui::RenderOnce for CategoryStrip {
    fn render(self, window: &mut gpui::Window, cx: &mut gpui::App) -> impl IntoElement {
        let state = window.use_keyed_state(SharedString::from(format!("folder-scroll-{}", self.pane.0)),
            cx, |_, _| gpui::ScrollHandle::new());
        let scroll = state.read(cx).clone();
        div().id(("header-overflow", self.pane.0)).min_w_0().overflow_x_scroll()
            .track_scroll(&scroll).child(self.controls)
            .on_scroll_wheel(move |event, window, cx| {
                let delta = event.delta.pixel_delta(window.line_height());
                if delta.x == px(0.) && delta.y != px(0.) {
                    let mut offset = scroll.offset();
                    offset.x -= delta.y;
                    scroll.set_offset(offset);
                    window.refresh();
                    cx.stop_propagation();
                }
            })
    }
}
