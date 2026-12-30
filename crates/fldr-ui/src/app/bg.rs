//! Per-frame background drains: bg-result channel, palette close tick, DnD queue.
#![allow(clippy::too_many_lines)] // reason: cohesive startup/drain kept whole

use fldr_model::layout_tree::{Tile, TileId};
use fldr_model::location::Location;
use fldr_model::overlay::{Toast, ToastKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::*;
use fldr_model::app_state::BgResult;
use fldr_model::preview_cache::ImageData;
use fldr_model::tab::LoadState;

// Only look ahead after a watcher message. A different directory or another
// result is a barrier: deliver it separately after flushing the first batch.
fn watcher_batch(first: BgResult, rx: &flume::Receiver<BgResult>, in_budget: impl Fn() -> bool)
    -> (Vec<BgResult>, Option<BgResult>)
{
    let mut batch = vec![first];
    let BgResult::FsChanges { directory, changes } = &batch[0] else { return (batch, None) };
    let directory = directory.clone();
    let mut count = changes.len();
    while batch.len() < 8 && count < 256 && in_budget() {
        let Ok(next) = rx.try_recv() else { break };
        match &next {
            BgResult::FsChanges { directory: dir, changes } if *dir == directory => {
                count += changes.len();
                batch.push(next);
            }
            _ => return (batch, Some(next)),
        }
    }
    (batch, None)
}

#[test]
fn stage2_watcher_boundaries() {
    use fldr_model::app_state::FsChange;
    let change = |dir: &str, name: &str| BgResult::FsChanges {
        directory: dir.into(), changes: vec![FsChange::Remove(name.into())],
    };
    let (tx, rx) = flume::unbounded();
    tx.send(change("a", "2")).unwrap();
    tx.send(BgResult::FsEvent("stop".into())).unwrap();
    tx.send(change("a", "3")).unwrap();
    let (batch, barrier) = watcher_batch(change("a", "1"), &rx, || true);
    assert_eq!(batch.len(), 2);
    assert!(matches!(barrier, Some(BgResult::FsEvent(_))));
    assert_eq!(rx.len(), 1);
    let (_, barrier) = watcher_batch(change("b", "4"), &rx, || true);
    assert!(matches!(barrier, Some(BgResult::FsChanges { directory, .. }) if directory == Path::new("a")));
    for _ in 0..10 { tx.send(change("a", "x")).unwrap(); }
    assert_eq!(watcher_batch(change("a", "1"), &rx, || false).0.len(), 1);
    assert_eq!(watcher_batch(change("a", "1"), &rx, || true).0.len(), 8);
    assert_eq!(rx.len(), 3);
}

/// Check before taking ownership: a dequeued result must always leave Loading.
fn take_icons<T>(rx: &flume::Receiver<T>, mut in_budget: impl FnMut() -> bool) -> Vec<T> {
    let mut ready = Vec::new();
    while in_budget() {
        let Ok(result) = rx.try_recv() else { break };
        ready.push(result);
    }
    ready
}

#[test]
fn phase1_icon_boundary_keeps_the_next_result() {
    let (tx, rx) = flume::unbounded();
    tx.send((0, Some(7))).unwrap();
    tx.send((1, None)).unwrap();
    let mut cache = [None, None];
    let mut checks = 0;
    for (key, value) in take_icons(&rx, || { checks += 1; checks == 1 }) {
        cache[key] = Some(value);
    }
    assert_eq!(cache, [Some(Some(7)), None]);
    assert!(take_icons(&rx, || false).is_empty());
    assert_eq!(rx.len(), 1);
    for (key, value) in take_icons(&rx, || true) { cache[key] = Some(value); }
    assert_eq!(cache[1], Some(None));
    assert!(rx.is_empty());
}

impl App {
    /// The initial layout is frame one. Queue only the bounded startup
    /// sequence; after frame sixty the normal demand-driven loop can park.
    pub(crate) fn schedule_startup_frames(window: &gpui::Window, frame: u8) {
        window.on_next_frame(move |window, _cx| {
            if frame == 60 {
                #[cfg(windows)]
                fldr_win_space::integration::free_unused_com_libraries();
            } else {
                Self::schedule_startup_frames(window, frame + 1);
            }
        });
    }
}

/// Return value from `process_bg_results`: tracks what needs re-rendering
/// without holding a `Context` reference. Callers apply notifications after
/// all state mutations are done and only when a Context is safely available.
pub(crate) struct BgDrainInfo {
    /// Whether the App shell (sidebar, toolbars, overlays) needs a re-render.
    pub changed: bool,
    /// Set to true when all panes need notification (overrides `notify_panes`).
    pub notify_all: bool,
    /// Specific pane IDs that should be notified (used when `notify_all` is false).
    pub notify_panes: Vec<TileId>,
}

impl App {
    /// Tear down a dismissed palette once its exit animation has elapsed. Returns
    /// `true` when it finalized (so the caller repaints to drop the now-hidden view).
    pub(crate) fn tick_palette_close(&mut self) -> bool {
        if let Some((kind, started)) = self.palette_closing {
            if started.elapsed() >= PALETTE_CLOSE_FINALIZE {
                self.palette_closing = None;
                match kind {
                    crate::ui::palette::PaletteKind::Goto => self.goto_input = None,
                    crate::ui::palette::PaletteKind::Commands => self.palette_input = None,
                    crate::ui::palette::PaletteKind::Ext => self.ext_palette_input = None,
                }
                self.palette_host = None;
                return true;
            }
        }
        false
    }

    /// Remove panes whose close-out animation has elapsed.
    pub(crate) fn tick_pane_close(&mut self) -> bool {
        if self.pane_closing.is_empty() {
            return false;
        }
        let done: Vec<TileId> = self
            .pane_closing
            .iter()
            .filter(|(id, started)| {
                started.elapsed() >= crate::app::PANE_CLOSE_FINALIZE
                    && self.state.find_tabs_container(**id)
                        .and_then(|tabs| self.state.find_parent_of(tabs))
                        .and_then(|parent| self.dock_split_animations.get(&parent).map(|animation| (parent, animation)))
                        .is_none_or(|(parent, animation)| {
                            animation.done() || matches!(self.state.pane_tree.tiles.get(parent),
                                Some(Tile::Container(Container::Linear(linear))) if
                                    linear.children.iter().position(|child| self.state.container_contains_pane(*child, **id))
                                        .and_then(|ix| animation.shares().get(ix).copied())
                                        .is_some_and(|share| share <= f32::EPSILON))
                        })
            })
            .map(|(id, _)| *id)
            .collect();
        if !done.is_empty() {
            let ages = done
                .iter()
                .filter_map(|id| {
                    self.pane_closing
                        .get(id)
                        .map(|started| started.elapsed().as_millis())
                })
                .collect::<Vec<_>>();
            crate::perf::event(|| {
                format!(
                    "pane_close.finalize_ready done={} ages_ms={:?} pending_before={}",
                    done.len(),
                    ages,
                    self.pane_closing.len()
                )
            });
        }
        for id in &done {
            self.pane_closing.remove(id);
        }
        if !done.is_empty() {
            crate::perf::event(|| format!("pane_close.finalize done={}", done.len()));
            self.remove_panes_from_tree(&done);
        }
        !done.is_empty()
    }

    /// Remove inner tabs whose close-out chip animation has elapsed.
    pub(crate) fn tick_tab_close(&mut self) -> bool {
        if self.tab_closing.is_empty() {
            return false;
        }
        let done: Vec<TileId> = self
            .tab_closing
            .iter()
            .filter(|(_, started)| started.elapsed() >= crate::app::TAB_CLOSE_FINALIZE)
            .map(|(id, _)| *id)
            .collect();
        for id in &done {
            self.tab_closing.remove(id);
        }
        if !done.is_empty() {
            self.remove_panes_from_tree(&done);
        }
        !done.is_empty()
    }

    pub(crate) fn tick_toasts(&mut self) -> bool {
        let before = self.state.overlay.op_errors.len();
        self.state.overlay.op_errors.retain(toast_alive);
        let notice = &mut self.state.ops.extraction_notice;
        let expired = notice.as_ref().is_some_and(|item| !toast_alive(item));
        if expired { *notice = None; }
        expired || before != self.state.overlay.op_errors.len()
    }

    /// No deadline means the maintenance task can sleep until input or a worker
    /// delivers something. Never keep an idle window on a periodic drain timer.
    pub(crate) fn maintenance_delay(&self) -> Option<Duration> {
        if !self.rx.is_empty() || !self.icon_rx.is_empty() {
            return Some(Duration::ZERO);
        }
        if self.palette_closing.is_some() || !self.pane_closing.is_empty()
            || !self.tab_closing.is_empty()
            || (!self.stats_minimized && self.state.overlay.show_goto_bar
                && !self.state.profiles.active().search_in_content
                && !self.state.overlay.goto_state.query.trim().is_empty()
                && self.goto_snapshot.is_pending())
            || (!self.stats_minimized && !self.pending_column_reflow.is_empty())
        {
            return Some(Duration::from_millis(16));
        }
        let mut deadline = self.state.overlay.op_errors.iter()
            .chain(self.state.ops.extraction_notice.iter())
            .map(|toast| toast_ttl(toast.kind).saturating_sub(toast.created_at.elapsed()))
            .chain(self.vault.iter().map(|d| if d.busy { Duration::from_millis(100) }
                else { Duration::from_secs(300).saturating_sub(d.last_activity.elapsed()) }))
            .min();
        if let Some(menu) = self.ctx_menu.as_ref().filter(|menu| menu.loading) {
            let timeout = Duration::from_secs(5).saturating_sub(menu.shell_started.map_or(Duration::ZERO, |t| t.elapsed()));
            deadline = Some(deadline.map_or(timeout, |d| d.min(timeout)));
        }
        if !self.stats_minimized && self.state.batch_rename.is_some() {
            let until_blink = Duration::from_millis(530 - (self.batch_blink_origin.elapsed().as_millis() % 530) as u64);
            deadline = Some(deadline.map_or(until_blink, |d| d.min(until_blink)));
        }
        deadline.into_iter().chain(self.eco_delay()).min()
    }

    /// Mirror carets of a batch rename blink like the real input's: one edge per
    /// 530 ms, restarting solid on every edit.
    pub(crate) fn tick_batch_blink(&mut self, cx: &mut gpui::Context<Self>) -> bool {
        let Some(pane) = self.rename_edit.as_ref().filter(|_| self.state.batch_rename.is_some()).map(|e| e.pane) else {
            return false;
        };
        let visible = (self.batch_blink_origin.elapsed().as_millis() / 530) % 2 == 0;
        if visible == self.batch_blink_visible {
            return false;
        }
        self.batch_blink_visible = visible;
        self.notify_pane(pane, cx);
        false
    }

    /// Apply every queued background result to state. Returns `true` if at least
    /// one result was processed (i.e. a repaint is warranted).
    /// Drain the Windows OLE drop-target action queue and route payloads to
    /// `process_actions`. Called in the foreground drain loop so drops appear
    /// on the next render after the COM vtable returns.
    #[cfg(windows)]
    pub(crate) fn drain_dnd_queue(&mut self, cx: &mut gpui::Context<Self>) -> bool {
        use crate::dnd::windows::DndEvent;
        use crate::input::action::Action;

        let Some(dnd) = &self.dnd else { return false };
        let events = {
            let Ok(mut q) = dnd.action_queue.lock() else {
                return false;
            };
            std::mem::take(&mut *q)
        };
        if events.is_empty() {
            return false;
        }
        let mut had = false;
        let mut actions = Vec::with_capacity(events.len());
        for event in events {
            let p = match event {
                DndEvent::DevicesChanged => {
                    let _ = self.tx.send(BgResult::DevicesChanged);
                    had = true;
                    continue;
                }
                DndEvent::DropIn(p) => p,
                DndEvent::PortableCopy { path, paths, x, y } => {
                    use crate::ui::drag_hover::{portable_upload_allowed, DragHoverDropCommand};
                    // OLE may have returned after a tab switch or a disconnect.
                    // Never reinterpret a queued device copy as a local transfer.
                    let current = self.drag_hover_drop_command_at(x, y);
                    self.cancel_dropzone_file_drag();
                    if matches!(current, Some(DragHoverDropCommand::PortableUpload(live)) if live == path)
                        && portable_upload_allowed(&path, &paths, false)
                    {
                        self.mark_drag_committed();
                        self.drag_hover.clear();
                        self.active_external_drag = None;
                        self.portable_upload(&path, paths);
                    } else {
                        self.drag_hover_external_left();
                        self.toast_error(rust_i18n::t!("dnd_intent_blocked").into_owned());
                    }
                    had = true;
                    continue;
                }
                DndEvent::NetworkCopy{id,path,paths}=>{
                    self.mark_drag_committed();
                    self.drag_hover.clear();
                    self.active_external_drag=None;
                    self.cancel_dropzone_file_drag();
                    if self.net.connected(&id) && crate::ui::drag_hover::right_drop_sources_valid(&paths){
                        self.net.pending_copy=Some((id,fldr_core::network::Operation::Upload(paths,path)));
                    }
                    had=true;
                    continue;
                }
                DndEvent::RightDropMenuOpened {
                    paths, dest, from_self, allowed, copy_here,
                    move_here, shortcut_here, x, y,
                } => {
                    self.drag_hover.cursor = None;
                    self.cancel_dropzone_file_drag();
                    self.drag_hover.clear();
                    self.active_external_drag = None;
                    self.pending_right_drop = Some(
                        crate::ui::shell_context_menu::PendingRightDrop {
                            network: None,
                            paths, dest, from_self, allowed,
                            copy_here, move_here, shortcut_here,
                            anchor: gpui::point(gpui::px(x), gpui::px(y)),
                        }
                    );
                    had = true;
                    continue;
                }
                DndEvent::ClipboardChanged { sequence, cut_paths } => {
                    if sequence != crate::dnd::windows::ole_clipboard::sequence() { continue; }
                    // Provider copies do not change the system clipboard. A
                    // delayed notification for the same generation is harmless.
                    if !self.has_portable_clip() { self.clear_portable_clip(); }
                    if !self.net.has_clip_at(sequence) { self.net.clear_clip(); }
                    if self.state.ops.clipboard.as_ref().is_some_and(|clip| clip.system_sequence == Some(sequence)) {
                        continue;
                    }
                    self.state.system_cut_paths = cut_paths.iter().map(|path| crate::ui::drag_hover::drop_path_key(path)).collect();
                    if self.state.ops.clipboard.as_ref().is_some_and(|clip|
                        clip.remote_id.is_none() && clip.system_sequence != Some(sequence)) {
                        self.state.ops.clipboard = None;
                    }
                    self.dirty_all_panes = true;
                    had = true;
                    continue;
                }
                DndEvent::DragOutMoved { paths } => {
                    // Drag out of FLDR accepted as MOVE by the target: the
                    // target copied/moved the data; remove only sources that
                    // still exist. Already-gone paths mean the target optimized
                    // the move itself.
                    had = true;
                    let existing: Vec<_> = paths.into_iter().filter(|p| p.exists()).collect();
                    if !existing.is_empty() {
                        self.delete_files(existing, false);
                    }
                    continue;
                }
                DndEvent::Error(msg) => {
                    had = true;
                    self.toast_error(msg);
                    continue;
                }
                DndEvent::DragOver { x, y } => {
                    had = true;
                    self.drag_hover_set_cursor(gpui::point(gpui::px(x), gpui::px(y)));
                    continue;
                }
                DndEvent::DragLeave => {
                    had = true;
                    self.cancel_dropzone_file_drag();
                    self.drag_hover_external_left();
                    continue;
                }
            };
            // A real drop landed inside FLDR: it's a deliberate release, not an
            // ESC-cancel, so keep any spring-load nav and tear the engine down here
            // (the synthetic mouse-up no longer clears it on Windows).
            tracing::info!(
                x = p.x,
                y = p.y,
                paths = p.paths.len(),
                from_self = p.from_self,
                "dnd drop in"
            );
            // Resolve before ending hover state. OLE has already ended its
            // drag; the target must still identify the tab under the cursor.
            let tab_target = self.tab_drop_target_at(p.x, p.y);
            let hover_command = self.drag_hover_drop_command_at(p.x, p.y);
            if tab_target.is_some() && hover_command.is_none() {
                tracing::warn!(tab = ?tab_target, "dnd drop ignored: tab no longer accepts files");
                self.cancel_dropzone_file_drag();
                self.drag_hover_external_left();
                had = true;
                continue;
            }
            // A generic DropIn may contain materialized virtual files or have
            // been released before the device pane appeared. Only PortableCopy
            // carries a checked device destination and a real CF_HDROP payload.
            if matches!(hover_command, Some(crate::ui::drag_hover::DragHoverDropCommand::PortableUpload(_)))
                || hover_command.as_ref().is_some_and(|command| crate::ui::drag_hover::drop_is_structurally_blocked(command, &p.paths, p.ctrl, p.shift)) {
                self.toast_error(rust_i18n::t!("dnd_intent_blocked").into_owned());
                self.cancel_dropzone_file_drag();
                self.drag_hover_external_left();
                had = true;
                continue;
            }
            self.mark_drag_committed();
            self.drag_hover.clear();
            self.active_external_drag = None;
            if self.dropzone_bounds.is_some_and(|bounds| {
                p.x >= f32::from(bounds.left())
                    && p.x <= f32::from(bounds.right())
                    && p.y >= f32::from(bounds.top())
                    && p.y <= f32::from(bounds.bottom())
            }) {
                tracing::debug!("dnd drop resolved by dropzone bounds");
                had = true;
                self.execute_drag_hover_drop_command(
                    crate::ui::drag_hover::DragHoverDropCommand::StageInSidebar,
                    p.paths,
                    p.from_self,
                );
                continue;
            }
            if let Some(crate::ui::drag_hover::DragHoverDropCommand::UploadTo(id, path)) = &hover_command {
                if !p.paths.is_empty() && self.net.connected(id)
                    && crate::ui::drag_hover::right_drop_sources_valid(&p.paths)
                {
                    self.launch_network(
                        id.clone(),
                        fldr_core::network::Operation::Upload(p.paths, path.clone()),
                        cx,
                    );
                } else {
                    self.toast_error("Network upload destination or source unavailable".into());
                }
                self.cancel_dropzone_file_drag();
                had = true;
                continue;
            }
            if let Some(command) = hover_command {
                tracing::debug!("dnd drop resolved by drag-hover command");
                had = true;
                self.execute_drag_hover_drop_with_modifiers(command, p.paths, p.from_self, p.ctrl, p.shift);
                continue;
            }
            let dest = if p.x >= 0.0 && p.y >= 0.0 {
                if p.paths.is_empty() {
                    continue;
                }
                // Zone-based dest computed from the drop position. A drop over empty
                // space (no zone, no drag-hover target) is a no-op — never fall back
                // to the active pane dir, which silently transferred to the wrong place.
                let pane_dest = self.pane_drop_dest_at(p.x, p.y);
                let (zone_pane, zone_count) = self
                    .dnd
                    .as_ref()
                    .and_then(|d| d.zones.lock().or_else(fldr_model::sync::recover).ok())
                    .map(|z| (z.hit(p.x, p.y).map(|z| TileId(z.pane_id)), z.len()))
                    .unwrap_or((None, 0));
                let zone_dest = zone_pane.filter(|pane| self.pane_accepts_visible_drop(*pane))
                    .and_then(|pane| self.tab_data_for(pane))
                    .and_then(|tab| tab.location.fs_dir().map(|path| path.to_path_buf()));
                tracing::info!(
                    pane_hit = pane_dest.is_some(),
                    zone_hit = zone_dest.is_some(),
                    zone_count,
                    pane_view_bounds = self.pane_view_bounds.len(),
                    pane_layout_bounds = self.pane_layout_bounds.len(),
                    "dnd drop destination resolved"
                );
                pane_dest.or(zone_dest)
            } else {
                // Synthetic position (no real cursor): fall back to the active dir.
                self.state
                    .active_tab_data()
                    .and_then(|t| t.location.fs_dir().map(|p| p.to_path_buf()))
            };
            let Some(dest) = dest else {
                let dropzone = self.dropzone_bounds.map(|b| {
                    (
                        f32::from(b.left()),
                        f32::from(b.top()),
                        f32::from(b.right()),
                        f32::from(b.bottom()),
                    )
                });
                let nearest_pane = self
                    .pane_view_bounds
                    .iter()
                    .chain(self.pane_layout_bounds.iter())
                    .map(|(pane, b)| {
                        let left = f32::from(b.left());
                        let top = f32::from(b.top());
                        let right = f32::from(b.right());
                        let bottom = f32::from(b.bottom());
                        let dx = if p.x < left {
                            left - p.x
                        } else if p.x > right {
                            p.x - right
                        } else {
                            0.0
                        };
                        let dy = if p.y < top {
                            top - p.y
                        } else if p.y > bottom {
                            p.y - bottom
                        } else {
                            0.0
                        };
                        (dx + dy, pane.0, (left, top, right, bottom))
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0));
                tracing::warn!(
                    x = p.x,
                    y = p.y,
                    paths = p.paths.len(),
                    ?dropzone,
                    ?nearest_pane,
                    pane_view_bounds = self.pane_view_bounds.len(),
                    pane_layout_bounds = self.pane_layout_bounds.len(),
                    "dnd drop ignored: no destination"
                );
                continue;
            };
            // Vtable always enqueues Copy; decide move vs copy here by volume.
            // Conflicts always go through the dialog (policy `Ask`) — a drop
            // must never overwrite or vanish silently.
            self.cancel_dropzone_file_drag();
            actions.push(Action::Transfer(crate::ui::drag_hover::drop_transfer_with_modifiers(p.paths, dest, p.from_self, p.ctrl, p.shift)));
        }
        let had = had || !actions.is_empty();
        self.process_actions(actions);
        had
    }

    /// Drain background results, update App state, then dispatch per-pane
    /// notifications via `signal.update`. Call this ONLY from outside a
    /// render cycle (e.g., the 60 Hz async drain loop). During render use
    /// `drain_bg_results_state_only` to avoid re-entering gpui's entity lease.
    pub(crate) fn drain_bg_results(&mut self, cx: &mut gpui::Context<Self>) -> bool {
        let _perf = crate::perf::span("bg.drain");
        let start = std::time::Instant::now();
        let max_duration = if self.is_pane_or_dock_animating() {
            std::time::Duration::from_micros(500)
        } else {
            std::time::Duration::from_millis(2)
        };

        // Drain icon channel first.
        let icon_results = take_icons(&self.icon_rx, || start.elapsed() <= max_duration);
        let icon_len = icon_results.len();
        let icon_changed = !icon_results.is_empty();
        let mut changed = icon_changed | self.poll_vault();
        for (key, result) in icon_results {
            let state = match result {
                Some(tex) => crate::icon_theme::IconState::Ready(tex),
                None => crate::icon_theme::IconState::Missing,
            };
            self.icon_cache.insert(key, state);
        }

        let mut results_len = 0;
        let mut info = BgDrainInfo {
            changed: false,
            notify_all: false,
            notify_panes: Vec::new(),
        };
        if start.elapsed() < max_duration {
            while let Ok(res) = self.rx.try_recv() {
                let (batch, barrier) = watcher_batch(res, &self.rx, || start.elapsed() < max_duration);
                for group in std::iter::once(batch).chain(barrier.map(|item| vec![item])) {
                    results_len += group.len();
                    let sub_info = self.process_bg_results(group);
                    info.changed |= sub_info.changed;
                    info.notify_all |= sub_info.notify_all;
                    info.notify_panes.extend(sub_info.notify_panes);
                }
                if start.elapsed() > max_duration {
                    break;
                }
            }
        }
        changed |= info.changed;
        let notify_panes_len = info.notify_panes.len();
        crate::perf::event(|| {
            format!(
                "bg.drain icons={icon_len} results={results_len} changed={changed} notify_all={} notify_panes={notify_panes_len} dirty={}",
                info.notify_all, self.dirty_panes.len()
            )
        });

        // Apply pane notifications now that state mutation is done.
        if info.notify_all {
            self.dirty_all_panes = false;
            self.dirty_panes.clear();
            self.notify_all_panes(cx);
        } else if !info.notify_panes.is_empty() {
            let mut seen = std::collections::HashSet::new();
            for id in info.notify_panes {
                if seen.insert(id) {
                    self.notify_pane(id, cx);
                }
            }
        }
        // Flush any pane navigated this cycle whose listing isn't back yet, so the
        // route and the file view never drift apart (the normal-use path; the
        // drag-hover tick handles the modal-loop case where this drain is starved).
        if !self.dirty_panes.is_empty() {
            let dirty: Vec<TileId> = self.dirty_panes.drain().collect();
            for id in dirty {
                self.notify_pane(id, cx);
            }
        }
        if !self.is_pane_or_dock_animating() && !self.pending_column_reflow.is_empty() {
            self.flush_pending_column_reflows(cx);
        }
        changed
    }

    /// Drain background results and update App state without calling
    /// `signal.update`. Safe to call inside `App::render` because it never
    /// re-enters gpui's entity lease machinery.
    pub(crate) fn drain_bg_results_state_only(&mut self) -> bool {
        let _perf = crate::perf::span("bg.drain_state_only");
        let start = std::time::Instant::now();
        let max_duration = if self.is_pane_or_dock_animating() {
            std::time::Duration::from_micros(500)
        } else {
            std::time::Duration::from_millis(2)
        };

        let icon_results = take_icons(&self.icon_rx, || start.elapsed() <= max_duration);
        let icon_len = icon_results.len();
        let icon_changed = !icon_results.is_empty();
        let mut changed = icon_changed | self.poll_vault();
        for (key, result) in icon_results {
            let state = match result {
                Some(tex) => crate::icon_theme::IconState::Ready(tex),
                None => crate::icon_theme::IconState::Missing,
            };
            self.icon_cache.insert(key, state);
        }
        let mut results_len = 0;
        let mut info = BgDrainInfo {
            changed: false,
            notify_all: false,
            notify_panes: Vec::new(),
        };
        if start.elapsed() < max_duration {
            while let Ok(res) = self.rx.try_recv() {
                let (batch, barrier) = watcher_batch(res, &self.rx, || start.elapsed() < max_duration);
                for group in std::iter::once(batch).chain(barrier.map(|item| vec![item])) {
                    results_len += group.len();
                    let sub_info = self.process_bg_results(group);
                    info.changed |= sub_info.changed;
                    info.notify_all |= sub_info.notify_all;
                    info.notify_panes.extend(sub_info.notify_panes);
                }
                if start.elapsed() > max_duration {
                    break;
                }
            }
        }
        changed |= info.changed;
        let notify_panes_len = info.notify_panes.len();
        crate::perf::event(|| {
            format!(
                "bg.drain_state_only icons={icon_len} results={results_len} changed={changed} notify_all={} notify_panes={notify_panes_len}",
                info.notify_all
            )
        });
        self.dirty_all_panes |= info.notify_all;
        self.dirty_panes.extend(info.notify_panes);
        changed
    }

    fn listing_current(&self, tab: TileId, op: u64) -> bool {
        let current = self.tab_data_for(tab).is_some_and(|data|
            self.state.tab_states.get(&tab).is_some_and(|ts| ts.accepts_listing(op, &data.location)));
        if !current {
            super::fs_sync::nav_trace("stale_listing", (tab.0, op), 0, 0);
        }
        current
    }

    pub(crate) fn process_bg_results(&mut self, results: Vec<BgResult>) -> BgDrainInfo {
        let mut info = BgDrainInfo {
            // Dispatch and identical status replies only update the overlay
            // cache. Rendering the whole window for every slot wakes the GPU.
            changed: results.iter().any(|result| !matches!(result,
                BgResult::ShellOverlayDispatch | BgResult::ShellOverlayReady { .. }
                    | BgResult::FolderStatsChanged(_) | BgResult::FolderStatsAccess { .. }
                    | BgResult::FolderStatsIndexed { .. }
            )),
            notify_all: false,
            notify_panes: Vec::new(),
        };
        let mut results = results.into_iter().peekable();
        let mut refresh_after_drain = std::collections::HashSet::new();
        while let Some(mut result) = results.next() {
            // A file can land before the existing watcher delivers its update.
            // Feed a verified cache miss through the normal delta path once.
            let mut checked_reveal = None;
            if let BgResult::RevealEntry { tab, op_id, path, entry } = result {
                if !self.listing_current(tab, op_id) || !self.state.tab_states.get(&tab)
                    .is_some_and(|state| state.pending_reveal.as_ref() == Some(&path)) {
                    continue;
                }
                info.notify_panes.push(tab);
                let Some(entry) = entry.filter(|entry| !entry.is_hidden() && !entry.is_system()
                    && !self.state.tab_states[&tab].entries.iter().any(|e| e.matches_path(&path))) else {
                    self.resolve_reveal(tab, false);
                    continue;
                };
                let Some(directory) = path.parent() else { continue };
                checked_reveal = Some(tab);
                result = BgResult::FsChanges {
                    directory: directory.to_owned(),
                    changes: vec![fldr_model::app_state::FsChange::Upsert(entry)],
                };
            }
            if let BgResult::FsChanges { directory, changes } = &mut result {
                #[cfg(windows)]
                crate::delete_diagnostics::watcher(directory, changes.len());
                while matches!(results.peek(), Some(BgResult::FsChanges { directory: next, .. }) if next == directory) {
                    if let Some(BgResult::FsChanges { changes: mut next, .. }) = results.next() {
                        #[cfg(windows)]
                        crate::delete_diagnostics::watcher(directory, next.len());
                        changes.append(&mut next);
                    }
                }
            }
            // Observe outcomes/notifications without changing any transfer handler.
            // Generic operation messages lack complete source/destination paths, so
            // invalidate conservatively rather than retain a known-stale total.
            match &result {
                BgResult::TransferComplete { report, .. } if report.recovery_notice.is_some() => {}
                BgResult::TransferComplete { kind, report, .. } if !report.cancelled
                    && report.errors.is_empty() && report.sources_retained.is_empty()
                    && !report.completed.is_empty() => {
                    let mut changed = Vec::new();
                    for (src, dst) in &report.completed {
                        if *kind == fldr_model::ops::TransferKind::Move { changed.push(src.clone()); }
                        changed.push(dst.clone());
                    }
                    self.invalidate_folder_stats_paths(&changed);
                }
                BgResult::PathsDeleted(paths) | BgResult::PathsRestored(paths) if !paths.is_empty() =>
                    self.invalidate_folder_stats_paths(paths),
                BgResult::OpComplete { affected_tabs, .. } | BgResult::TransferComplete { affected_tabs, .. } => {
                    let changed = affected_tabs.iter().filter_map(|tab|
                        self.tab_data_for(*tab)?.location.fs_dir().map(Path::to_path_buf))
                        .map(|p| (p, false)).collect();
                    self.statistics_changes(changed);
                }
                BgResult::DeviceMounted(_) | BgResult::DevicesChanged => {
                    self.invalidate_folder_stats(None);
                    self.invalidate_automatic_statistics_storage();
                }
                BgResult::FsEvent(path) | BgResult::WatcherDisabled { path, .. } => self.invalidate_folder_stats(Some(path)),
                BgResult::FsChanges { directory, changes } => {
                    use fldr_model::app_state::FsChange;
                    // A precise upsert cannot invalidate all children of
                    // the directory whose last-write time also changed.
                    if changes.is_empty() {
                        self.invalidate_folder_stats(Some(directory));
                    } else {
                        let mut affected = Vec::new();
                        for change in changes {
                            match change {
                                FsChange::Upsert(entry) => affected.push((entry.path(), false)),
                                FsChange::Remove(path) => affected.push((path.clone(), true)),
                                FsChange::Rename { from, entry } => {
                                    affected.push((from.clone(), true));
                                    affected.push((entry.path(), true));
                                }
                            }
                        }
                        self.statistics_changes(affected);
                    }
                }
                _ => {}
            }
            // Only the dedicated worker has already checked every parent
            // and leaf against private namespaces. All other sources still
            // go through the full listing filter.
            let branch = matches!(result, BgResult::BranchListed { .. });
            match result {
                BgResult::FlatSortReady { tab, nav, version, order, entries } => {
                    let Some(state) = self.state.tab_states.get_mut(&tab) else { continue; };
                    if state.background_sort != Some((nav, version)) { continue; }
                    state.background_sort = None;
                    let current = (state.last_nav_op_id, state.entries_version);
                    let Some(desired) = self.tab_data_for(tab).map(|data|
                        (data.sort_col.clone(), data.sort_dir.clone(), data.folder_order)) else { continue; };
                    if current == (nav, version) && desired == order && self.is_flat_sort(tab, &order.0) {
                        self.mark_watcher_sort(tab, version, &order);
                        self.mutate_tab(tab, |state| state.set_entries(entries.into()));
                        self.file_filter_projections.remove(&tab);
                        info.notify_panes.push(tab);
                    } else if current.0 == nav && self.is_flat_sort(tab, &desired.0) {
                        self.resort_entries_in_place(tab, &desired.0, &desired.1, desired.2);
                    }
                }
                BgResult::ConversionWake => {
                    let destinations = self.drain_converter();
                    if !destinations.is_empty() {
                        // Resolve tabs now, not when Convert was clicked. The user
                        // may have navigated, changed sort order or moved focus.
                        refresh_after_drain.extend(self.state.pane_tree.tiles.iter().filter_map(|(id, tile)| {
                            let Tile::Pane(pane) = tile else { return None };
                            let dir = pane.location.fs_dir()?;
                            destinations.contains(dir).then_some(*id)
                        }));
                    }
                }
                BgResult::VaultWake => { info.changed = true; }
                BgResult::DirListPreview {
                    tab,
                    op_id,
                    entries,
                } => {
                    if !self.listing_current(tab, op_id)
                        || self.tab_closing.contains_key(&tab)
                        || self.pane_closing.contains_key(&tab)
                    {
                        continue;
                    }
                    let handled_at = std::time::Instant::now();
                    super::fs_sync::nav_trace("preview_received", op_id, entries.len(), 0);
                    let mut entries = if self.ordinary_flat_parent(tab).is_some() && fldr_core::vault::public_listing(&entries) {
                        entries
                    } else {
                        self.private_folder_entries(entries)
                    };
                    if let Some(tab_data) = self.tab_data_for(tab).filter(|tab| tab.view_mode == fldr_model::settings::ViewMode::Details) {
                        self.sort_folder_statistics_entries(&mut entries, &tab_data.sort_col, &tab_data.sort_dir, tab_data.folder_order);
                    }
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if op_id == ts.last_nav_op_id
                            && ts.load_state == LoadState::Loading
                        {
                            if ts.collect_hidden {
                                ts.partition_hidden(&mut entries, self.state.settings.show_hidden);
                            }
                            self.file_filter_projections.remove(&tab);
                            if let Some((files, _)) = &mut ts.branch_progress {
                                *files = (*files).max(entries.len());
                            }
                            let count = entries.len();
                            self.mutate_tab(tab, |ts| ts.set_entries(entries.into()));
                            super::fs_sync::nav_trace("preview_applied", op_id, count, handled_at.elapsed().as_millis());
                            info.notify_panes.push(tab);
                        }
                    }
                }
                BgResult::PreviewDelayElapsed { tab, request, generation } => {
                    self.load_delayed_preview(tab, request, generation);
                }
                BgResult::TabWatcherReleased { tab, operation } => {
                    if self.moved_watchers.get(&tab) != Some(&operation) { continue; }
                    self.moved_watchers.remove(&tab);
                    let location = self.tab_data_for(tab).map(|data| data.location.clone());
                    if let Some(location) = location {
                        if let Some(path) = location.fs_dir() {
                            self.ensure_pane_watcher(tab, path.to_path_buf());
                        }
                        if self.state.tab_states.get(&tab).is_some_and(|state| state.last_nav_op_id == operation) {
                            self.spawn_list(tab, location);
                        }
                        info.notify_panes.push(tab);
                    }
                }
                BgResult::WatcherDisabled { pane, .. } => {
                    if let Some((tab, generation)) = pane {
                        if self.watchers.get(&tab).is_some_and(|watcher| watcher.generation == generation) {
                            self.watchers.remove(&tab);
                            info.notify_panes.push(tab);
                        }
                    }
                }
                BgResult::DirListExclusions { tab, op_id, has_excluded_items } => {
                    if let Some(state) = self.state.tab_states.get_mut(&tab).filter(|state| state.last_nav_op_id == op_id) {
                        state.has_excluded_items = has_excluded_items;
                        info.notify_panes.push(tab);
                    }
                }
                BgResult::GroupTimes { tab, version, times } => {
                    if let Some(state) = self.state.tab_states.get_mut(&tab) {
                        state.set_entry_times(version, std::sync::Arc::new(times));
                        info.notify_panes.push(tab);
                    }
                }
                BgResult::BranchProgress { tab, op_id, files, folders } => {
                    if self.listing_current(tab, op_id) {
                        if let Some(state) = self.state.tab_states.get_mut(&tab)
                            .filter(|s| s.branch_progress.is_some() && s.load_state == LoadState::Loading) {
                            state.branch_progress = Some((files, folders));
                            info.notify_panes.push(tab);
                        }
                    }
                }
                BgResult::DirListTiming { tab, op_id, elapsed } => {
                    if let Some(state) = self.state.tab_states.get_mut(&tab).filter(|state| state.last_nav_op_id == op_id) {
                        state.listing_elapsed = Some(elapsed);
                        info.notify_panes.push(tab);
                    }
                }
                BgResult::IconKeysReady(keys) => {
                    for key in keys { self.request_icon(key); }
                }
                BgResult::DirTypeLabels { tab, op_id, labels } => {
                    if let Some(state) = self.state.tab_states.get_mut(&tab).filter(|state| state.last_nav_op_id == op_id) {
                        state.install_type_labels(labels);
                        info.notify_panes.push(tab);
                    }
                }
                BgResult::BranchListed { tab, op_id, entries }
                | BgResult::DirListed { tab, op_id, entries } => {
                    if !self.listing_current(tab, op_id)
                        || self.tab_closing.contains_key(&tab)
                        || self.pane_closing.contains_key(&tab)
                    {
                        continue;
                    }
                    self.restored_tabs.finish(tab, op_id);
                    #[cfg(windows)]
                    if let Some(path) = self.tab_data_for(tab).and_then(|data| data.location.fs_dir()) {
                        crate::delete_diagnostics::listed(path);
                    }
                    let handled_at = std::time::Instant::now();
                    super::fs_sync::nav_trace("final_received", op_id, entries.len(), 0);
                    let mut entries = if branch || self.ordinary_flat_parent(tab).is_some() && fldr_core::vault::public_listing(&entries) {
                        entries
                    } else {
                        self.private_folder_entries(entries)
                    };
                    if let Some(ts) = self.state.tab_states.get_mut(&tab).filter(|ts| ts.collect_hidden) {
                        ts.partition_hidden(&mut entries, self.state.settings.show_hidden);
                    }
                    let network_server = self.is_network_server_pane(tab);
                    if let Some(data) = self.tab_data_for(tab) {
                        if network_server {
                            fldr_core::fs::list::sort_entries(&mut entries, &data.sort_col, &data.sort_dir, data.folder_order);
                        } else if data.view_mode == fldr_model::settings::ViewMode::Details {
                            self.sort_folder_statistics_entries(&mut entries, &data.sort_col, &data.sort_dir, data.folder_order);
                        }
                    }
                    if !self.watchers.contains_key(&tab) {
                        if let Some(path) = self.tab_data_for(tab).and_then(|data| data.location.fs_dir().map(Path::to_path_buf)) {
                            self.ensure_pane_watcher(tab, path);
                        }
                    }
                    crate::perf::count_by("bg.entries", entries.len() as u64);
                    let entries: std::sync::Arc<[_]> = entries.into();
                    {
                        let metadata = entries.clone();
                        let warm_icons = self.icon_theme.is_some();
                        let tx = self.tx.clone();
                        self.rt.spawn_blocking(move || {
                            if warm_icons { let _ = tx.send(BgResult::IconKeysReady(crate::icon_theme::collect_keys(&metadata))); }
                            let labels: std::collections::BTreeSet<_> = metadata.iter().map(crate::ui::views::details::entry_type_label).collect();
                            let _ = tx.send(BgResult::DirTypeLabels { tab, op_id, labels: labels.into_iter().collect() });
                        });
                    }
                    let mut fresh_navigation = false;
                    let is_miller = self.tab_data_for(tab).is_some_and(|pane| {
                        pane.view_mode == fldr_model::settings::ViewMode::Miller
                    });
                    let is_tree = self.selection_is_tree(tab);
                    // A user may have interacted with an early preview. Refresh
                    // both selection and viewport using the same identities as
                    // watcher changes. Superseded operations were filtered above.
                    self.file_filter_projections.remove(&tab);
                    if !branch && self.state.tab_states.get(&tab)
                        .is_some_and(|ts| !ts.pending_appear && !ts.entries.is_empty()) {
                        // A passive re-list (including completion or overflow) is
                        // subject to the same viewport rules as a precise delta.
                        self.mark_watcher_update(tab);
                    }
                    self.mutate_tab(tab, |ts| ts.set_directory_entries(entries));
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if op_id == ts.last_nav_op_id {
                            ts.network_listing_pending = false;
                            ts.branch_progress = None;
                            ts.load_state = LoadState::Loaded;
                            super::fs_sync::nav_trace("final_applied", op_id, ts.entries.len(), handled_at.elapsed().as_millis());
                            if !self.startup_listing_logged && tab == self.state.focused_tile {
                                self.startup_listing_logged = true;
                                tracing::info!(total_ms = self.startup_started.elapsed().as_millis(), tab = tab.0, focused = tab == self.state.focused_tile, entries = ts.entries.len(), "startup: first focused directory listing applied");
                            }
                            // Fresh navigation/create load → arm the item appear anim.
                            if ts.pending_appear {
                                fresh_navigation = true;
                                ts.appear_seq = ts.appear_seq.wrapping_add(1);
                                ts.pending_appear = false;
                            }
                            if !is_miller
                                && self
                                    .pending_select
                                    .as_ref()
                                    .is_some_and(|(pending_tab, _)| *pending_tab == tab)
                            {
                                if let Some((_, pending_path)) = self.pending_select.as_ref() {
                                    let after = ts.selection_paths(is_tree);
                                    if let Some(idx) =
                                        after.iter().position(|path| path == pending_path)
                                    {
                                        self.pending_select = None;
                                        ts.selection.selected.clear();
                                        ts.selection.selected.insert(idx);
                                        ts.selection.keyboard_cursor = Some(idx);
                                        ts.selection.selection_anchor = Some(idx);
                                        ts.selection.last_clicked_index = Some(idx);
                                        ts.selection.scroll_to_selected = true;
                                    }
                                }
                            }
                            // Batch rename: once every new name is listed, select them all.
                            if !is_miller {
                                if let Some((pane, paths, since)) = self.pending_batch_select.as_ref() {
                                    if *pane == tab {
                                        if since.elapsed() > std::time::Duration::from_secs(10) {
                                            self.pending_batch_select = None;
                                        } else {
                                            let after = ts.selection_paths(is_tree);
                                            let found: Vec<usize> = paths
                                                .iter()
                                                .filter_map(|p| after.iter().position(|a| a == p))
                                                .collect();
                                            if found.len() == paths.len() {
                                                self.pending_batch_select = None;
                                                ts.selection.selected.clear();
                                                ts.selection.selected.extend(found.iter().copied());
                                                let first = found.iter().copied().min();
                                                ts.selection.keyboard_cursor = first;
                                                ts.selection.selection_anchor = first;
                                                ts.selection.last_clicked_index = first;
                                            }
                                        }
                                    }
                                }
                            }
                            // Fresh navigation (not a watcher refresh) landed with no
                            // selection (no preserved path, no pending_select match) →
                            // select the first entry so a folder is never entered "blind".
                            if fresh_navigation
                                && ts.pending_reveal.is_none()
                                && ts.selection.selected.is_empty()
                                && !ts.entries.is_empty()
                            {
                                ts.selection.selected.insert(0);
                                ts.selection.keyboard_cursor = Some(0);
                                ts.selection.selection_anchor = Some(0);
                                ts.selection.last_clicked_index = Some(0);
                                ts.selection.scroll_to_selected = true;
                            }
                        }
                    }
                    if network_server && is_miller {
                        if let Some(location) = self.tab_data_for(tab).map(|tab| tab.location.clone()) {
                            self.spawn_miller_list(tab, location);
                        }
                    }
                    self.resolve_reveal(tab, true);
                    // Borrow of tab_states released — safe to request icons.
                    if self.state.tab_states.get(&tab).is_some_and(|ts| op_id == ts.last_nav_op_id && ts.search.active && !ts.search.query.is_empty()) {
                        self.refresh_search_in_place(tab);
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::MillerListed {
                    tab,
                    location,
                    op_id,
                    entries,
                    has_excluded_items,
                } => {
                    let entries = self.private_folder_entries(entries);
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if let Some(c) = ts
                            .miller
                            .columns
                            .iter_mut()
                            .enumerate()
                            .find(|(_, c)| c.location == location && c.op_id == op_id)
                        {
                            let (column, c) = c;
                            c.has_excluded_items = has_excluded_items;
                            c.set_entries(entries.into());
                            c.load_state = LoadState::Loaded;
                            if let Some(idx) = self
                                .pending_select
                                .as_ref()
                                .filter(|(pane, _)| *pane == tab)
                                .and_then(|(_, path)| {
                                    c.entries.iter().position(|entry| &entry.path() == path)
                                })
                            {
                                c.selection.clear();
                                c.selection.selected.insert(idx);
                                c.selection.keyboard_cursor = Some(idx);
                                c.selection.selection_anchor = Some(idx);
                                c.selection.last_clicked_index = Some(idx);
                                self.pending_select = None;
                                if let Some(scroll) = self.miller_scroll_handles.get(&(tab, column))
                                {
                                    if let Some(position) = c.visible_indices(&ts.filter, ts.show_files, ts.show_folders).iter().position(|i| *i == idx) {
                                        scroll.scroll_to_item(position, gpui::ScrollStrategy::Nearest);
                                    }
                                }
                            }
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::FolderSummaryReady { tab, op, version, summary } => {
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if ts.pending_summary == Some((op, version)) {
                            ts.install_summary(op, version, summary);
                            info.notify_panes.push(tab);
                        }
                    }
                }
                BgResult::TreeListed { tab, path, entries, op, origin } => {
                    let key = (tab, path.clone());
                    if self.tree_loading.get(&key) != Some(&op) { continue; }
                    self.tree_loading.remove(&key);
                    if !self.tab_data_for(tab).is_some_and(|data| data.location == origin) { continue; }
                    let entries = self.private_folder_entries(entries);
                    // Arriving children push the rows below them down.
                    self.mutate_tab(tab, |ts| {
                        ts.tree.children.insert(path, entries.into());
                    });
                    info.notify_panes.push(tab);
                }
                BgResult::FolderCompared { generation, result } => {
                    self.accept_folder_comparison(generation, result);
                    info.changed = true;
                }
                BgResult::RevealEntry { .. } => unreachable!("handled before watcher deltas"),
                BgResult::StartupFileParent { tab, op_id, path } => {
                    if self.tab_closing.contains_key(&tab) || self.pane_closing.contains_key(&tab) {
                        continue;
                    }
                    if self.state.tab_states.get(&tab).is_some_and(|ts| ts.last_nav_op_id == op_id) {
                        let folder_views = fldr_core::util::config::folder_view_prefs(self.state.profiles.active());
                        if let Some(Tile::Pane(pane)) = self.state.pane_tree.tiles.get_mut(tab) {
                            // The explicit startup path was a file. Preserve it before
                            // replacing the pane's location with its parent directory.
                            #[cfg(windows)]
                            if let Some(state) = self.state.tab_states.get_mut(&tab) {
                                state.pending_reveal = pane.location.fs_dir().map(Path::to_owned);
                            }
                            let location = Location::Directory(path.clone());
                            pane.location = location.clone();
                            super::nav::apply_folder_view_pref(pane, &folder_views);
                            if self.restored_tabs.finish(tab, op_id) {
                                self.watchers.remove(&tab);
                                self.restored_tabs.defer_directory(tab);
                                self.prioritize_restored_tab(tab);
                            } else {
                                self.ensure_pane_watcher(tab, path);
                                self.spawn_list(tab, location);
                            }
                            info.changed = true;
                            info.notify_panes.push(tab);
                        }
                    }
                }
                BgResult::DirListError { tab, op_id, error } => {
                    if !self.listing_current(tab, op_id)
                        || self.tab_closing.contains_key(&tab)
                        || self.pane_closing.contains_key(&tab)
                    {
                        continue;
                    }
                    self.restored_tabs.finish(tab, op_id);
                    tracing::warn!(tab = tab.0, op_id, %error, "directory listing failed");
                    let server = self.is_network_server_pane(tab);
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if op_id == ts.last_nav_op_id {
                            ts.network_listing_pending = false;
                            ts.load_state = LoadState::Error(error);
                            ts.pending_reveal = None;
                            if server {
                                ts.selection.clear();
                                ts.set_entries(std::sync::Arc::new([]));
                            }
                        }
                    }
                    if server {
                        if let Some(location) = self.tab_data_for(tab).map(|tab| tab.location.clone()) {
                            self.spawn_miller_list(tab, location);
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::FsChanges { directory, changes } => {
                    let changes: Vec<_> = changes.into_iter().filter_map(|change| {
                        use fldr_model::app_state::FsChange;
                        match change {
                            FsChange::Upsert(entry) => self.private_folder_entries(vec![entry]).pop().map(FsChange::Upsert),
                            FsChange::Rename { from, entry } => self.private_folder_entries(vec![entry]).pop()
                                .map(|entry| FsChange::Rename { from: from.clone(), entry }).or(Some(FsChange::Remove(from))),
                            other => Some(other),
                        }
                    }).collect();
                    for lens in self.space_lens.values_mut() { lens.apply_fs_changes(&changes); }
                    self.goto_index = None;
                    for change in &changes {
                        use fldr_model::app_state::FsChange;
                        match change {
                            FsChange::Remove(path) => {
                                self.thumb_textures.remove(path);
                                #[cfg(windows)]
                                self.invalidate_shell_overlay(path, true);
                            }
                            FsChange::Upsert(entry) => {
                                let path = entry.path();
                                self.thumb_textures.remove(&path);
                                #[cfg(windows)]
                                self.invalidate_shell_overlay(&path, false);
                            }
                            FsChange::Rename { from, entry } => {
                                let to = entry.path();
                                self.thumb_textures.remove(from);
                                self.thumb_textures.remove(&to);
                                #[cfg(windows)]
                                {
                                    self.invalidate_shell_overlay(from, true);
                                    self.invalidate_shell_overlay(&to, false);
                                }
                            }
                        }
                    }
                    // Only immediate children belong in directory rows. Keep recursive
                    // changes intact above for Space Lens and thumbnail invalidation.
                    let changes: Vec<_> = changes.into_iter().filter_map(|change|
                        direct_change(&directory, change)).collect();
                    if changes.is_empty() {
                        if let Some(tab) = checked_reveal { self.resolve_reveal(tab, false); }
                        continue;
                    }
                    // Index, statistics, thumbnails and Space Lens observed the
                    // complete stream above. Only postpone structural publication
                    // in ordinary file panes. Unrelated edits and navigation stay live.
                    let live = self.converter.as_ref().filter(|session|
                        checked_reveal.is_none() && session.publishing_to(&directory)
                    ).map(|session| changes.iter().filter(|change| !session.hold_output(change))
                        .cloned().collect::<Vec<_>>());
                    let renames = directory_renames(&changes);
                    let show_hidden = self.state.settings.show_hidden;
                    let ids: Vec<_> = self.state.tab_states.keys().copied().collect();
                    for id in ids {
                        if self.restored_tabs.is_pending(id) {
                            continue;
                        }
                        let Some(Tile::Pane(tab)) = self.state.pane_tree.tiles.get(id) else { continue; };
                        let (sort_col, sort_dir, folder_order) =
                            (tab.sort_col.clone(), tab.sort_dir.clone(), tab.folder_order);
                        // A direct-child delta can insert directories into a
                        // file-only recursive snapshot. Refresh it explicitly.
                        if tab.is_branch_view { continue; }
                        let listing = tab.location.fs_dir() == Some(directory.as_path());
                        let affected = listing
                            || self.state.tab_states.get(&id).is_some_and(|ts| {
                                ts.tree.children.contains_key(&directory)
                                    || ts.miller.columns.iter().any(|column| {
                                        column.location.fs_dir() == Some(directory.as_path())
                                    })
                            });
                        if !affected {
                            continue;
                        }
                        let changes = if listing && matches!(tab.view_mode,
                            fldr_model::settings::ViewMode::Grid | fldr_model::settings::ViewMode::Details
                            | fldr_model::settings::ViewMode::List) {
                            live.as_ref().unwrap_or(&changes)
                        } else { &changes };
                        if changes.is_empty() { continue; }
                        let background = listing && self.can_sort_flat_in_background(id, &sort_col);
                        let apply = |entries: &mut Vec<fldr_model::file_entry::FileEntry>| {
                            apply_directory_delta(entries, &changes);
                            if !show_hidden { entries.retain(|entry| !entry.is_hidden()); }
                            if !background { fldr_core::fs::list::sort_entries(entries, &sort_col, &sort_dir, folder_order); }
                        };
                        // One structural mutation: selection follows identity (renames
                        // included) and the first visible row stays put.
                        if listing { self.mark_watcher_update(id); }
                        self.mutate_tab_with(id, |path| renamed_path(path, &renames), |ts| {
                            if listing {
                                let mut entries = ts.entries.to_vec();
                                if ts.collect_hidden {
                                    entries.append(&mut ts.omitted);
                                    apply_directory_delta(&mut entries, &changes);
                                    ts.partition_hidden(&mut entries, show_hidden);
                                    if !background {
                                        fldr_core::fs::list::sort_entries(&mut entries, &sort_col, &sort_dir, folder_order);
                                    }
                                } else {
                                    apply(&mut entries);
                                }
                                ts.set_entries(entries.into());
                            }
                            for column in &mut ts.miller.columns {
                                if column.location.fs_dir() == Some(directory.as_path()) {
                                    let mut entries = column.entries.to_vec();
                                    apply(&mut entries);
                                    column.set_entries(entries.into());
                                }
                            }
                            if let Some(children) = ts.tree.children.get_mut(&directory) {
                                let mut entries = children.to_vec();
                                apply(&mut entries);
                                *children = entries.into();
                            }
                        });
                        if background {
                            self.schedule_flat_sort(id, (sort_col, sort_dir, folder_order));
                        }
                        self.file_filter_projections.remove(&id);
                        if checked_reveal == Some(id) {
                            self.resolve_reveal(id, false);
                        }
                        info.notify_panes.push(id);
                    }
                }
                BgResult::FsEvent(changed_path) => {
                    if fldr_core::fs::paths::is_recycle_bin_path(&changed_path) { self.refresh_recycle_bin_feedback(); }
                    self.goto_index = None;
                    // Refresh any pane watching the directory containing the changed path
                    let parent = changed_path.parent().map(std::path::Path::to_path_buf);
                    let to_refresh: Vec<TileId> = self
                        .watchers
                        .iter()
                        .filter(|(_, handle)| {
                            Some(&handle.watched_path) == parent.as_ref()
                                || handle.watched_path == changed_path
                        })
                        .map(|(&id, _)| id)
                        .collect();
                    for tile_id in to_refresh {
                        if let Some(Tile::Pane(p)) = self.state.pane_tree.tiles.get(tile_id) {
                            if p.is_branch_view { continue; }
                            if let Some(path) = p.location.fs_dir().map(|p| p.to_path_buf()) {
                                if self.converter.as_ref().is_some_and(|s| s.publishing_to(&path)) {
                                    continue; // One reconciliation when the worker finishes.
                                }
                                let col = p.sort_col.clone();
                                let dir = p.sort_dir.clone();
                                self.dispatch_list(tile_id, Location::Directory(path), col, dir);
                            }
                        }
                    }
                    // Miller cascades: re-list any column showing the changed dir.
                    // Only the pane root is watched, so deep-column
                    // changes from *external* programs still go unseen — per-column
                    // watchers if that ever matters.
                    let mut miller_refresh = Vec::new();
                    for (&tid, ts) in &self.state.tab_states {
                        for col in &ts.miller.columns {
                            let Some(dir) = col.location.fs_dir() else {
                                continue;
                            };
                            if Some(dir) == parent.as_deref() || dir == changed_path.as_path() {
                                miller_refresh.push((tid, col.location.clone()));
                            }
                        }
                    }
                    for (tid, loc) in miller_refresh {
                        self.spawn_miller_list(tid, loc);
                    }
                }
                BgResult::FolderSizeUpdate { tab, generation, report } => {
                    self.apply_folder_size(tab, generation, report);
                    // A scanned directory may be visible in a different tab/pane.
                    info.notify_all = true;
                }
                BgResult::FolderStatsLoaded(disk) => {
                    if let Some(disk) = disk {
                        self.context_info.stats.restore_disk(disk, Instant::now(), std::time::SystemTime::now());
                    }
                    self.context_info.stats_loaded = true;
                    self.context_info.stats.guard_restored();
                    self.validate_statistics();
                    self.arm_automatic_statistics();
                    self.resort_folder_statistics();
                    self.arm_stats_persistence();
                    info.notify_all = true;
                }
                BgResult::FolderStatsPersist => {
                    if self.stats_minimized {
                        self.context_info.stats_persist_armed = false;
                    } else if self.context_info.persist_stats_needs_retry() {
                        self.arm_stats_persistence();
                    }
                }
                BgResult::FolderStatsChanged(changes) => {
                    let changed = self.watched_statistics(changes);
                    info.changed |= changed;
                    info.notify_all |= changed;
                }
                #[cfg(windows)]
                BgResult::FolderViewport { tab, id, ticket, kind, revision, previous, hits } => {
                    info.notify_all |= self.apply_visible_sizes(tab, id, ticket, kind, revision, previous, hits);
                }
                BgResult::FolderStatsIndexed { generation, hits } => {
                    if !self.stats_minimized && generation == self.context_info.current_access_generation() {
                        for hit in hits { self.context_info.stats.install_visible(hit, Instant::now()); }
                        self.resort_folder_statistics();
                        info.changed = true;
                        info.notify_all = true;
                    }
                }
                BgResult::FolderStatsAccess { generation, checks } => {
                    let changed = self.statistics_access(generation, checks);
                    info.changed |= changed;
                    info.notify_all |= changed;
                }
                BgResult::AutomaticFolderStats => {
                    self.automatic_statistics_tick();
                }
                BgResult::FolderStatsStorage { path, kind, generation } => {
                    self.apply_statistics_storage(path, kind, generation);
                }
                BgResult::FolderStatsResort => {
                    self.context_info.stats_sort_armed = false;
                    self.resort_folder_statistics();
                    info.notify_all = true;
                }
                BgResult::ShortcutTargetReady { ticket, target } => {
                    if fldr_model::settings::shortcut_alpha(self.state.settings.shortcut_target_opacity) == 0.0 {
                        self.context_info.shortcuts.cancel();
                    }
                    self.context_info.shortcuts.complete(ticket, target, std::time::Instant::now());
                    info.notify_all = true;
                }
                BgResult::ContextMetadataReady { tab, generation, properties } => {
                    self.apply_context_metadata(tab, generation, properties);
                    // The bottom metadata row belongs to the cached outer tab shell.
                    info.notify_all = true;
                    info.notify_panes.push(tab);
                }
                BgResult::PreviewMetadataReady { tab, path, properties } => {
                    if !crate::ui::inspector::LEGACY_CONTENT { continue; }
                    if self.state.preview.paths.get(&tab) != Some(&path) {
                        continue;
                    }
                    self.state.preview.metadata.insert(tab, (path, properties));
                    info.notify_panes.push(tab);
                }
                BgResult::PreviewReady { tab, path, result } => {
                    if !crate::ui::inspector::LEGACY_CONTENT { continue; }
                    if fldr_core::vault::live::is_private(&path) && fldr_core::vault::live::mount_root(&path).is_none() { continue; }
                    if self.state.preview.paths.get(&tab) != Some(&path) {
                        continue;
                    }
                    // The decoded RGBA stays in `result`; the UI layer uploads it to a
                    // GPU texture and caches that handle on its own side (state holds no
                    // renderer texture).
                    self.state.preview.results.insert(tab, result);
                    self.state.preview.result_paths.insert(tab, path);
                    info.notify_panes.push(tab);
                }
                BgResult::MultiPreviewThumbnailReady {
                    tab,
                    key,
                    path,
                    rgba,
                    width,
                    height,
                } => {
                    if !crate::ui::inspector::LEGACY_CONTENT { continue; }
                    let Some(multi) = self.state.preview.multi.get_mut(&tab) else {
                        continue;
                    };
                    if multi.key != key
                        || !multi.paths.contains(&path)
                        || multi.images.iter().any(|(loaded, _)| loaded == &path)
                    {
                        continue;
                    }
                    multi.images.push((
                        path,
                        ImageData {
                            rgba,
                            width,
                            height,
                        },
                    ));
                    info.notify_panes.push(tab);
                }
                BgResult::ShellOverlayRefresh { at } => {
                    #[cfg(windows)]
                    { info.notify_all |= self.finish_shell_overlay_refresh(at); }
                    #[cfg(not(windows))]
                    let _ = at;
                }
                BgResult::ShellOverlayDispatch => {
                    #[cfg(windows)]
                    self.dispatch_shell_overlays();
                }
                BgResult::ShellOverlayReady { path, index, shortcut, artwork } => {
                    #[cfg(windows)]
                    {
                        let (changed, more_visible) =
                            self.apply_shell_overlay(&path, index, shortcut, artwork);
                        info.changed |= changed || more_visible;
                        if changed {
                            info.notify_panes.extend(self.affected_tabs_for_path(&path));
                        }
                        info.notify_all |= more_visible;
                    }
                    #[cfg(not(windows))]
                    let _ = (path, index, shortcut, artwork);
                }
                BgResult::ShellIconRetry => { info.notify_all = true; }
                BgResult::ShellIconReady { key, ticket, tiers } => {
                    #[cfg(windows)]
                    {
                        self.apply_shell_icon(key, ticket, tiers);
                        info.notify_all = true;
                    }
                    #[cfg(not(windows))]
                    let _ = (key, ticket, tiers);
                }
                BgResult::GridThumbnailReady {
                    path,
                    rgba,
                    width,
                    height,
                } => {
                    // Only the panes showing this path care about the texture;
                    // notify_all here repainted every pane per decoded thumbnail.
                    let tabs = self.affected_tabs_for_path(&path);
                    if path.is_absolute() && path.parent().is_none() {
                        info.notify_panes.extend(self.state.pane_tree.visible_panes().into_iter().filter(|id|
                            self.tab_data_for(*id).is_some_and(|tab|
                                tab.location == fldr_model::location::Location::ThisPc)));
                    }
                    // The folder preview's ring shows this file's thumbnail.
                    if self
                        .shown_preview_path(self.state.focused_tile)
                        .is_some_and(|dir| path.parent() == Some(dir.as_path()))
                    {
                        info.changed = true;
                    }
                    #[cfg(windows)]
                    let recycle_icon = path == Self::shell_recycle_bin_icon_key();
                    #[cfg(windows)]
                    if path == Self::this_pc_icon_key() { info.notify_all = true; }
                    #[cfg(windows)]
                    if Self::is_seafile_icon_key(&path) || path == Self::this_pc_icon_key() {
                        info.changed = true;
                    }
                    self.apply_grid_thumbnail(path, rgba, width, height);
                    info.notify_all |= std::mem::take(&mut self.thumbnail_waiting_for_slot);
                    #[cfg(windows)]
                    if recycle_icon {
                        if std::mem::take(&mut self.recycle_bin_icon_dirty) { self.load_shell_recycle_bin_icon(true); }
                        info.notify_all = true;
                    }
                    info.notify_panes.extend(tabs);
                }

                BgResult::SearchInPlaceResults { tab, gen, entries } => {
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if ts.search.accepts_recursive_result(gen) {
                            self.file_filter_projections.remove(&tab);
                            ts.set_entries(entries.into());
                            ts.filter.clear();
                            ts.search.status = fldr_model::tab::SearchStatus::Ready;
                            ts.search.error = None;
                            self.select_first_visible(tab);
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::SearchInPlaceError { tab, gen, error } => {
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if ts.search.accepts_recursive_result(gen) {
                            ts.search.status = fldr_model::tab::SearchStatus::Error;
                            ts.search.error = Some(error);
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::FolderFilterResults {
                    source,
                    tab,
                    gen,
                    query,
                    visible,
                    counts,
                } => {
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if ts.search.generation == gen
                            && ts.search.active
                            && !ts.search.recursive
                            && ts.search.query.trim() == query
                        {
                            ts.filter.clone_from(&query);
                            if ts.filter_source_current(source) {
                                ts.set_visible_filter_result(query, visible, counts);
                            } else {
                                ts.visible_valid = false;
                                ts.visible_indices();
                            }
                            ts.search.status = fldr_model::tab::SearchStatus::Ready;
                            ts.search.error = None;
                            self.select_first_visible(tab);
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::PathsDeleted(paths) => {
                    self.refresh_recycle_bin_feedback();
                    self.consume_completed_staged_paths(&paths);
                    info.notify_all = true;
                }
                #[cfg(windows)]
                BgResult::RecycleUndo(items) => {
                    self.state.ops.undo_stack.push(fldr_model::undo::UndoEntry::Recycled(items));
                }
                BgResult::ShowDeleteProgress(id) => {
                    if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
                        op.auto_show_popup = true;
                    }
                }
                #[cfg(windows)]
                BgResult::VirtualPaste { dest, result } => {
                    // Even a failed Shell drop can have published some items.
                    self.invalidate_folder_stats(Some(&dest));
                    refresh_after_drain.extend(self.affected_tabs_for_path(&dest));
                    if let Err(e) = result { self.toast_error(e); }
                    info.notify_all = true;
                }
                #[cfg(windows)]
                BgResult::ClipboardFile { tab, result } => {
                    match result {
                        Ok(path) => {
                            self.invalidate_folder_stats(Some(&path));
                            if self.tab_data_for(tab).and_then(|t| t.location.fs_dir()) == path.parent() {
                                self.pending_select = Some((tab, path.clone()));
                            }
                            if let Some(parent) = path.parent() {
                                refresh_after_drain.extend(self.affected_tabs_for_path(&parent.to_path_buf()));
                            }
                        }
                        Err(error) => self.toast_error(error),
                    }
                    info.notify_all = true;
                }
                BgResult::OpComplete {
                    id,
                    result,
                    affected_tabs,
                } => {
                    let op = self.state.ops.active_ops.remove(&id);
                    if op.as_ref().is_some_and(|op| op.label == rust_i18n::t!("op_emptying_bin") || op.label == rust_i18n::t!("op_deleting") || op.label == rust_i18n::t!("op_restoring")) {
                        self.refresh_recycle_bin_feedback();
                    }
                    self.operation_feedback.borrow_mut().finish(id);
                    let extraction = op.as_ref().filter(|job| job.extraction.is_some());
                    if let Some(job) = extraction {
                        // Info popups are intentionally disabled globally. Keep the
                        // terminal state briefly in Transfers, outside active_ops.
                        self.state.ops.extraction_notice = extraction_notice(job, &result);
                    }
                    if let Err(errors) = result {
                        for err in &errors {
                            if extraction.is_some() && err.kind == fldr_model::ops::OpErrorKind::Cancelled {
                                continue;
                            }
                            if self.pending_rename.as_ref().is_some_and(|(_, path, _)| path == &err.path) { self.pending_rename = None; }
                            if self.pending_select.as_ref().is_some_and(|(_, path)| path == &err.path) { self.pending_select = None; }
                            tracing::error!("Background operation failed: {}", err);
                            self.toast_error(crate::app::ops::op_error_text(err));
                        }
                    }
                    refresh_after_drain.extend(affected_tabs);
                    // refresh_tabs spawns new list_dir ops that produce DirListed
                    // events; notify all panes now so they can show loading state.
                    info.notify_all = true;
                    #[cfg(windows)]
                    if crate::delete_diagnostics::matches(id) {
                        use crate::delete_diagnostics::{self as diag, Key};
                        diag::mark(Key::ui_finished);
                        diag::add(Key::refresh, refresh_after_drain.len() as u64);
                        diag::snapshot("ui");
                    }
                }
                BgResult::ClipboardPerformed { effect, sequence, paths } => {
                    #[cfg(not(windows))]
                    let _ = sequence;
                    // A paste target consumed our clipboard cut/copy.
                    // effect 2 (MOVE) = unoptimized move: we must trash sources.
                    // effect 0 (NONE) = optimized move: target already moved them.
                    // effect 1 (COPY) = plain copy: nothing to do.
                    if effect == 2 || effect == 0 {
                        let was_cut = self.state.ops.clipboard.as_ref().is_some_and(|clip| {
                            #[cfg(windows)]
                            if sequence == 0 || clip.system_sequence != Some(sequence)
                                || sequence != crate::dnd::windows::ole_clipboard::sequence() { return false; }
                            clip.is_cut
                        });
                        if was_cut {
                            if effect == 2 {
                                // Quietly skip already-gone files: an optimized
                                // mover may still report MOVE for some targets.
                                self.delete_consumed_cut(paths.clone());
                            }
                            self.state.ops.clipboard = None;
                            self.state.system_cut_paths.clear();
                            #[cfg(windows)]
                            crate::dnd::windows::ole_clipboard::clear_if_current(sequence);
                            let affected = self.affected_tabs_for_paths(paths.iter());
                            refresh_after_drain.extend(affected);
                            info.notify_all = true;
                        }
                    }
                }
                BgResult::PathsRestored(paths) => {
                    self.refresh_recycle_bin_feedback();
                    self.operation_feedback.borrow_mut().complete(paths.iter().cloned(), Instant::now());
                    self.toast_info(rust_i18n::t!("op_restore_complete", count = paths.len()).into_owned());
                    info.notify_all = true;
                }
                BgResult::RecycleBinStatus(full) => {
                    self.recycle_bin_status_inflight = false;
                    self.recycle_bin_status_checked = true;
                    if let Some(full) = full { self.recycle_bin_full = Some(full); }
                    if std::mem::take(&mut self.recycle_bin_status_dirty) { self.refresh_recycle_bin_feedback(); }
                    info.notify_all = true;
                }
                BgResult::TransferComplete {
                    id,
                    kind,
                    origin,
                    report,
                    affected_tabs,
                } => {
                    self.state.ops.active_ops.remove(&id);
                    self.operation_feedback.borrow_mut().finish(id);
                    if let Some(notice) = report.recovery_notice {
                        tracing::warn!("external transfer recovery: {}", notice);
                        self.state.ops.recovery_notices.push(notice);
                        info.notify_all = true;
                        continue;
                    }
                    self.operation_feedback.borrow_mut().complete(report.completed.iter().map(|(_, dst)| dst.clone()), Instant::now());
                    for err in &report.errors {
                        tracing::error!("transfer: {}", err);
                        self.toast_error(crate::app::ops::op_error_text(err));
                    }
                    // Files cut in another app and pasted here: report the move
                    // back so the source clears its cut state — only when
                    // everything actually moved.
                    #[cfg(windows)]
                    if kind == fldr_model::ops::TransferKind::Move
                        && matches!(origin, fldr_model::ops::TransferOrigin::Paste | fldr_model::ops::TransferOrigin::PasteExternalCut)
                        && report.clipboard_sequence == Some(crate::dnd::windows::ole_clipboard::sequence()) {
                        if origin == fldr_model::ops::TransferOrigin::PasteExternalCut {
                            if let Some(content) = crate::dnd::windows::ole_clipboard::get_clipboard_files() {
                                if content.preferred_move
                                    && report.clipboard_sequence == Some(crate::dnd::windows::ole_clipboard::sequence())
                                    && report.fully_completed_sources(&content.paths) {
                                    if let Some(expected) = report.clipboard_sequence {
                                        crate::dnd::windows::ole_clipboard::acknowledge_external_cut(expected);
                                    }
                                }
                            }
                        } else if let Some(clip) = self.state.ops.clipboard.as_ref().filter(|clip|
                            clip.is_cut && clip.system_sequence == report.clipboard_sequence && !report.completed.is_empty()) {
                            let moved: std::collections::HashSet<_> = report.completed.iter().map(|(source, _)| source).collect();
                            let remaining: Vec<_> = clip.paths.iter().enumerate().filter(|(_, path)| !moved.contains(*path)).collect();
                            if remaining.len() != clip.paths.len() {
                                if remaining.is_empty() {
                                    if let Some(expected) = report.clipboard_sequence {
                                        crate::dnd::windows::ole_clipboard::clear_if_current(expected);
                                    }
                                    self.state.ops.clipboard = None;
                                    self.state.system_cut_paths.clear();
                                } else {
                                    let names = clip.target_names.as_ref().and_then(|names| remaining.iter()
                                        .map(|(index, _)| names.get(*index).cloned()).collect());
                                    let paths = remaining.into_iter().map(|(_, path)| path.clone()).collect();
                                    for path in moved {
                                        self.state.system_cut_paths.remove(&crate::ui::drag_hover::drop_path_key(path));
                                    }
                                    if report.clipboard_sequence == Some(crate::dnd::windows::ole_clipboard::sequence()) {
                                        self.set_clipboard_with_names(paths, names, true);
                                    }
                                }
                            }
                        }
                    }
                    #[cfg(unix)]
                    if (origin == fldr_model::ops::TransferOrigin::PasteExternalCut
                        || (kind == fldr_model::ops::TransferKind::Move
                            && origin == fldr_model::ops::TransferOrigin::Paste))
                        && report.errors.is_empty()
                        && !report.completed.is_empty()
                    {
                        self.state.ops.clipboard = None;
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            let _ = cb.clear();
                        }
                    }
                    if report.cancelled {
                        if report.completed.is_empty() {
                            self.toast_info(rust_i18n::t!("op_cancelled").into_owned());
                        } else {
                            self.toast_error(rust_i18n::t!("op_cancelled_partial", done = report.completed.len()).into_owned());
                        }
                    } else if !report.skipped.is_empty() || !report.errors.is_empty() {
                        self.toast_info(rust_i18n::t!("op_transfer_summary", done = report.completed.len(), skipped = report.skipped.len(), failed = report.errors.len()).into_owned());
                    } else if !report.completed.is_empty() {
                        self.toast_info(
                            rust_i18n::t!("op_transfer_complete", count = report.completed.len())
                                .into_owned(),
                        );
                    }
                    if !report.completed.is_empty() {
                        if matches!(origin, fldr_model::ops::TransferOrigin::DndInternal
                            | fldr_model::ops::TransferOrigin::DndInternalRightButton
                            | fldr_model::ops::TransferOrigin::DndExternal) {
                            let sources = report.completed.iter().map(|(src, _)| src.clone()).collect::<Vec<_>>();
                            self.consume_completed_staged_paths(&sources);
                        }
                        // Tags follow files moved within the app (real pairs,
                        // so this survives conflict renames).
                        if kind == fldr_model::ops::TransferKind::Move {
                            for (src, dst) in &report.completed {
                                let _ = self.tag_db_tx.send(
                                    fldr_core::fs::tag_db::TagDbCmd::RenamePath {
                                        old: src.clone(),
                                        new: dst.clone(),
                                    },
                                );
                            }
                        }
                        // Undo records what actually happened; undo/redo runs
                        // don't re-record themselves.
                        if origin != fldr_model::ops::TransferOrigin::Undo {
                            if !report.reversible.is_empty() {
                                self.state.ops.undo_stack.push(fldr_model::undo::UndoEntry::VerifiedTransfer {
                                    kind, items: report.reversible.clone(),
                                });
                            }
                        }
                    }
                    let mut refresh = self.affected_tabs_for_paths(report.completed.iter().flat_map(|(source, destination)| [source, destination]));
                    refresh.extend(affected_tabs);
                    refresh_after_drain.extend(refresh);
                    #[cfg(all(windows, feature = "external-transfer-lab"))]
                    if let Some(receipt) = report.external_copy_receipt {
                        self.rt.spawn_blocking(move || {
                            if let Err(error) = std::fs::remove_file(&receipt) {
                                tracing::warn!(%error, path = %receipt.display(), "external Copy receipt cleanup");
                            }
                        });
                    }
                    info.notify_all = true;
                }
                BgResult::ExtractionProgress {
                    id, archive, preparing, done, total, bytes_done, bytes_total, current_file,
                } => {
                    if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
                        op.extraction_progress(
                            archive, preparing, (done, total), (bytes_done, bytes_total), current_file,
                        );
                    }
                }
                BgResult::ExtractionTick { id } => {
                    if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
                        if let Some(status) = op.extraction.as_mut() {
                            if status.tick(Instant::now()) {
                                tracing::warn!(
                                    id, preparing = status.preparing, files = op.done,
                                    bytes = op.bytes_done, idle_seconds = status.idle_seconds,
                                    "No extraction update. Still waiting for the worker"
                                );
                            }
                        }
                    }
                }
                BgResult::OpProgress {
                    id,
                    done,
                    total,
                    bytes_done,
                    bytes_total,
                    current_file,
                } => {
                    if let Some(op) = self.state.ops.active_ops.get_mut(&id) {
                        op.done = done;
                        op.total = total;
                        op.bytes_done = bytes_done;
                        op.bytes_total = bytes_total;
                        op.current_file = current_file;
                    }
                }
                BgResult::TagAssignmentComplete { tag, paths, result } => {
                    self.operation_feedback.borrow_mut().finish_tag(tag, &paths);
                    match result {
                        Ok(()) => {
                            self.state.tag_cache.assign_local(tag, &paths);
                            self.operation_feedback.borrow_mut().complete(paths.iter().cloned(), Instant::now());
                            let staged = paths.iter().filter(|path| self.dropzone_pending_tags.get(*path) == Some(&tag)).cloned().collect::<Vec<_>>();
                            self.consume_completed_staged_paths(&staged);
                            self.toast_info(rust_i18n::t!("tags_assignment_complete", count = paths.len()).into_owned());
                        }
                        Err(error) => {
                            tracing::error!(%error, "tag assignment failed");
                            for path in &paths { if self.dropzone_pending_tags.get(path) == Some(&tag) { self.dropzone_pending_tags.remove(path); } }
                            self.toast_error(rust_i18n::t!("tags_assignment_failed").into_owned());
                        }
                    }
                    info.notify_all = true;
                }
                BgResult::TagDefinitions(defs) => {
                    self.state.tag_cache.apply_definitions(defs);
                }
                BgResult::TagsForPaths { tags } => {
                    // Scope the repaint to panes whose dir contains a tagged path.
                    let mut tabs = std::collections::HashSet::new();
                    for path in tags.keys() {
                        tabs.extend(self.affected_tabs_for_path(path));
                    }
                    self.state.tag_cache.apply_for_paths(tags);
                    info.notify_panes.extend(tabs);
                }
                BgResult::PathsForTag { tag, paths } => {
                    self.populate_tag_tabs(tag, paths);
                    info.notify_all = true;
                }
                BgResult::ContentResults { gen, mut paths } => {
                    // Drop stale batches from a superseded query generation.
                    if gen == self.content_gen {
                        self.content_results.append(&mut paths);
                    }
                }
                BgResult::GotoServiceResults { gen, query, results, complete } => {
                    if gen == self.goto_service_generation.load(std::sync::atomic::Ordering::SeqCst) {
                        let entries: Vec<fldr_core::search::nucleo_pool::IndexEntry> = results
                            .into_iter()
                            .map(|(path, is_dir)| fldr_core::search::nucleo_pool::IndexEntry { path, is_dir })
                            .collect();
                        self.goto_service_cache = Some((query, std::sync::Arc::new(entries), complete));
                        // Interactive Goto consumes one page per keystroke, even
                        // when the service index is still loading.
                        self.goto_service_inflight = None;
                        info.changed = true;
                    }
                }
                BgResult::GotoServiceFailed { gen, query } => {
                    if gen == self.goto_service_generation.load(std::sync::atomic::Ordering::SeqCst) {
                        self.goto_service_failed = Some(query);
                        self.goto_service_inflight = None;
                        info.changed = true;
                    }
                }
                BgResult::DeviceMounted(path) => {
                    fldr_core::fs::udisks::invalidate();
                    self.navigate(self.state.focused_tile, path);
                }
                BgResult::DeviceActionFailed(error) => {
                    tracing::warn!("device action failed: {error}");
                }
                BgResult::VolumeSnapshot(volumes) => {
                    self.apply_volume_snapshot(volumes);
                    info.notify_all = true;
                }
                BgResult::DevicesChanged => {
                    #[cfg(windows)]
                    { self.portable.request_discovery(); info.notify_all = true; }
                    fldr_core::fs::udisks::invalidate();
                    self.request_volume_snapshot();
                }
                BgResult::ExtCommandDone {
                    ext_id,
                    error,
                    dirs,
                } => {
                    self.handle_ext_bg(ext_id, error, dirs);
                }
                BgResult::ExtShowQuickPick { items, reply_tx } => {
                    self.state.overlay.show_ext_palette = true;
                    self.state.overlay.ext_palette_items = items;
                    self.state.overlay.ext_palette_reply = Some(reply_tx);
                    self.state.overlay.ext_palette_state.reset();
                    // Fresh input + host so the pick opens empty, re-subscribed
                    // and with the open animation (mirrors OpenPalette/Goto).
                    self.ext_palette_input = None;
                    self.palette_host = None;
                    self.palette_closing = None;
                    info.changed = true;
                }
                BgResult::ArchiveListed {
                    tab,
                    op_id,
                    entries,
                    ..
                } => {
                    self.restored_tabs.finish(tab, op_id);
                    if self.tab_closing.contains_key(&tab) || self.pane_closing.contains_key(&tab) {
                        continue;
                    }
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if op_id == ts.last_nav_op_id {
                            self.file_filter_projections.remove(&tab);
                            ts.set_entries(entries.into());
                            ts.load_state = LoadState::Loaded;
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::ArchiveListError { tab, op_id, error } => {
                    self.restored_tabs.finish(tab, op_id);
                    if self.tab_closing.contains_key(&tab) || self.pane_closing.contains_key(&tab) {
                        continue;
                    }
                    if let Some(ts) = self.state.tab_states.get_mut(&tab) {
                        if op_id == ts.last_nav_op_id {
                            ts.load_state = LoadState::Error(error);
                        }
                    }
                    info.notify_panes.push(tab);
                }
                BgResult::GridThumbnailRetry => {
                    self.thumbnail_retry_at = None;
                    info.notify_all = true;
                }
                BgResult::GridThumbnailSkipped { path } => {
                    let tabs = self.affected_tabs_for_path(&path);
                    self.apply_thumb_skipped(path);
                    info.notify_all |= std::mem::take(&mut self.thumbnail_waiting_for_slot);
                    info.notify_panes.extend(tabs);
                }
                BgResult::ExtToolInstalled {
                    tool,
                    tab,
                    path,
                    result,
                } => match result {
                    Ok(()) => {
                        self.reload_ext_registry();
                        if !crate::ui::inspector::LEGACY_CONTENT { continue; }
                        self.state.preview.clear(tab);
                        self.load_preview_gpui(tab, path);
                        info.notify_panes.push(tab);
                    }
                    Err(error) => {
                        self.state.preview.result_paths.insert(tab, path);
                        self.state.preview.results.insert(
                            tab,
                            fldr_model::preview_cache::PreviewResult::Error(format!(
                                "Could not install {}: {}",
                                crate::ui::inspector::tool_label(&tool),
                                error
                            )),
                        );
                        info.notify_panes.push(tab);
                    }
                },
                BgResult::AppUpdateAvailable { version, url } => {
                    self.toast_info(rust_i18n::t!("fileop_update_available", version = version, url = url).into_owned());
                }
                BgResult::LicenseChanged(result) => match result {
                    Ok(message) => self.toast_info(message),
                    Err(error) => self.toast_error(error),
                },
                BgResult::CrashReportSent(result) => match result {
                    Ok(message) => self.toast_info(message),
                    Err(message) => {
                        // Allow a retry once the connection is back.
                        self.crash_report_sent = false;
                        self.toast_error(message);
                    }
                },
                BgResult::ExtLocalInstalled(result) => {
                    self.handle_ext_local_installed(result);
                }
                #[cfg(feature = "provider-host")]
                other => self.handle_cloud_bg(other),
            }
        }
        let hidden = self.update_hidden_operation_notices();
        if !hidden.is_empty() { info.changed = true; info.notify_panes.extend(hidden); }
        // Directory refreshes can reorder or remove the edited entry. Rendering
        // follows its path; release focus if that path no longer exists here.
        if let Some(edit) = self.rename_edit.as_ref() {
            let present = self.state.tab_states.get(&edit.pane).is_some_and(|ts| {
                if self
                    .tab_data_for(edit.pane)
                    .is_some_and(|tab| tab.view_mode == fldr_model::settings::ViewMode::Miller)
                {
                    ts.miller
                        .columns
                        .iter()
                        .any(|col| col.entries.iter().any(|entry| entry.path() == edit.path))
                } else {
                    ts.entries.iter().any(|entry| entry.path() == edit.path)
                }
            });
            if !present {
                info.notify_panes.push(edit.pane);
                self.rename_edit = None;
                info.notify_all = true;
            }
        }
        if !refresh_after_drain.is_empty() {
            self.refresh_tabs(refresh_after_drain.into_iter().collect());
        }
        info.changed |= self.sync_folder_comparison();
        info
    }
}

type DirectoryRenames = std::collections::HashMap<PathBuf, PathBuf>;

fn directory_renames(changes: &[fldr_model::app_state::FsChange]) -> DirectoryRenames {
    use fldr_model::app_state::FsChange;
    // Follow each identity backwards exactly once. An intervening removal
    // breaks the chain, and a replaced destination must not inherit the
    // later moves of the new occupant. Batch swaps keep both identities.
    let mut renames = DirectoryRenames::new();
    for change in changes.iter().rev() {
        match change {
            FsChange::Rename { from, entry } => {
                let to = entry.path();
                let end = renames.remove(&to).unwrap_or(to);
                renames.insert(from.clone(), end);
            }
            FsChange::Remove(path) => { renames.remove(path); }
            FsChange::Upsert(_) => {}
        }
    }
    renames
}

fn renamed_path(path: PathBuf, renames: &DirectoryRenames) -> PathBuf {
    renames.get(&path).cloned().unwrap_or(path)
}

fn direct_change(directory: &Path, change: fldr_model::app_state::FsChange) -> Option<fldr_model::app_state::FsChange> {
    use fldr_model::app_state::FsChange::*;
    let direct = |path: &Path| path.parent() == Some(directory);
    match change {
        Rename { from, entry } => match (direct(&from), direct(&entry.path())) {
            (true, true) => Some(Rename { from, entry }),
            (true, false) => Some(Remove(from)),
            (false, true) => Some(Upsert(entry)),
            _ => None,
        },
        Upsert(entry) => direct(&entry.path()).then_some(Upsert(entry)),
        Remove(path) => direct(&path).then_some(Remove(path)),
    }
}

fn apply_directory_delta(entries: &mut Vec<fldr_model::file_entry::FileEntry>, changes: &[fldr_model::app_state::FsChange]) {
    use fldr_model::app_state::FsChange;
    let mut slots: Vec<_> = std::mem::take(entries).into_iter().map(Some).collect();
    let mut positions: std::collections::HashMap<_, _> = slots.iter().enumerate()
        .map(|(index, entry)| (entry.as_ref().unwrap().path(), index)).collect();
    for change in changes {
        let mut remove = |path: &std::path::Path| {
            if let Some(index) = positions.remove(path) { slots[index] = None; }
        };
        let entry = match change {
            FsChange::Remove(path) => { remove(path); continue; }
            FsChange::Rename { from, entry } => {
                remove(from);
                remove(&entry.path());
                entry
            }
            FsChange::Upsert(entry) => entry,
        };
        let index = *positions.entry(entry.path()).or_insert(slots.len());
        if index == slots.len() { slots.push(Some(entry.clone())); }
        else { slots[index] = Some(entry.clone()); }
    }
    entries.extend(slots.into_iter().flatten());
}

fn extraction_notice(
    op: &fldr_model::ops::OpState,
    result: &Result<(), Vec<fldr_model::ops::OpError>>,
) -> Option<Toast> {
    let message = match result {
        Ok(()) => format!("{} · {} · {}", rust_i18n::t!("fs_sync_extracted"),
            rust_i18n::t!("inspector_files_count", count = op.done),
            fldr_core::util::display::format_size(op.bytes_done)),
        Err(errors) if errors.iter().any(|e| e.kind == fldr_model::ops::OpErrorKind::Cancelled) => {
            rust_i18n::t!("op_cancelled_partial", done = op.done).into_owned()
        }
        // A failure has its own actionable error toast.
        Err(_) => return None,
    };
    Some(Toast::new(message, ToastKind::Info))
}

fn toast_alive(toast: &Toast) -> bool {
    toast.created_at.elapsed() < toast_ttl(toast.kind)
}

fn toast_ttl(kind: ToastKind) -> Duration {
    match kind {
        ToastKind::Info => Duration::from_secs(4),
        ToastKind::Error => Duration::from_secs(10),
    }
}

#[cfg(test)]
mod tests {
    use super::{toast_alive, Toast, ToastKind};
    use std::time::{Duration, Instant};

    fn entry(name: &str, bytes: u64) -> fldr_model::file_entry::FileEntry {
        fldr_model::file_entry::FileEntry::from(fldr_model::file_entry::FileEntryData {
            name: name.into(), path: name.into(),
            kind: fldr_model::file_entry::FileKind::File, size: Some(bytes), modified: None,
            _is_hidden: false, _is_symlink: false, archive_root: None, recycle_info: None,
        })
    }

    #[test]
    fn watcher_rejects_descendants_and_converts_moves_to_local_changes() {
        use fldr_model::app_state::FsChange::*;
        let root = std::path::Path::new("root");
        assert!(super::direct_change(root, Upsert(entry("root/sub/foreign", 1))).is_none());
        assert!(super::direct_change(root, Upsert(entry("other/foreign", 1))).is_none());
        assert!(matches!(super::direct_change(root, Rename {
            from: "root/local".into(), entry: entry("other/out", 1)
        }), Some(Remove(_))));
        assert!(matches!(super::direct_change(root, Rename {
            from: "other/out".into(), entry: entry("root/local", 1)
        }), Some(Upsert(_))));
    }

    #[test]
    fn watcher_selection_follows_swaps_but_does_not_follow_reused_temporary_names() {
        use fldr_model::app_state::FsChange::{Rename, Remove, Upsert};
        use std::path::Path;
        let moves = super::directory_renames(&[
            Rename { from: "a".into(), entry: entry("park", 1) },
            Rename { from: "b".into(), entry: entry("a", 2) },
            Rename { from: "park".into(), entry: entry("b", 1) },
        ]);
        assert_eq!(super::renamed_path("a".into(), &moves), Path::new("b"));
        assert_eq!(super::renamed_path("b".into(), &moves), Path::new("a"));
        let moves = super::directory_renames(&[
            Remove("a".into()), Upsert(entry("a", 9)),
            Rename { from: "a".into(), entry: entry("other", 9) },
            Rename { from: "scratch".into(), entry: entry("a", 3) },
        ]);
        assert_eq!(super::renamed_path("a".into(), &moves), Path::new("a"));
        assert_eq!(super::renamed_path("scratch".into(), &moves), Path::new("a"));
    }

    #[test]
    fn watcher_deltas_replace_metadata_remove_and_rename_without_duplicates() {
        use fldr_model::app_state::FsChange;
        let mut entries = vec![entry("a", 1), entry("b", 2), entry("c", 3)];
        let changes = vec![FsChange::Upsert(entry("a", 10)),
            FsChange::Rename { from: "b".into(), entry: entry("d", 2) },
            FsChange::Remove("c".into()), FsChange::Upsert(entry("e", 5)),
            FsChange::Upsert(entry("e", 6))];
        super::apply_directory_delta(&mut entries, &changes);
        assert_eq!(entries.iter().map(|entry| (entry.name.as_str(), entry.size())).collect::<Vec<_>>(),
            vec![("a", Some(10)), ("d", Some(2)), ("e", Some(6))]);
        assert_eq!(super::renamed_path("b".into(), &super::directory_renames(&changes)), std::path::PathBuf::from("d"));
    }

    #[test]
    fn extraction_completion_distinguishes_cancellation_and_failure() {
        use fldr_model::ops::{OpError, OpErrorKind, OperationManager};
        let mut ops = OperationManager::default();
        let (id, _) = ops.start_extraction("example".into());
        let job = &ops.active_ops[&id];
        let failure = |kind| Err(vec![OpError { path: "example".into(), kind }]);
        let success = super::extraction_notice(job, &Ok(())).unwrap();
        let cancelled = super::extraction_notice(job, &failure(OpErrorKind::Cancelled)).unwrap();
        assert_ne!(success.message, cancelled.message);
        assert!(super::extraction_notice(job, &failure(OpErrorKind::DiskFull)).is_none());
    }

    #[test]
    fn toast_lifetimes_match_kind() {
        assert!(!toast_alive(&Toast {
            message: String::new(),
            kind: ToastKind::Info,
            created_at: Instant::now() - Duration::from_secs(5),
        }));
        assert!(toast_alive(&Toast {
            message: String::new(),
            kind: ToastKind::Error,
            created_at: Instant::now() - Duration::from_secs(5),
        }));
    }
}
