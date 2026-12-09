//! Bounded, asynchronous Windows Shell overlay cache.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atlas_model::app_state::BgResult;
use gpui::{point, px, size, Bounds, Pixels, RenderImage, Window};

use crate::app::App;
use crate::ui::inspector::rgba_to_render_image;

const MAX_PENDING: usize = 4;
const MAX_STATUS: usize = 4096;
const STATUS_TTL: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const REFRESH_COALESCE: Duration = Duration::from_secs(1);
const NAME_INDICATOR_WIDTH: f32 = 18.0;
const NAME_INDICATOR_SIDE: f32 = 13.0;
const SHORTCUT_INDICATOR_SIDE: f32 = 9.0;

type Status = Option<(u8, bool)>;

pub(crate) struct OverlayCache {
    refresh: Option<(Instant, tokio::task::AbortHandle)>,
    dispatch_scheduled: bool,
    more_visible: bool,
    status: lru::LruCache<PathBuf, (Status, Instant)>,
    visible_candidates: HashSet<PathBuf>,
    pending: HashSet<PathBuf>,
    invalidated: HashSet<PathBuf>,
    artwork: HashMap<u8, Arc<RenderImage>>,
}

impl Default for OverlayCache {
    fn default() -> Self {
        Self {
            refresh: None,
            dispatch_scheduled: false,
            more_visible: false,
            status: lru::LruCache::new(NonZeroUsize::new(MAX_STATUS).unwrap()),
            visible_candidates: HashSet::new(),
            pending: HashSet::new(),
            invalidated: HashSet::new(),
            artwork: HashMap::new(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Overlay {
    texture: Arc<RenderImage>,
    pub(crate) shortcut: bool,
}

impl App {
    fn schedule_shell_overlay_refresh(&mut self, deadline: Instant) {
        let at = deadline + REFRESH_COALESCE;
        if self.shell_overlay_cache.refresh.as_ref().is_some_and(|(pending, _)| *pending <= at) {
            return;
        }
        if let Some((_, pending)) = self.shell_overlay_cache.refresh.take() {
            pending.abort();
        }

        let tx = self.tx.clone();
        let task = self.rt.spawn(async move {
            tokio::time::sleep_until(at.into()).await;
            let _ = tx.send(BgResult::ShellOverlayRefresh { at });
        });
        self.shell_overlay_cache.refresh = Some((at, task.abort_handle()));
    }

    pub(crate) fn finish_shell_overlay_refresh(&mut self, at: Instant) -> bool {
        if self.shell_overlay_cache.refresh.as_ref().is_some_and(|(pending, _)| *pending == at) {
            self.shell_overlay_cache.refresh = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn shell_overlay(&self, path: &Path) -> Option<Overlay> {
        if atlas_core::vault::live::is_private(path) {
            return None;
        }
        let cache = &self.shell_overlay_cache;
        let (index, shortcut) = cache.status.peek(path)?.0?;
        let texture = cache.artwork.get(&index)?.clone();
        Some(Overlay { texture, shortcut })
    }

    pub(crate) fn request_shell_overlays_for_rows(
        &mut self,
        pane: atlas_model::pane::TabId,
        rows: &[usize],
    ) {
        use atlas_model::file_entry::FileKind;

        let Some(tab) = self.state.tab_states.get(&pane) else { return; };
        let paths: Vec<_> = rows.iter()
            .filter_map(|i| tab.entries.get(*i))
            .filter(|entry| matches!(entry.kind(), FileKind::File | FileKind::Dir | FileKind::Symlink))
            .map(|entry| entry.path())
            .collect();
        for path in paths {
            self.request_shell_overlay(&path);
        }
    }

    pub(crate) fn request_shell_overlay(&mut self, path: &Path) {
        if !path.is_absolute()
            || atlas_core::vault::live::is_private(path)
            || atlas_model::location::is_network_root(path)
        {
            return;
        }

        let cache = &mut self.shell_overlay_cache;
        if cache.pending.contains(path) {
            return;
        }
        if let Some((_, deadline)) = cache.status.get(path).copied()
            .filter(|(_, deadline)| Instant::now() < *deadline)
        {
            self.schedule_shell_overlay_refresh(deadline);
            return;
        }
        if cache.pending.len() >= MAX_PENDING {
            cache.more_visible = true;
            return;
        }
        if cache.visible_candidates.len() < MAX_STATUS && !cache.visible_candidates.contains(path) {
            cache.visible_candidates.insert(path.to_path_buf());
        }

        if !cache.dispatch_scheduled {
            cache.dispatch_scheduled = true;
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                // Coalesce candidates from the rendered panes before admitting work.
                tokio::time::sleep(Duration::from_millis(32)).await;
                let _ = tx.send(BgResult::ShellOverlayDispatch);
            });
        }
    }

    pub(crate) fn invalidate_shell_overlay(&mut self, path: &Path, removed: bool) {
        let cache = &mut self.shell_overlay_cache;
        if cache.pending.contains(path) {
            cache.invalidated.insert(path.to_path_buf());
        }
        if removed {
            cache.visible_candidates.remove(path);
            cache.status.pop(path);
        } else if let Some((_, retry_at)) = cache.status.get_mut(path) {
            *retry_at = Instant::now();
        }
    }

    pub(crate) fn dispatch_shell_overlays(&mut self) {
        let cache = &mut self.shell_overlay_cache;
        cache.dispatch_scheduled = false;
        let available = MAX_PENDING.saturating_sub(cache.pending.len());
        let mut candidates: Vec<_> = cache.visible_candidates.drain().collect();
        cache.more_visible |= candidates.len() > available;
        // Give entries without results priority, then refresh the most overdue.
        candidates.sort_unstable_by(|a, b| {
            let due = |path: &Path| cache.status.peek(path).map(|(_, at)| *at);
            due(a).cmp(&due(b)).then_with(|| a.cmp(b))
        });

        let known_artwork: Vec<_> = cache.artwork.keys().copied().collect();
        for path in candidates.into_iter().take(available) {
            cache.pending.insert(path.clone());
            let source = path.clone();
            let known_artwork = known_artwork.clone();
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                let result = tokio::task::spawn_blocking(move || {
                    crate::shell_thumb::shell_overlay(&source, &known_artwork)
                })
                .await
                .ok()
                .flatten();
                let (index, shortcut, artwork) = match result {
                    Some((index, shortcut, artwork)) => (Some(index), shortcut, artwork),
                    None => (None, false, None),
                };
                let _ = tx.send(BgResult::ShellOverlayReady { path, index, shortcut, artwork });
            });
        }
    }

    pub(crate) fn apply_shell_overlay(
        &mut self,
        path: &Path,
        index: Option<u8>,
        shortcut: bool,
        artwork: Option<(Vec<u8>, usize, usize)>,
    ) -> (bool, bool) {
        let cache = &mut self.shell_overlay_cache;
        cache.pending.remove(path);
        // A slow Shell handler in one slot must not idle the other slots.
        let more_visible = std::mem::take(&mut cache.more_visible);
        if cache.invalidated.remove(path) {
            return (false, true);
        }
        if atlas_core::vault::live::is_private(path) {
            return (cache.status.pop(path).is_some(), more_visible);
        }

        if let (Some(index), Some((rgba, w, h))) = (index, artwork) {
            if let Some(texture) = rgba_to_render_image(&rgba, w, h) {
                cache.artwork.entry(index).or_insert(texture);
            }
        }

        let previous = cache.status.peek(path).and_then(|(status, _)| *status);
        let (status, delay) = match index {
            Some(0) => (None, STATUS_TTL),
            Some(i) if cache.artwork.contains_key(&i) => (Some((i, shortcut)), STATUS_TTL),
            _ => (previous, RETRY_DELAY),
        };
        let deadline = Instant::now() + delay;
        cache.status.put(path.to_path_buf(), (status, deadline));
        self.schedule_shell_overlay_refresh(deadline);
        (status != previous, more_visible)
    }
}

impl Overlay {
    pub(crate) fn paint(&self, slot: Bounds<Pixels>, window: &mut Window) {
        let natural = self.texture.size(0);
        let w = i32::from(natural.width) as f32;
        let h = i32::from(natural.height) as f32;
        let scale = (f32::from(slot.size.width) / w).min(f32::from(slot.size.height) / h);
        let image_size = size(px(w * scale), px(h * scale));
        let bounds = Bounds {
            origin: point(
                slot.origin.x + (slot.size.width - image_size.width) / 2.0,
                slot.origin.y + (slot.size.height - image_size.height) / 2.0,
            ),
            size: image_size,
        };
        let _ = window.paint_image(bounds, bounds, gpui::Corners::default(), self.texture.clone(), 0, false);
    }

    pub(crate) fn name_width(&self, available: f32) -> f32 {
        if !self.shortcut && available >= 2.0 * NAME_INDICATOR_WIDTH {
            NAME_INDICATOR_WIDTH
        } else {
            0.0
        }
    }

    pub(crate) fn paint_name_indicator(&self, bounds: Bounds<Pixels>, window: &mut Window) -> Pixels {
        let width = self.name_width(f32::from(bounds.size.width));
        if width > 0.0 {
            let side = px(NAME_INDICATOR_SIDE).min(bounds.size.height);
            self.paint(Bounds {
                origin: point(bounds.origin.x, bounds.origin.y + (bounds.size.height - side) / 2.0),
                size: size(side, side),
            }, window);
        }
        px(width)
    }

    pub(crate) fn paint_shortcut(&self, bounds: Bounds<Pixels>, zoom: f32, window: &mut Window) {
        if self.shortcut {
            let side = px(SHORTCUT_INDICATOR_SIDE * zoom.clamp(0.85, 1.25))
                .min(bounds.size.width.min(bounds.size.height));
            if side > px(0.0) {
                self.paint(Bounds {
                    origin: point(bounds.origin.x, bounds.bottom() - side),
                    size: size(side, side),
                }, window);
            }
        }
    }
}
