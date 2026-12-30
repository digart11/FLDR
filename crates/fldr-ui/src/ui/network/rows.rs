use super::*;
use gpui_component::ElementExt;

#[derive(Clone)]
pub(crate) enum NetworkDrag {
    Remote(TabId, u64, usize),
}
impl Render for NetworkDrag {
    fn render(&mut self, _: &mut Window, c: &mut Context<Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .p_2()
            .bg(c.theme().popover)
            .text_color(c.theme().popover_foreground)
            .child("Transfer selection")
    }
}
// Both the header and the menu sort the same listing. Preserve selection
// by remote identity rather than the old row indices, without reconnecting.
fn sort_listing(l: &mut Listing, col: u8) {
    let selected: std::collections::HashSet<_> = l.selected.iter()
        .filter_map(|&i|l.rows.get(i).map(|e|e.path.clone())).collect();
    let anchor = l.rows.get(l.anchor).map(|e|e.path.clone());
    l.sort = (col, l.sort.0 == col && !l.sort.1);
    let filtered = !Arc::ptr_eq(&l.rows, &l.original);
    sort_rows(Arc::make_mut(&mut l.original).as_mut_slice(), l.sort);
    if filtered {
        sort_rows(Arc::make_mut(&mut l.rows).as_mut_slice(), l.sort);
    } else {
        l.rows = l.original.clone();
    }
    l.selected.clear();
    for (i,e) in l.rows.iter().enumerate() {
        if selected.contains(&e.path) { l.selected.insert(i); }
        if Some(&e.path)==anchor.as_ref() { l.anchor=i; }
    }
}

impl App {
    fn sort_network_column(&mut self, t: TabId, col: u8, c: &mut Context<Self>) {
        if let Some(l)=self.net.tabs.get_mut(&t).filter(|l|l.ready) {
            sort_listing(l,col);
            self.notify_pane(t,c);
            c.notify();
        }
    }

    pub(crate) fn network_drop(&mut self, t: TabId, drag: &NetworkDrag, c: &mut Context<Self>) {
        let Some(loc) = self.tab_data_for(t).map(|d| d.location.clone()) else {
            return;
        };
        match *drag {
            NetworkDrag::Remote(src, op, i) => {
                let Some(l) = self.net.tabs.get(&src).filter(|l| l.op == op) else {
                    return;
                };
                let Some(Location::Network(id, _)) =
                    self.tab_data_for(src).map(|d| d.location.clone())
                else {
                    return;
                };
                let entries = if l.selected.contains(&i) {
                    self.net.selected(src)
                } else {
                    l.rows.get(i).cloned().into_iter().collect()
                };
                match loc {
                    Location::Directory(p) => {
                        self.launch_network(id, Operation::Download(entries, p), c)
                    }
                    Location::Network(other, p) if other == id && src != t => {
                        self.launch_network(id, Operation::Move(entries, p), c)
                    }
                    _ => self.toast_error(
                        "Drop on a local folder or a different pane on the same server".into(),
                    ),
                }
            }
        }
    }
    pub(crate) fn render_network_pane(
        &mut self,
        t: TabId,
        id: ConnectionId,
        path: RemotePath,
        _w: &mut Window,
        c: &mut Context<Self>,
    ) -> AnyElement {
        let view = c.entity();
        let theme = c.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let border = theme.border;
        let mut body = v_flex()
            .id(("network", t.0))
            .on_prepaint_child(crate::ui::root::pane_bounds_recorder(t, &view))
            .when(cfg!(windows), |el| {
                el.on_prepaint_child(crate::ui::root::zone_recorder(t, &view))
            })
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .text_color(fg)
            .on_mouse_down(
                MouseButton::Left,
                c.listener(move |a, _, _, c| {
                    if a.state.focused_tile != t {
                        a.activate_tab(t);
                        c.notify();
                    }
                }),
            )
            .child(self.render_crumb_strip(t, &view, fg, muted, border, border, c));
        let Some(p) = self.network_profile(&id) else {
            return body.child("Connection removed").into_any_element();
        };
        if !self.net.tabs.contains_key(&t) {
            return body
                .child(
                    h_flex()
                        .p_2()
                        .child(format!("{} · Disconnected", p.name))
                        .child(button("Connect", c, move |a, w, c| {
                            a.activate_tab(t);
                            a.open_network(p.clone(), path.clone(), Target::Here, None, w, c);
                        })),
                )
                .into_any_element();
        }
        self.load_network(t, &id, &path, c);
        let l = &self.net.tabs[&t];
        let mut tools = h_flex().flex_wrap().text_xs().gap_1();
        for (label, cmd) in [
            ("Refresh", Command::Refresh),
            ("New folder", Command::New),
            ("Paste", Command::Paste),
            ("Transfers", Command::Transfers),
            ("Disconnect", Command::Disconnect),
        ] {
            if !matches!(
                cmd,
                Command::Refresh | Command::Disconnect | Command::Transfers
            ) && (!l.ready || l.error.is_some())
            {
                continue;
            }
            tools = tools.child(button(label, c, move |a, w, c| {
                a.command_network(t, cmd, w, c)
            }));
        }
        body = body.child(tools);
        if !l.ready {
            return body
                .child(div().p_2().child("Connecting…"))
                .into_any_element();
        }
        if let Some(error) = &l.error {
            body = body.child(div().p_2().child(error.message()));
            if let Failure::Trust(fp) = error {
                let fp = fp.clone();
                body=body.child(div().p_2().text_sm().child(format!("{}:{} · Confirm this fingerprint with the server owner before trusting it.\n{fp}",p.host,p.port)))
                    .child(button("Trust this host key",c,move|a,_,c|a.trust_network(t,p.clone(),fp.clone(),c)));
            } else {
                body = body.child(button("Edit connection", c, move |a, w, c| {
                    a.edit_native(p.clone(), Target::Here, Some(path.clone()), w, c)
                }));
            }
            return body.into_any_element();
        }
        if let Some(prompt) = &l.prompt {
            let mut bar = h_flex().gap_1().flex_wrap().text_xs();
            bar = match prompt {
                Prompt::Name(old, input) => bar
                    .child(
                        div()
                            .w(px(180.))
                            .child(crate::ui::text_input::bordered(input)),
                    )
                    .child(button(
                        if old.is_some() { "Rename" } else { "Create" },
                        c,
                        move |a, _, c| a.submit_prompt(t, c),
                    )),
            };
            body = body.child(bar.child(button("Cancel", c, move |a, _, c| {
                if let Some(l) = a.net.tabs.get_mut(&t) {
                    l.prompt = None;
                }
                a.notify_pane(t, c);
            })));
        }
        if self.state.settings.folder_header {
            if let Some(summary) = l.summary {
                body = body.child(self.folder_strip(t, self.network_label(&id, &path), None, summary, c));
            }
        }
        let mut header = h_flex().gap_1().text_color(muted);
        for (col, label) in [(0, "Name"), (1, "Size"), (2, "Modified")] {
            let arrow = if col != l.sort.0 {
                ""
            } else if l.sort.1 {
                " ↓"
            } else {
                " ↑"
            };
            header = header.child(button(format!("{label}{arrow}"), c, move |a, _, c| {
                a.sort_network_column(t,col,c);
            }));
        }
        let rows = l.rows.clone();
        let op = l.op;
        let mode = self
            .tab_data_for(t)
            .map(|d| d.view_mode.clone())
            .unwrap_or_default();
        let grid = mode == ViewMode::Grid;
        let details = !matches!(mode, ViewMode::List | ViewMode::Grid);
        let width = self
            .state
            .tab_states
            .get(&t)
            .map_or(400., |s| s.last_pane_width);
        let columns = if grid {
            ((width / 124.) as usize).max(1)
        } else {
            1
        };
        body =
            body.child(header.child(div().text_xs().child(format!(
                "{} / {}",
                l.selected.len(),
                rows.len()
            ))))
            .on_drop(c.listener(move |a, drag: &NetworkDrag, _, c| a.network_drop(t, drag, c)));
        let layout = Layout {
            cols: columns,
            height: if grid { 94. } else {
                (crate::ui::typography::row_height(24., self.state.settings.font_size)
                    * self.state.settings.global_zoom).max(28.)
            },
        };
        self.net.tabs.get_mut(&t).unwrap().layout = layout;
        let scroll = self.scroll_handle_for(t);
        let menu = view.clone();
        let menu_scroll = scroll.clone();
        let list = gpui::uniform_list(
            ("network-files", op),
            rows.len().div_ceil(columns),
            move |range, _, cx| {
                let a = view.read(cx);
                let Some(l) = a.net.tabs.get(&t).filter(|l| l.op == op) else {
                    return vec![];
                };
                let theme = cx.theme();
                let (accent, preferred) = a.selection_colors(
                    t,
                    theme.accent,
                    theme.accent_foreground,
                    theme.foreground,
                    theme.muted_foreground,
                );
                let ink = a.selection_surface(t, theme).foreground(accent, preferred);
                range
                    .map(|r| {
                        let mut line = h_flex().w_full().pl(px(GUTTER)).h(px(layout.height));
                        for i in r * columns..((r + 1) * columns).min(rows.len()) {
                            let e = &rows[i];
                            let name = e.path.name();
                            let selected = l.selected.contains(&i);
                            let settings = &a.state.settings;
                            let mut stripe = theme.foreground;
                            stripe.alpha = crate::ui::appearance_policy::stripe_alpha(
                                settings.alternating_row_strength,
                            );
                            let striped =
                                !grid && !selected && i % 2 == 1 && settings.alternating_row_colors;
                            let hover = if a.state.profiles.active().theme.ends_with(" Glass") {
                                {
                                    let mut color = theme.foreground;
                                    color.alpha = 0.065;
                                    color
                                }
                            } else {
                                theme.list_active
                            };
                            let left = view.clone();
                            let right = view.clone();
                            let kind = if e.link {
                                FileKind::Symlink
                            } else if e.directory {
                                FileKind::Dir
                            } else {
                                FileKind::File
                            };
                            // Measure only the shrink-wrapped content, not the whole name column.
                            let hit = std::rc::Rc::new(std::cell::Cell::new(None));
                            let measured = hit.clone();
                            let left_hit = hit.clone();
                            let content = div()
                                .id(("network-drag", i))
                                .flex().items_center().gap_2().min_w_0().max_w_full()
                                .when(grid, |d| d.flex_col())
                                .child(crate::ui::icons::file_type_icon(
                                    &kind,
                                    name.rsplit_once('.').map(|(_, ext)| ext),
                                    if grid { 36. } else { 17. },
                                ))
                                .child(div().min_w_0().max_w_full().truncate().text_size(a.file_text(false)).child(name.to_owned()))
                                .on_prepaint_child(move |bounds, _, _| measured.set(Some(bounds)))
                                .on_drag(NetworkDrag::Remote(t, op, i), |d, _, _, c| {
                                    c.new(|_| d.clone())
                                });
                            let cell = div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_2()
                                .id(("native-file", i))
                                .h_full()
                                .min_w_0()
                                .rounded_md()
                                .when(grid, |d| {
                                    d.flex_col()
                                        .justify_center()
                                        .w(gpui::relative(1. / columns as f32))
                                })
                                .when(!grid, |d| d.w_full())
                                .when(selected, |d| d.bg(accent).text_color(ink))
                                .when(striped, |d| d.bg(stripe))
                                .when(!selected, |d| d.hover(move |d| d.bg(hover)))
                                .child(if grid {
                                    content.into_any_element()
                                } else {
                                    h_flex().flex_1().min_w_0().child(content).into_any_element()
                                })
                                .when(details, |d| {
                                    let mut separator = theme.border;
                                    separator.alpha *=
                                        settings.detail_separator_strength.clamp(0., 1.);
                                    let rule = || div().h_full().w(px(1.)).bg(separator);
                                    d.when(settings.detail_column_separators, |d| d.child(rule()))
                                        .child(crate::ui::views::details::size_column(
                                            e.bytes, a.file_text(false), if selected { ink } else { muted },
                                        ).w(px(80. * settings.global_zoom)))
                                        .when(width > 420., |d| {
                                            d.child(
                                                div()
                                                    .when(settings.detail_column_separators, |d| {
                                                        d.border_l_1()
                                                            .border_color(separator)
                                                            .pl_2()
                                                    })
                                                    .text_size(a.file_text(false)).truncate()
                                                    .w(px(135.))
                                                    .child(
                                                        e.modified
                                                            .and_then(|s| u64::try_from(s).ok())
                                                            .and_then(|s| {
                                                                UNIX_EPOCH.checked_add(
                                                                    Duration::from_secs(s),
                                                                )
                                                            })
                                                            .map(format_date)
                                                            .unwrap_or_else(|| "—".into()),
                                                    ),
                                            )
                                        })
                                })
                                .on_mouse_down(MouseButton::Left, move |ev, w, c| {
                                    left.update(c, |a, c| {
                                        a.activate_tab(t);
                                        w.focus(&a.focus_handle, c);
                                        if !a.net.tabs.get(&t).is_some_and(|l| l.op == op) {
                                            return;
                                        }
                                        // Save the pre-click selection for Escape and additive sweeps.
                                        if ev.click_count == 1 && !left_hit.get().is_some_and(|b| b.contains(&ev.position)) {
                                            a.begin_rubber(t, ev.position, ev.modifiers.control || ev.modifiers.shift);
                                            if let Some(r) = a.rubber.as_mut() {
                                                r.row_click = Some(i);
                                            }
                                        }
                                        let Some(l) = a.net.tabs.get_mut(&t).filter(|l| l.op == op)
                                        else {
                                            return;
                                        };
                                        if ev.modifiers.shift {
                                            l.selected =
                                                (i.min(l.anchor)..=i.max(l.anchor)).collect();
                                        } else if ev.modifiers.control {
                                            if !l.selected.insert(i) {
                                                l.selected.remove(&i);
                                            }
                                            l.anchor = i;
                                        } else if !l.selected.contains(&i) || ev.click_count == 2 {
                                            l.selected = BTreeSet::from([i]);
                                            l.anchor = i;
                                        }
                                        if ev.click_count == 2 {
                                            a.command_network(t, Command::Open(Target::Here), w, c);
                                        }
                                        a.notify_pane(t, c);
                                        c.notify();
                                    })
                                })
                                .on_mouse_down(MouseButton::Right, move |ev, _, c| {
                                    right.update(c, |a, c| {
                                        a.net.right_press = hit.get().filter(|b| b.contains(&ev.position))
                                            .map(|_| (t, op, ev.position));
                                        a.activate_tab(t);
                                        if let Some(l) = a
                                            .net
                                            .tabs
                                            .get_mut(&t)
                                            .filter(|l| l.op == op && !l.selected.contains(&i))
                                        {
                                            l.selected = BTreeSet::from([i]);
                                            l.anchor = i;
                                        }
                                        a.notify_pane(t, c);
                                    })
                                });
                            line = line.child(cell);
                        }
                        line.into_any_element()
                    })
                    .collect()
            },
        )
        .track_scroll(&scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        let reserve = crate::ui::status_layout::clearance(width, _w, self.state.focused_tile == t);

        body.child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .w_full()
                .id(("network-browser-menu", t.0))
                .child(list)
                .on_mouse_down(
                    MouseButton::Left,
                    c.listener(move |a, ev: &gpui::MouseDownEvent, w, c| {
                        let Some(l) = a.net.tabs.get(&t).filter(|l| l.op == op) else {
                            return;
                        };
                        let base = scroll.0.borrow().base_handle.clone();
                        let b = base.bounds();
                        let p = ev.position - b.origin - base.offset();
                        if layout
                            .cell(f32::from(p.x), f32::from(p.y), f32::from(b.size.width))
                            .is_some_and(|i| i < l.rows.len())
                        {
                            return;
                        }
                        a.activate_tab(t);
                        w.focus(&a.focus_handle, c);
                        a.begin_rubber(t, ev.position, ev.modifiers.control);
                        if !ev.modifiers.control {
                            a.net.clear_selected(t);
                        }
                        a.notify_pane(t, c);
                        c.notify();
                    }),
                )
                .context_menu(move |m,w,c| {
                    let app = menu.read(c);
                    let Some(l) = app.net.tabs.get(&t).filter(|l|l.op==op) else { return m };
                    let sort = l.sort;
                    let ready = l.ready;
                    let mode = app.tab_data_for(t).map(|d|d.view_mode.clone()).unwrap_or_default();
                    let base = menu_scroll.0.borrow().base_handle.clone();
                    let b = base.bounds();
                    let p = w.mouse_position() - b.origin - base.offset();
                    let target = layout.cell(f32::from(p.x), f32::from(p.y), f32::from(b.size.width))
                        .and_then(|i|l.rows.get(i)).map(|e|e.directory && !e.link);
                    let views = menu.clone();
                    let sorts = menu.clone();
                    let mut m = m.submenu("View",w,c,move |mut m,_,_| {
                        for (label,value) in [("Details",ViewMode::Details),("List",ViewMode::List),("Icons",ViewMode::Grid)] {
                            let app = views.clone();
                            let checked = value==mode || (value==ViewMode::Details && !matches!(mode,ViewMode::List|ViewMode::Grid));
                            m=m.item(PopupMenuItem::new(label).checked(checked).on_click(move |_,_,cx| {
                                app.update(cx,|a,c| {
                                    if a.net.tabs.get(&t).is_some_and(|l|l.op==op) {
                                        a.activate_tab(t);
                                        a.set_pane_view_mode(t,value.clone());
                                        a.notify_pane(t,c);
                                        c.notify();
                                    }
                                });
                            }));
                        }
                        m.item(PopupMenuItem::new("Tree").disabled(true))
                            .item(PopupMenuItem::new("Columns").disabled(true))
                    }).submenu("Sort",w,c,move |mut m,_,_| {
                        for (col,label) in [(0,"Name"),(1,"Size"),(2,"Date modified"),(3,"Type")] {
                            let app = sorts.clone();
                            m=m.item(PopupMenuItem::new(label).checked(sort.0==col).disabled(!ready).on_click(move |_,_,cx| {
                                app.update(cx,|a,c| {
                                    if a.net.tabs.get(&t).is_some_and(|l|l.op==op) {
                                        a.activate_tab(t);
                                        a.sort_network_column(t,col,c);
                                    }
                                });
                            }));
                        }
                        m
                    });
                    let Some(folder)=target else { return m };
                    m=m.separator();
                    for (label, cmd) in [
                        ("Open", Command::Open(Target::Here)),
                        ("Open in new tab", Command::Open(Target::Tab)),
                        ("Open in other pane", Command::Open(Target::Other)),
                        ("Copy", Command::Copy(false)),
                        ("Cut", Command::Copy(true)),
                        ("Paste", Command::Paste),
                        ("Rename", Command::Rename),
                        ("Delete permanently…", Command::Delete),
                    ] {
                        if matches!(cmd, Command::Open(_)) && !folder {
                            continue;
                        }
                        let app = menu.clone();
                        m = m.item(PopupMenuItem::new(label).on_click(
                            move |_, w, c| {
                                app.update(c, |a, c| {
                                    if a.net
                                        .tabs
                                        .get(&t)
                                        .is_some_and(|l| l.op == op)
                                    {
                                        a.command_network(t, cmd, w, c);
                                    }
                                })
                            },
                        ));
                    }
                    m
                }).open_on_release(),
        )
        .child(div().flex_none().h(reserve))
        .into_any_element()
    }
}

// A narrow empty strip provides a marquee origin even when every row is occupied.
const GUTTER: f32 = 12.;
#[derive(Default, Clone, Copy)]
pub(super) struct Layout {
    cols: usize,
    height: f32,
}
impl Layout {
    fn cell(self, x: f32, y: f32, width: f32) -> Option<usize> {
        if x < GUTTER || x >= width || y < 0. || self.cols == 0 {
            return None;
        }
        let col = ((x - GUTTER) * self.cols as f32 / (width - GUTTER)) as usize;
        Some((y / self.height) as usize * self.cols + col.min(self.cols - 1))
    }
    fn hits(
        self,
        n: usize,
        width: f32,
        left: f32,
        right: f32,
        top: f32,
        bottom: f32,
        sel: &mut BTreeSet<usize>,
    ) {
        if self.cols == 0 || right < GUTTER || width <= GUTTER || n == 0 {
            return;
        }
        let column = |x: f32| {
            (((x - GUTTER).max(0.) * self.cols as f32 / (width - GUTTER)) as usize)
                .min(self.cols - 1)
        };
        let last = ((bottom / self.height) as usize).min((n - 1) / self.cols);
        for row in (top / self.height) as usize..=last {
            let start = row * self.cols + column(left);
            let end = (row * self.cols + column(right) + 1).min(n);
            sel.extend(start..end);
        }
    }
}
use fldr_model::tab::SelectionState;
impl State {
    pub(crate) fn listed(&self, t: TabId) -> bool {
        self.tabs.contains_key(&t)
    }
    pub(crate) fn select_single(&mut self, t: TabId, index: usize) {
        if let Some(l) = self.tabs.get_mut(&t).filter(|l| index < l.rows.len()) {
            l.selected = BTreeSet::from([index]);
            l.anchor = index;
        }
    }
    pub(crate) fn clear_selected(&mut self, t: TabId) {
        if let Some(l) = self.tabs.get_mut(&t) {
            l.selected.clear();
            l.anchor = 0;
        }
    }
    pub(crate) fn base_selection(&self, t: TabId) -> SelectionState {
        let l = &self.tabs[&t];
        let mut base = SelectionState::default();
        base.selected = l.selected.iter().copied().collect();
        base.selection_anchor = Some(l.anchor);
        base
    }
    pub(crate) fn restore_selected(&mut self, t: TabId, base: &SelectionState) {
        if let Some(l) = self.tabs.get_mut(&t) {
            l.selected = base
                .selected
                .iter()
                .copied()
                .filter(|&i| i < l.rows.len())
                .collect();
            l.anchor = base.selection_anchor.unwrap_or(0);
        }
    }
    pub(crate) fn marquee(
        &mut self,
        t: TabId,
        r: &crate::app::RubberDrag,
        left: f32,
        right: f32,
        top: f32,
        bottom: f32,
    ) -> bool {
        let l = self.tabs.get_mut(&t).unwrap();
        let mut sel = if r.additive {
            r.base.selected.iter().copied().collect()
        } else {
            BTreeSet::new()
        };
        l.layout.hits(
            l.rows.len(),
            f32::from(r.target_bounds.size.width),
            left,
            right,
            top,
            bottom,
            &mut sel,
        );
        if sel == l.selected {
            return false;
        }
        l.anchor = sel.first().copied().unwrap_or(0);
        l.selected = sel;
        true
    }
}
#[::core::prelude::v1::test]
fn remote_marquee_virtual_grid_and_additive() {
    let layout = Layout {
        cols: 3,
        height: 94.,
    };
    let mut sel = BTreeSet::from([1]);
    layout.hits(32, 312., 115., 310., 847., 1010., &mut sel);
    assert_eq!(sel, BTreeSet::from([1, 28, 29, 31]));
    sel.clear();
    Layout {
        cols: 1,
        height: 28.,
    }
    .hits(5000, 400., 0., 90., 28001., 28070., &mut sel);
    assert_eq!(sel, BTreeSet::from([1000, 1001, 1002]));
}

#[::core::prelude::v1::test]
fn remote_marquee_counts_restore_and_refresh() {
    let mut state = State::default();
    let tab = fldr_model::layout_tree::TileId(1);
    let rows = [Some(12), Some(400), None]
        .into_iter()
        .enumerate()
        .map(|(i, bytes)| Entry {
            path: RemotePath::parse(&format!("/file{i}")).unwrap(),
            bytes,
            directory: false,
            link: false,
            modified: None,
        })
        .collect();
    state.tabs.insert(
        tab,
        Listing {
            original: Arc::default(),
            summary: None,
            op: 1,
            epoch: 1,
            rows: Arc::new(rows),
            folders: 0,
            layout: Default::default(),
            selected: BTreeSet::from([0, 1]),
            anchor: 1,
            task: None,
            ready: true,
            error: None,
            prompt: None,
            sort: (0, false),
        },
    );
    let listing = state.tabs.get_mut(&tab).unwrap();
    listing.original = listing.rows.clone();
    let original_anchor = listing.rows[listing.anchor].path.clone();
    sort_listing(listing, 1);
    assert_eq!(listing.selected, BTreeSet::from([1, 2]));
    assert_eq!(listing.rows[listing.anchor].path, original_anchor);
    sort_listing(listing, 0);
    assert_eq!(listing.anchor, 1);
    let base = state.base_selection(tab);
    state.clear_selected(tab);
    assert_eq!(state.selection_count(tab), 0);
    state.restore_selected(tab, &base);
    assert_eq!(state.selection_count(tab), 2);
    assert_eq!(state.selection_total(tab).bytes, 412);
    assert!(state.selection_total(tab).complete);
    state.tabs.get_mut(&tab).unwrap().selected.insert(2);
    assert!(!state.selection_total(tab).complete);
    state.clear_tab(tab);
    assert_eq!(state.selection_count(tab), 0);
}


#[::core::prelude::v1::test]
fn remote_type_sort_uses_the_remote_filename() {
    let mut rows: Vec<_> = ["/a.png", "/.hidden", "/z.csv"].into_iter().map(|name| Entry {
        path: RemotePath::parse(name).unwrap(),
        bytes: None,
        directory: false,
        link: false,
        modified: None,
    }).collect();
    sort_rows(&mut rows, (3, false));
    assert_eq!(rows[0].path.name(), ".hidden");
    assert_eq!(rows[1].path.name(), "z.csv");
    sort_rows(&mut rows, (3, true));
    assert_eq!(rows[0].path.name(), "a.png");
}
