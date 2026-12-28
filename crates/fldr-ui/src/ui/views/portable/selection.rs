//! Adapt device indices to the shared pane marquee. GPUI's uniform list
//! virtualizes rows, so a drag can cover many more rows than are painted.
use super::{App, Browser, Command, PortableState};
use crate::app::{RubberDrag, RubberTarget};
use crate::ui::interactions::row_span;
use fldr_model::{pane::TabId, settings::ViewMode, tab::SelectionState};
use gpui::{Context, MouseDownEvent, Window};
use std::sync::Arc;

pub(super) fn inset(grid: bool, zoom: f32) -> f32 {
    if grid {
        6. * zoom
    } else {
        0.
    }
}

#[derive(Clone, Copy)]
pub(super) enum Press {
    Item(usize),
    Row(usize),
    Background,
}

impl Press {
    fn starts_marquee(self, clicks: usize) -> bool {
        clicks == 1 && !matches!(self, Self::Item(_))
    }

    fn select(
        self,
        selection: &mut SelectionState,
        visible: &[usize],
        clicks: usize,
        shift: bool,
        ctrl: bool,
    ) -> bool {
        match self {
            Self::Item(i) | Self::Row(i) => {
                let open = clicks == 2 && !shift && !ctrl;
                // Preserve a group on the actual drag source until its on_click.
                if open
                    || shift
                    || ctrl
                    || matches!(self, Self::Row(_))
                    || !selection.selected.contains(&i)
                {
                    selection.select(i, visible, shift, ctrl);
                }
                open
            }
            Self::Background => {
                if !shift && !ctrl {
                    selection.clear();
                }
                false
            }
        }
    }
}

/// A snapshot is valid only in the exact projection that received the press.
pub(crate) struct Marquee {
    epoch: Arc<()>,
    columns: usize,
    height: f32,
    inset: f32,
    last_scroll: gpui::Pixels,
}

impl Marquee {
    fn listing<'a>(&self, state: &'a mut PortableState, pane: TabId) -> Option<&'a mut Browser> {
        state
            .tabs
            .get_mut(&pane)
            .filter(|b| b.idle() && Arc::ptr_eq(&self.epoch, &b.epoch))
    }

    pub(crate) fn restore(&self, state: &mut PortableState, pane: TabId, base: SelectionState) {
        if let Some(b) = self.listing(state, pane) {
            b.selection = base;
        }
    }

    pub(crate) fn finish(&self, state: &mut PortableState, pane: TabId) {
        if let Some(b) = self.listing(state, pane) {
            b.thumb = None;
        }
    }

    pub(crate) fn apply(
        &self,
        state: &mut PortableState,
        pane: TabId,
        drag: &RubberDrag,
        rect: (f32, f32, f32, f32),
    ) -> bool {
        let Some(b) = self.listing(state, pane) else {
            return false;
        };
        let next = self.selection(
            &b.visible,
            f32::from(drag.target_bounds.size.width),
            rect,
            drag.additive.then_some(&drag.base),
        );
        let changed = next.selected != b.selection.selected;
        b.selection = next;
        changed
    }

    /// Both axes are logical content pixels. The shared motor already applied
    /// the scroll offset, normalized the drag direction and clipped the pointer.
    fn selection(
        &self,
        visible: &[usize],
        width: f32,
        (left, right, top, bottom): (f32, f32, f32, f32),
        base: Option<&SelectionState>,
    ) -> SelectionState {
        let mut next = base.cloned().unwrap_or_default();
        let pitch = width / self.columns as f32;
        let rows = row_span(
            top,
            bottom,
            self.height,
            visible.len().div_ceil(self.columns),
        );
        let cols = row_span(left, right, pitch, self.columns);
        for row in rows {
            let y = row as f32 * self.height;
            if y + self.inset >= bottom || y + self.height - self.inset <= top {
                continue;
            }
            for col in cols.clone() {
                let x = col as f32 * pitch;
                if x + self.inset >= right || x + pitch - self.inset <= left {
                    continue;
                }
                if let Some(&id) = visible.get(row * self.columns + col) {
                    next.selected.insert(id);
                    next.keyboard_cursor.get_or_insert(id);
                    next.selection_anchor.get_or_insert(id);
                    next.last_clicked_index.get_or_insert(id);
                }
            }
        }
        next
    }
}

impl App {
    pub(super) fn portable_press(
        &mut self,
        pane: TabId,
        epoch: &Arc<()>,
        press: Press,
        ev: &MouseDownEvent,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        let Some(b) = self.portable.tabs.get(&pane).filter(|b| {
            b.idle() && Arc::ptr_eq(epoch, &b.epoch) && self.portable_path(pane) == Some(&b.path)
        }) else {
            return;
        };
        let (shift, ctrl) = (ev.modifiers.shift, ev.modifiers.control);
        if press.starts_marquee(ev.click_count) {
            let Some(handle) = self.scroll_handles.get(&pane) else {
                return;
            };
            let handle = handle.0.borrow().base_handle.clone();
            if !handle.bounds().contains(&ev.position) {
                return;
            }
            let grid = self
                .tab_data_for(pane)
                .is_some_and(|t| t.view_mode == ViewMode::Grid);
            let gesture = Marquee {
                epoch: epoch.clone(),
                columns: b.columns.max(1),
                height: handle.line_scroll_height().map_or(0., f32::from),
                inset: inset(grid, self.state.settings.global_zoom),
                last_scroll: handle.offset().y,
            };
            // Capture the original selection before applying a full-row click.
            let base = b.selection.clone();
            self.begin_rubber(pane, ev.position, shift || ctrl);
            let Some(r) = self
                .rubber
                .as_mut()
                .filter(|r| r.target == RubberTarget::Pane(pane))
            else {
                return;
            };
            r.base = base;
            r.portable = Some(gesture);
        }
        self.activate_tab(pane);
        w.focus(&self.focus_handle, c);
        let Some(b) = self
            .portable
            .tabs
            .get_mut(&pane)
            .filter(|b| b.idle() && Arc::ptr_eq(epoch, &b.epoch))
        else {
            return;
        };
        // Removing an open preview would move the list under an active drag.
        if matches!(press, Press::Item(_)) || ev.click_count >= 2 {
            b.thumb = None;
        }
        if press.select(&mut b.selection, &b.visible, ev.click_count, shift, ctrl) {
            self.portable_command(pane, Command::Open, w, c);
            return;
        }
        self.notify_pane(pane, c);
        c.notify();
    }

    pub(super) fn refresh_portable_marquee(
        &mut self,
        pane: TabId,
        columns: usize,
        inset: f32,
        c: &mut Context<Self>,
    ) {
        let Some(r) = self
            .rubber
            .as_mut()
            .filter(|r| r.target == RubberTarget::Pane(pane))
        else {
            return;
        };
        let Some(drag) = r.portable.as_mut() else {
            return;
        };
        let current = self.scroll_handles.get(&pane).and_then(|h| {
            let h = h.0.borrow();
            (h.base_handle.bounds() == r.target_bounds
                && h.base_handle.line_scroll_height().map(f32::from) == Some(drag.height)
                && drag.columns == columns
                && drag.inset == inset)
                .then(|| h.base_handle.offset().y)
        });
        if let Some(offset) = current.filter(|_| drag.listing(&mut self.portable, pane).is_some()) {
            // A uniform list also measures sample rows during layout.
            if offset != drag.last_scroll {
                drag.last_scroll = offset;
                self.refresh_rubber_for_pane(pane, c);
            }
        } else {
            self.cancel_rubber();
            self.notify_pane(pane, c);
            c.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::edge_autoscroll::{activation_at, tick_handle};
    use gpui::{point, px, size, Bounds, ScrollHandle};
    use std::collections::HashSet;

    fn layout(columns: usize, height: f32, inset: f32) -> Marquee {
        Marquee {
            epoch: Arc::new(()),
            columns,
            height,
            inset,
            last_scroll: px(0.),
        }
    }

    #[test]
    fn item_press_keeps_drag_group_and_only_whitespace_starts_marquee() {
        let visible = [7, 3, 21, 8];
        let mut selected = SelectionState::default();
        selected.select(7, &visible, false, false);
        selected.select(21, &visible, true, false);
        assert!(!Press::Item(3).starts_marquee(1));
        assert!(!Press::Item(3).select(&mut selected, &visible, 1, false, false));
        assert_eq!(selected.selected, HashSet::from([7, 3, 21]));
        assert!(Press::Row(3).starts_marquee(1));
        assert!(Press::Background.starts_marquee(1));
        assert!(!Press::Row(3).starts_marquee(2));
        assert!(Press::Item(3).select(&mut selected, &visible, 2, false, false));
        assert_eq!(selected.selected, HashSet::from([3]));
    }

    #[test]
    fn details_modifiers_use_pre_click_snapshot_and_live_sweeps_can_shrink() {
        let rows = layout(1, 30., inset(false, 1.25));
        let visible = [90, 6, 3, 42, 1];
        let mut base = SelectionState::default();
        base.select(90, &visible, false, false);
        for (shift, ctrl) in [(true, false), (false, true), (true, true)] {
            let mut current = base.clone();
            Press::Row(3).select(&mut current, &visible, 1, shift, ctrl);
            assert!(current.selected.contains(&3));
            let next = rows.selection(&visible, 500., (415., 490., 90., 150.), Some(&base));
            assert_eq!(next.selected, HashSet::from([90, 42, 1]));
            assert_eq!(next.selection_anchor, Some(90));
            assert_eq!(base.selected, HashSet::from([90]));
        }
        let replaced = rows.selection(&visible, 500., (420., 490., 90., 120.), None);
        assert_eq!(replaced.selected, HashSet::from([42]));
        assert_eq!(replaced.keyboard_cursor, Some(42));
    }

    #[test]
    fn grid_gutters_and_partial_last_row_respect_fractional_zoom() {
        let visible = [43, 7, 9, 6, 4, 2, 16, 0];
        for z in [0.875, 1., 1.25, 1.5, 2.] {
            let grid = layout(3, 130. * z, inset(true, z));
            let hit = |l: f32, r: f32, t: f32, b: f32| {
                grid.selection(&visible, 384. * z, (l * z, r * z, t * z, b * z), None)
                    .selected
            };
            assert_eq!(hit(128., 384., 128., 390.), HashSet::from([4, 2, 0]));
            assert!(hit(122., 134., 0., 390.).is_empty());
            assert!(hit(0., 384., 124., 136.).is_empty());
            assert!(hit(0., 0., 0., 390.).is_empty());
            assert!(hit(256., 384., 260., 390.).is_empty());
            assert_eq!(hit(121., 135., 123., 137.), HashSet::from([43, 7, 6, 4]));
        }
    }

    #[test]
    fn scrolling_both_edges_extends_to_offscreen_projected_rows() {
        let bounds = Bounds::new(point(px(90.), px(100.)), size(px(450.), px(300.)));
        let visible = (0..10_000).rev().collect::<Vec<_>>();
        for (columns, height, gap) in [(1, 30., 0.), (3, 110., 6.)] {
            let layout = layout(columns, height, gap);
            for (edge, down) in [(bounds.top(), false), (bounds.bottom(), true)] {
                let handle = ScrollHandle::new();
                handle.update_scroll_geometry(
                    bounds,
                    size(px(450.), px(300_000.)),
                    std::time::Instant::now(),
                );
                handle.set_offset(point(px(0.), px(-30_000.)));
                let anchor = 30_150_f32;
                let active = activation_at(bounds, point(px(300.), edge)).unwrap();
                for _ in 0..60 {
                    assert!(tick_handle(&handle, active, 1. / 60.));
                }
                let endpoint = f32::from(edge - bounds.top() - handle.offset().y);
                assert_eq!(endpoint > anchor, down);
                let lo = anchor.min(endpoint);
                let hi = anchor.max(endpoint);
                let result = layout.selection(&visible, 450., (0., 450., lo, hi), None);
                let expected: HashSet<_> = visible
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, &i)| {
                        let origin = (pos / columns) as f32 * height;
                        (origin + gap < hi && origin + height - gap > lo).then_some(i)
                    })
                    .collect();
                assert!(expected.len() > 25);
                assert_eq!(result.selected, expected);
            }
        }
    }
}
