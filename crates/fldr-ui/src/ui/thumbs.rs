//! Downscaled grid thumbnails.
//!
//! The Grid view used to paint image cells with `img(path)`, which makes gpui decode
//! every file at full resolution and keep a full-size GPU texture — brutal for a
//! folder of hundreds of large photos. Instead, the visible cells request a small
//! thumbnail that is decoded + resized off-thread (`request_thumbnail`), uploaded to
//! a cached `Arc<RenderImage>` (UI-side only — `state` never holds a renderer handle),
//! and reused on every later frame. Requests are virtualized: only the cells the grid
//! actually builds ask for a thumbnail.

use crate::app::App;
use crate::ui::inspector::owned_rgba_to_render_image;
use fldr_model::app_state::BgResult;
use gpui::{point, px, size, Bounds, Corners, Pixels, Point, RenderImage};
use gpui::ColorExt as _;
use gpui_component::ActiveTheme as _;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// UI-side cache entry for one path's grid thumbnail.
#[derive(Clone)]
pub enum ThumbState {
    /// A decode task is in flight; render the placeholder glyph meanwhile.
    Loading { retry: bool },
    /// Ready to paint.
    Ready(Arc<RenderImage>),
    /// Decode failed or produced nothing. A later request may retry.
    Missing(std::time::Instant),
}

impl ThumbState {
    fn after_failure(previous: Option<&Self>, wake: impl FnOnce() -> std::time::Instant) -> Self {
        // Share a single delayed wakeup for the first miss. A permanently
        // undecodable visible file must not repeatedly wake the idle window.
        // Further attempts remain eligible on normal draws after the cooldown.
        let retry_at = match previous {
            Some(Self::Loading { retry: true } | Self::Missing(_)) => {
                std::time::Instant::now() + THUMB_RETRY_DELAY
            }
            _ => wake(),
        };
        Self::Missing(retry_at)
    }
}

type ThumbnailPixels = (Vec<u8>, usize, usize);

#[cfg(windows)]
enum ShellIconSource {
    Local(PathBuf),
    Association(Option<String>),
}

fn thumbnail_worker_result(
    path: PathBuf,
    result: Result<Result<Option<ThumbnailPixels>, ()>, tokio::task::JoinError>,
) -> BgResult {
    let pixels = match result {
        // Only a viewport cancellation may be retried on the very next draw.
        Ok(Err(())) => return BgResult::GridThumbnailSkipped { path },
        Ok(Ok(pixels)) => pixels,
        Err(error) => {
            tracing::debug!(?error, "thumbnail worker failed");
            None
        }
    };
    let (rgba, width, height) = pixels.unwrap_or_default();
    BgResult::GridThumbnailReady { path, rgba, width, height }
}

/// Longest edge (px) of the decoded thumbnail. Generous vs. the largest zoom step so
/// it still looks crisp, but a tiny fraction of a full-res photo's pixels.
// With global zoom (up to 3x) stacked on per-pane thumbnail size (up to
// 384px), a cell can now render well past this cap and look soft. 256 halves the
// worst-case blur cheaply; a fully dynamic decode resolution is a bigger change.
const THUMB_MAX_EDGE: u32 = 256;
pub(crate) const THUMB_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShellImageKind {
    Thumbnail,
    ThumbnailOrIcon,
    SeafileIcon,
}

/// Max concurrent *extension* thumbnailer processes (ffmpeg/magick/…). A large folder
/// of videos must not spawn hundreds of processes at once; over-cap requests are simply
/// dropped and re-issued on the next frame (the cell isn't cached yet).
pub(crate) const MAX_EXT_THUMB_INFLIGHT: usize = 8;

/// Max concurrent native image decodes. Over-cap requests are dropped and re-issued
/// next frame (no Loading marker inserted), keeping the blocking pool free for
/// directory listing while preventing a burst of hundreds of simultaneous decodes.
pub(crate) const MAX_NATIVE_THUMB_INFLIGHT: usize = 16;

/// Aspect-fit without upscaling; leave ten percent of the slot height as air.
pub(crate) fn thumbnail_size(natural_w: f32, natural_h: f32, slot_w: f32, slot_h: f32) -> (f32, f32) {
    let scale = (slot_w.max(0.0) / natural_w.max(1.0))
        .min(slot_h.max(0.0) * 0.90 / natural_h.max(1.0)).min(1.0);
    ((natural_w * scale).round().max(1.0), (natural_h * scale).round().max(1.0))
}

/// Largest rect with the texture's own aspect that fits `slot`, centered. Shell
/// icons are cropped to their visible art (a folder is wider than tall), so an
/// icon slot must contain the texture, never stretch it to a square.
pub(crate) fn contain_bounds(texture: &RenderImage, slot: Bounds<Pixels>) -> Bounds<Pixels> {
    let natural = texture.size(0);
    let (nw, nh) = (i32::from(natural.width).max(1) as f32, i32::from(natural.height).max(1) as f32);
    let (sw, sh) = (f32::from(slot.size.width), f32::from(slot.size.height));
    let scale = (sw / nw).min(sh / nh);
    let (w, h) = (nw * scale, nh * scale);
    Bounds {
        origin: point(slot.origin.x + px((sw - w) * 0.5), slot.origin.y + px((sh - h) * 0.5)),
        size: size(px(w), px(h)),
    }
}

/// Shared by retained and DG surfaces: every preview texture (including PDF,
/// video, RAW and extension previews) gets the same inner one-pixel outline.
pub(crate) fn paint_thumbnail(
    window: &mut gpui::Window,
    cx: &gpui::App,
    texture: &Arc<RenderImage>,
    center: Point<Pixels>,
    slot_w: f32,
    slot_h: f32,
) {
    paint_thumbnail_state(window, cx, texture, center, slot_w, slot_h, false);
}

/// Same as [`paint_thumbnail`] with a hover state. The frame is two hairlines so it
/// reads on any theme and any image edge: an inner neutral line that separates the
/// picture from its frame, and an outer ring tinted from the theme (foreground at
/// rest, accent on hover).
pub(crate) fn paint_thumbnail_state(
    window: &mut gpui::Window,
    cx: &gpui::App,
    texture: &Arc<RenderImage>,
    center: Point<Pixels>,
    slot_w: f32,
    slot_h: f32,
    hovered: bool,
) {
    let natural = texture.size(0);
    let (width, height) = thumbnail_size(i32::from(natural.width) as f32,
        i32::from(natural.height) as f32, slot_w, slot_h);
    let bounds = Bounds {
        origin: point(px((f32::from(center.x) - width * 0.5).round()),
            px((f32::from(center.y) - height * 0.5).round())),
        size: size(px(width), px(height)),
    };
    let corners = Corners::all(px(3.0));
    let _ = window.paint_image(bounds, bounds, corners, texture.clone(), 0, false);
    let theme = cx.theme();
    let dark = theme.is_dark();
    let inner = gpui::black().opacity(if dark { 0.35 } else { 0.12 });
    window.paint_quad(gpui::outline(bounds, inner, Default::default()).corner_radii(corners));
    let ring_bounds = bounds.dilate(px(1.0));
    let ring = if hovered {
        theme.accent.opacity(if dark { 0.75 } else { 0.65 })
    } else {
        theme.foreground.opacity(if dark { 0.16 } else { 0.14 })
    };
    window.paint_quad(
        gpui::outline(ring_bounds, ring, Default::default()).corner_radii(Corners::all(px(4.0))),
    );
}

#[tokio::test]
async fn thumbnail_worker_failure_uses_cooldown_while_viewport_skip_can_retry() {
    let path = PathBuf::from("image.raw");
    assert!(matches!(thumbnail_worker_result(path.clone(), Ok(Err(()))),
        BgResult::GridThumbnailSkipped { .. }));
    let job = tokio::spawn(std::future::pending());
    job.abort();
    assert!(matches!(thumbnail_worker_result(path.clone(), job.await),
        BgResult::GridThumbnailReady { rgba, width: 0, height: 0, .. } if rgba.is_empty()));
    let decoded = Ok(Ok(Some((vec![1, 2, 3, 4], 1, 1))));
    assert!(matches!(thumbnail_worker_result(path, decoded),
        BgResult::GridThumbnailReady { rgba, width: 1, height: 1, .. } if rgba == [1, 2, 3, 4]));
}

#[test]
fn repeated_thumbnail_failures_do_not_rearm_the_idle_timer() {
    use std::time::Instant;
    let cache = super::thumbnail_cache::ThumbnailCache::new(1);
    let path = std::path::PathBuf::from("corrupt.jpg");
    let mut wakes = 0;
    for _ in 0..10 {
        assert!(!cache.contains_key(&path));
        cache.begin_loading(path.clone());
        let miss = ThumbState::after_failure(cache.get(&path).as_ref(), || {
            wakes += 1;
            Instant::now() + THUMB_RETRY_DELAY
        });
        cache.insert(path.clone(), miss);
        assert!(cache.contains_key(&path));
        // Advance the cache deadline without sleeping or scheduling real work.
        cache.insert(path.clone(), ThumbState::Missing(Instant::now()));
    }
    assert_eq!(wakes, 1);
    // A watcher invalidation gives a replaced file a fresh retry.
    cache.remove(&path);
    cache.begin_loading(path.clone());
    ThumbState::after_failure(cache.get(&path).as_ref(), || {
        wakes += 1;
        Instant::now() + THUMB_RETRY_DELAY
    });
    assert_eq!(wakes, 2);
}

#[cfg(test)]
mod geometry_tests {
    use super::thumbnail_size;
    #[test]
    fn landscape_portrait_and_small_previews_keep_their_proportions() {
        assert_eq!(thumbnail_size(400.0, 200.0, 100.0, 100.0), (100.0, 50.0));
        assert_eq!(thumbnail_size(200.0, 400.0, 100.0, 100.0), (45.0, 90.0));
        assert_eq!(thumbnail_size(20.0, 10.0, 100.0, 100.0), (20.0, 10.0));
    }
}

fn thumbnail_limits(minimized: bool, eco_background: bool) -> (usize, usize) {
    if minimized { (0, 0) }
    else if eco_background { (2, 1) }
    else { (MAX_NATIVE_THUMB_INFLIGHT, MAX_EXT_THUMB_INFLIGHT) }
}

#[test]
fn thumbnail_concurrency_tracks_window_activity() {
    assert_eq!(thumbnail_limits(false, false), (16, 8));
    assert_eq!(thumbnail_limits(false, true), (2, 1));
    for eco in [true, false] { assert_eq!(thumbnail_limits(true, eco), (0, 0)); }
}

impl App {
    fn thumbnail_limits(&self) -> (usize, usize) {
        if self.eco_cleared && !self.thumb_textures.has_decode_headroom() {
            return (0, 0);
        }
        thumbnail_limits(self.stats_minimized, self.was_inactive && self.state.settings.eco_mode)
    }

    pub(crate) fn request_recycle_bin_status(&mut self, refresh: bool) {
        if !refresh && self.recycle_bin_status_checked { return; }
        if self.recycle_bin_status_inflight {
            self.recycle_bin_status_dirty |= refresh;
            return;
        }
        self.recycle_bin_status_inflight = true;
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let full = tokio::task::spawn_blocking(|| {
                #[cfg(windows)]
                { crate::shell_thumb::recycle_bin_contains_items() }
                #[cfg(not(windows))]
                { fldr_core::fs::recycle_bin::contains_items() }
            }).await.ok().flatten();
            let _ = tx.send(BgResult::RecycleBinStatus(full));
        });
    }

    pub(crate) fn refresh_recycle_bin_feedback(&mut self) {
        self.request_recycle_bin_status(true);
        #[cfg(windows)]
        {
            let key = Self::shell_recycle_bin_icon_key();
            if self.ext_thumb_inflight.contains(&key) {
                self.recycle_bin_icon_dirty = true;
            } else if self.native_file_icons() {
                self.load_shell_recycle_bin_icon(true);
            }
        }
    }
    #[cfg(target_os = "windows")]
    pub(crate) fn shell_folder_icon_key() -> PathBuf {
        PathBuf::from("__fldr_shell_folder_icon__")
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_recycle_bin_icon_key() -> PathBuf {
        PathBuf::from("__fldr_shell_recycle_bin_icon__")
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_folder_icon(&self) -> Option<Arc<crate::icon_theme::MultiResIcon>> {
        self.shell_icons.get(&Self::shell_folder_icon_key()).cloned().flatten()
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_recycle_bin_icon(&self) -> Option<Arc<RenderImage>> {
        self.grid_thumbnail(&Self::shell_recycle_bin_icon_key())
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_folder_icon(&mut self) {
        let folder = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        self.request_shell_icon_tiers(Self::shell_folder_icon_key(), folder, false);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_folder_icon_for_path(&self, path: &std::path::Path) -> Option<Arc<crate::icon_theme::MultiResIcon>> {
        self.shell_icons.get(&crate::ui::icon_requests::folder_key(path)).cloned().flatten()
            .or_else(|| self.shell_folder_icon())
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_folder_icon_for_path(&mut self, path: &std::path::Path) {
        if fldr_core::vault::live::is_private(path) { return; }
        self.request_shell_folder_icon();
        if fldr_model::location::is_network_root(path) { return; }
        self.request_shell_icon_tiers(crate::ui::icon_requests::folder_key(path), path.to_path_buf(), true);
    }

    #[cfg(target_os = "windows")]
    fn request_shell_icon_tiers(&mut self, key: PathBuf, source: PathBuf, per_path: bool) {
        self.queue_shell_icon(key, per_path, ShellIconSource::Local(source));
    }

    #[cfg(windows)]
    pub(crate) fn request_shell_association(&mut self, key: PathBuf, extension: Option<String>) {
        self.queue_shell_icon(key, true, ShellIconSource::Association(extension));
    }

    #[cfg(windows)]
    fn queue_shell_icon(&mut self, key: PathBuf, per_path: bool, source: ShellIconSource) {
        /// Max concurrent Shell icon extractions; over-cap requests retry next frame.
        const MAX_SHELL_ICON_INFLIGHT: usize = 8;
        /// Max cached per-file icons (exe/lnk/…); oldest are evicted.
        const MAX_PER_PATH_ICONS: usize = 512;
        if self.shell_icons.contains_key(&key)
            || self.shell_icon_inflight.load(std::sync::atomic::Ordering::Relaxed)
                >= MAX_SHELL_ICON_INFLIGHT
        {
            return;
        }
        let Some(ticket) = self.shell_icon_requests.begin(&key, std::time::Instant::now()) else { return; };
        self.shell_icons.insert(key.clone(), None);
        if per_path {
            self.shell_icon_lru.push_back(key.clone());
            while self.shell_icon_lru.len() > MAX_PER_PATH_ICONS {
                if let Some(old) = self.shell_icon_lru.pop_front() {
                    self.shell_icons.remove(&old);
                    self.shell_icon_requests.forget(&old);
                }
            }
        }
        let tx = self.tx.clone();
        let inflight = self.shell_icon_inflight.clone();
        inflight.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let compact = per_path && !key.to_string_lossy().starts_with("__fldr_shell_folder__");
        let grid_native = key.to_string_lossy().starts_with("__fldr_grid__");
        self.rt.spawn(async move {
            let tiers = tokio::task::spawn_blocking(move || match source {
                ShellIconSource::Association(ext) => crate::shell_thumb::shell_association_icon_tiers(ext.as_deref()),
                ShellIconSource::Local(path) if grid_native => crate::shell_thumb::shell_grid_icon_tiers(&path),
                ShellIconSource::Local(path) => crate::shell_thumb::shell_icon_tiers(&path, compact),
            })
            .await
            .unwrap_or_default();
            inflight.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            let _ = tx.send(BgResult::ShellIconReady { key, ticket, tiers });
        });
    }

    /// Apply a finished multi-tier Shell icon (called from the bg-result drain).
    #[cfg(target_os = "windows")]
    pub(crate) fn apply_shell_icon(&mut self, key: PathBuf, ticket: u64, tiers: Vec<(Vec<u8>, usize, usize)>) {
        let tier_count = tiers.len();
        let imgs: Vec<_> = tiers
            .into_iter()
            .filter_map(|(rgba, w, h)| owned_rgba_to_render_image(rgba, w, h))
            .collect();
        let icon = match imgs.len() {
            4 => Some(Arc::new(crate::icon_theme::MultiResIcon {
                small: imgs[0].clone(),
                medium: imgs[1].clone(),
                large: imgs[2].clone(),
                full: imgs[3].clone(),
            })),
            // Grid-only native artwork: 32, 48 and jumbo, without resampling.
            3 if key.to_string_lossy().starts_with("__fldr_grid__") && tier_count == 3 => Some(Arc::new(crate::icon_theme::MultiResIcon {
                small: imgs[0].clone(),
                medium: imgs[1].clone(),
                large: imgs[2].clone(),
                full: imgs[2].clone(),
            })),
            // Compact per-file icon: the 64px tier serves every larger size.
            2 if !key.to_string_lossy().starts_with("__fldr_grid__") => Some(Arc::new(crate::icon_theme::MultiResIcon {
                small: imgs[0].clone(),
                medium: imgs[1].clone(),
                large: imgs[1].clone(),
                full: imgs[1].clone(),
            })),
            _ => None,
        };
        // Reject evicted/re-requested results, even when the path key is reused.
        if !self.shell_icon_requests.complete(&key, ticket, icon.is_some(), std::time::Instant::now()) {return;}
        if icon.is_some() { self.shell_icons.insert(key, icon); }
        else {
            self.shell_icons.remove(&key); // Retry transient misses after cooldown.
            let tx = self.tx.clone();
            self.rt.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let _ = tx.send(BgResult::ShellIconRetry);
            });
            self.shell_icon_lru.retain(|old| old != &key);
        }
    }

    /// Key of the shared Windows file-type icon for `path` (one per extension; per
    /// path for types whose icon is embedded in the file).
    #[cfg(target_os = "windows")]
    pub(crate) fn shell_type_icon_key(path: &std::path::Path) -> PathBuf {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext.is_empty() || matches!(ext.as_str(), "exe" | "lnk" | "ico" | "scr" | "url" | "cur" | "msi") {
            PathBuf::from(format!("__fldr_shell_icon__{}", path.display()))
        } else {
            PathBuf::from(format!("__fldr_shell_icon__.{ext}"))
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_type_icon(
        &self,
        path: &std::path::Path,
    ) -> Option<Arc<crate::icon_theme::MultiResIcon>> {
        self.shell_icons.get(&Self::shell_type_icon_key(path)).cloned().flatten()
    }

    #[cfg(target_os = "windows")]
    fn shell_grid_icon_key(path: &std::path::Path) -> PathBuf {
        PathBuf::from(format!("__fldr_grid__{}", Self::shell_type_icon_key(path).to_string_lossy()))
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn shell_grid_icon(&self, path: &std::path::Path) -> Option<Arc<crate::icon_theme::MultiResIcon>> {
        self.shell_icons.get(&Self::shell_grid_icon_key(path)).cloned().flatten()
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_grid_icon(&mut self, path: &std::path::Path) {
        let type_key = Self::shell_type_icon_key(path);
        let per_path = !type_key.to_string_lossy().starts_with("__fldr_shell_icon__.");
        let key = Self::shell_grid_icon_key(path);
        self.request_shell_icon_tiers(key.clone(), path.to_path_buf(), per_path);
        // If unavailable or cooling down after a failure, retain the old fallback.
        if !self.shell_icons.contains_key(&key) {
            self.request_shell_type_icon(path);
        }
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_type_icon(&mut self, path: &std::path::Path) {
        let key = Self::shell_type_icon_key(path);
        let per_path = key.to_string_lossy().starts_with("__fldr_shell_icon__") && !key.to_string_lossy().starts_with("__fldr_shell_icon__.");
        self.request_shell_icon_tiers(key, path.to_path_buf(), per_path);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_recycle_bin_icon(&mut self) {
        self.load_shell_recycle_bin_icon(false);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn load_shell_recycle_bin_icon(&mut self, refresh: bool) {
        self.load_place_icon(Self::shell_recycle_bin_icon_key(), "::{645FF040-5081-101B-9F08-00AA002F954E}", refresh);
    }

    #[cfg(windows)]
    pub(crate) fn this_pc_icon_key() -> PathBuf {
        PathBuf::from("__fldr_shell_this_pc_icon__")
    }

    #[cfg(windows)]
    pub(crate) fn request_this_pc_icon(&mut self) {
        self.load_place_icon(Self::this_pc_icon_key(), "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}", false);
    }

    #[cfg(windows)]
    fn load_place_icon(&mut self, key: PathBuf, parsing_name: &'static str, refresh: bool) {
        if (!refresh && self.thumb_textures.contains_key(&key))
            || self.ext_thumb_inflight.contains(&key)
            || self.ext_thumb_inflight.len() >= self.thumbnail_limits().1
        {
            return;
        }
        if !self.thumb_textures.contains_key(&key) {
            self.thumb_textures.begin_loading(key.clone());
        }
        self.ext_thumb_inflight.insert(key.clone());
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::shell_thumb::shell_virtual_icon(
                    parsing_name,
                    THUMB_MAX_EDGE,
                )
            })
            .await
            .ok()
            .flatten();
            let bg = match result {
                Some((rgba, width, height)) => BgResult::GridThumbnailReady {
                    path: key,
                    rgba,
                    width,
                    height,
                },
                None => BgResult::GridThumbnailReady {
                    path: key,
                    rgba: Vec::new(),
                    width: 0,
                    height: 0,
                },
            };
            let _ = tx.send(bg);
        });
    }

    #[cfg(not(target_os = "windows"))]
    pub(crate) fn request_shell_recycle_bin_icon(&mut self) {}

    /// Ensure a thumbnail decode is requested for `path`. If the native-decode cap is
    /// reached the request is silently dropped (the cell will re-request next frame
    /// because no Loading marker is inserted). The task checks `thumb_wanted` before
    /// the expensive decode; if the path left the viewport it sends `GridThumbnailSkipped`
    /// so the Loading marker is cleared and the cell can re-request when visible again.
    pub(crate) fn request_thumbnail(&mut self, path: &std::path::Path) {
        if self.thumb_textures.contains_key(path)
            || self.native_thumb_inflight.contains(path)
            || self.ext_thumb_inflight.contains(path)
        {
            return;
        }
        if self.native_thumb_inflight.len() >= self.thumbnail_limits().0 {
            self.thumbnail_waiting_for_slot = true;
            return;
        }
        let path = path.to_path_buf();
        self.thumb_textures.begin_loading(path.clone());
        self.native_thumb_inflight.insert(path.clone());
        let tx = self.tx.clone();
        let wanted = self.thumb_wanted.clone();
        self.rt.spawn(async move {
            let report = path.clone();
            // A HEIF without an embedded thumbnail may require every grid tile.
            static HEIF: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            let permit = if fldr_core::fs::preview::heif::supported(&path) {
                HEIF.acquire().await.ok()
            } else { None };
            let bg = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                if !wanted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&path)
                {
                    return BgResult::GridThumbnailSkipped { path };
                }
                decode_thumbnail(&path, THUMB_MAX_EDGE)
            })
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(?error, "native thumbnail worker failed");
                BgResult::GridThumbnailReady { path: report, rgba: Vec::new(), width: 0, height: 0 }
            });
            let _ = tx.send(bg);
        });
    }

    /// Remove `path` from the thumbnail cache (called when a decode was skipped because
    /// the path left the viewport), so the cell can re-request it when visible again.
    pub(crate) fn apply_thumb_skipped(&mut self, path: PathBuf) {
        if self.ext_thumb_inflight.remove(&path) || self.native_thumb_inflight.remove(&path) {
            self.thumb_textures.remove(&path);
        }
    }

    /// Request a thumbnail produced by an extension thumbnailer (`run_tmpl` is the
    /// command template). Idempotent and throttled: skips if already known or if the
    /// external-process cap is reached (re-issued next frame). On completion it reports
    /// via the same `BgResult::GridThumbnailReady` path as native decodes.
    pub(crate) fn request_ext_thumbnail(
        &mut self,
        path: &std::path::Path,
        run_tmpl: String,
        tools: HashMap<String, PathBuf>,
    ) {
        if fldr_core::vault::live::is_private(path) { return; }
        if self.thumb_textures.contains_key(path)
            || self.native_thumb_inflight.contains(path)
            || self.ext_thumb_inflight.contains(path)
        {
            return;
        }
        if self.ext_thumb_inflight.len() >= self.thumbnail_limits().1 {
            self.thumbnail_waiting_for_slot = true;
            return;
        }
        let path = path.to_path_buf();
        self.thumb_textures.begin_loading(path.clone());
        self.ext_thumb_inflight.insert(path.clone());
        let tx = self.tx.clone();
        let wanted = self.thumb_wanted.clone();
        self.rt.spawn(async move {
            let report = path.clone();
            if !wanted
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&path)
            {
                let _ = tx.send(BgResult::GridThumbnailSkipped { path: report });
                return;
            }
            let wanted_check = wanted.clone();
            let result = tokio::task::spawn_blocking(move || {
                if fldr_core::fs::preview::is_cloud_placeholder(&path) { return Ok(None); }
                if !wanted_check
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&path)
                {
                    return Err(());
                }
                #[cfg(target_os = "linux")]
                if let Some(thumb) = fldr_core::fs::preview::freedesktop_thumbnail(&path, THUMB_MAX_EDGE) {
                    return Ok(Some(thumb));
                }
                let thumb = fldr_core::ext::runner::run_thumbnail(
                    &path,
                    &run_tmpl,
                    &tools,
                    THUMB_MAX_EDGE,
                );
                Ok(thumb)
            })
            .await;

            let _ = tx.send(thumbnail_worker_result(report, result));
        });
    }

    /// Request a thumbnail produced by the Windows Shell thumbnail cache
    /// (`IShellItemImageFactory`).  Covers videos, RAW photos, HEIC, PDF, etc. — any
    /// format that has a registered Windows thumbnail provider.  Shares the extension
    /// inflight cap so we never exceed `MAX_EXT_THUMB_INFLIGHT` concurrent COM calls.
    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_thumbnail(&mut self, path: &std::path::Path) {
        self.request_shell_image(path, ShellImageKind::Thumbnail, false);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_shell_thumbnail_or_icon(&mut self, path: &std::path::Path) {
        self.request_shell_image(path, ShellImageKind::ThumbnailOrIcon, false);
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_seafile_icon(&mut self, path: &std::path::Path) {
        self.request_shell_image(path, ShellImageKind::SeafileIcon, false);
    }

    const SEAFILE_ICON_SUFFIX: &str = "|Seafile sidebar icon";

    pub(crate) fn seafile_icon_key(path: &std::path::Path) -> PathBuf {
        let mut key = path.as_os_str().to_os_string();
        key.push(Self::SEAFILE_ICON_SUFFIX);
        key.into()
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn is_seafile_icon_key(path: &std::path::Path) -> bool {
        path.as_os_str().as_encoded_bytes().ends_with(Self::SEAFILE_ICON_SUFFIX.as_bytes())
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn request_visible_shell_thumbnail(&mut self, path: &std::path::Path) {
        self.request_shell_image(path, ShellImageKind::Thumbnail, true);
    }

    #[cfg(target_os = "windows")]
    fn request_shell_image(
        &mut self,
        path: &std::path::Path,
        kind: ShellImageKind,
        visible_only: bool,
    ) {
        if fldr_core::vault::live::is_private(path) || fldr_model::location::is_network_root(path) { return; }
        let key = if kind == ShellImageKind::SeafileIcon {
            Self::seafile_icon_key(path)
        } else {
            path.to_path_buf()
        };
        if self.thumb_textures.contains_key(&key)
            || self.native_thumb_inflight.contains(&key)
            || self.ext_thumb_inflight.contains(&key)
        {
            return;
        }
        if self.ext_thumb_inflight.len() >= self.thumbnail_limits().1 {
            self.thumbnail_waiting_for_slot = true;
            return;
        }
        let path = path.to_path_buf();
        self.thumb_textures.begin_loading(key.clone());
        self.ext_thumb_inflight.insert(key.clone());
        let tx = self.tx.clone();
        let wanted = self.thumb_wanted.clone();
        self.rt.spawn(async move {
            let report = key;
            if visible_only
                && !wanted
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&path)
            {
                let _ = tx.send(BgResult::GridThumbnailSkipped { path: report });
                return;
            }
            let wanted_check = wanted.clone();
            let result = tokio::task::spawn_blocking(move || {
                if visible_only
                    && !wanted_check
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .contains(&path)
                {
                    return Err(());
                }
                let thumb = match kind {
                    ShellImageKind::Thumbnail => crate::shell_thumb::shell_thumbnail(&path, THUMB_MAX_EDGE),
                    ShellImageKind::ThumbnailOrIcon => crate::shell_thumb::shell_thumbnail_or_icon(&path, THUMB_MAX_EDGE),
                    ShellImageKind::SeafileIcon => crate::shell_thumb::seafile_sidebar_icon(&path, THUMB_MAX_EDGE),
                };
                Ok(thumb)
            })
            .await;

            let _ = tx.send(thumbnail_worker_result(report, result));
        });
    }

    /// Look up an already-decoded thumbnail texture for `path`, if ready.
    pub(crate) fn grid_thumbnail(&self, path: &std::path::Path) -> Option<Arc<RenderImage>> {
        match self.thumb_textures.get(path) {
            Some(ThumbState::Ready(tex)) => Some(tex.clone()),
            _ => None,
        }
    }

    /// Apply a finished thumbnail decode (called from the bg-result drain).
    pub(crate) fn apply_grid_thumbnail(
        &mut self,
        path: PathBuf,
        rgba: Vec<u8>,
        width: usize,
        height: usize,
    ) {
        let was_pending = self.ext_thumb_inflight.remove(&path)
            || self.native_thumb_inflight.remove(&path);
        #[cfg(windows)]
        let recycle_icon = path == Self::shell_recycle_bin_icon_key();
        #[cfg(not(windows))]
        let recycle_icon = false;
        // Watcher invalidation (or eviction) can retire the Loading entry
        // while its worker is still running. Never publish that old result.
        if !was_pending { return; }
        let previous = self.thumb_textures.get(&path);
        if !recycle_icon && !matches!(previous, Some(ThumbState::Loading { .. })) {
            return;
        }
        if fldr_core::vault::live::is_private(&path) && fldr_core::vault::live::mount_root(&path).is_none() {
            self.thumb_textures.remove(&path);
            return;
        }
        let texture = owned_rgba_to_render_image(rgba, width, height);
        let state = match texture {
            Some(texture) => ThumbState::Ready(texture),
            None => ThumbState::after_failure(previous.as_ref(), || self.schedule_thumbnail_retry()),
        };
        self.thumb_textures.insert(path, state);
    }

    fn schedule_thumbnail_retry(&mut self) -> std::time::Instant {
        if let Some(at) = self.thumbnail_retry_at {
            return at;
        }
        let at = std::time::Instant::now() + THUMB_RETRY_DELAY;
        self.thumbnail_retry_at = Some(at);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            tokio::time::sleep_until(at.into()).await;
            let _ = tx.send(BgResult::GridThumbnailRetry);
        });
        at
    }
}

// A static GIF decode only sees the first frame. For a brief solid or
// transparent lead-in, sample a few composited frames before settling on it.
fn gif_thumbnail(path: &std::path::Path, edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    use image::{AnimationDecoder as _, ImageDecoder as _};

    let reader = std::io::BufReader::new(std::fs::File::open(path).ok()?);
    let mut decoder = image::codecs::gif::GifDecoder::new(reader).ok()?;
    let limits = fldr_core::fs::preview::raster_limits();
    let (width, height) = decoder.dimensions();
    limits.check_dimensions(width, height).ok()?;
    // A frame, the retained composition, and the decoded subframe can coexist.
    let frame_bytes = u64::from(width) * u64::from(height) * 4;
    if limits.max_alloc.is_some_and(|limit| frame_bytes.saturating_mul(4) > limit) {
        return None;
    }
    decoder.set_limits(limits).ok()?;
    let mut frames = decoder.into_frames();
    let first = frames.next()?.ok()?;
    let (delay, denominator) = first.delay().numer_denom_ms();
    let mut representative = first.into_buffer();
    let uniform = |frame: &image::RgbaImage| {
        let mut visible = frame.pixels().filter(|pixel| pixel.0[3] != 0);
        visible.next().is_none_or(|first| visible.all(|pixel| pixel == first))
    };
    if delay <= denominator.saturating_mul(20) && uniform(&representative) {
        for frame in frames.take(3).map_while(Result::ok) {
            let frame = frame.into_buffer();
            if !uniform(&frame) {
                representative = frame;
                break;
            }
        }
    }
    let thumb = image::DynamicImage::ImageRgba8(representative).thumbnail(edge, edge).into_rgba8();
    let (width, height) = thumb.dimensions();
    Some((thumb.into_raw(), width as usize, height as usize))
}

/// Decode `path` and box-resize so its longest edge is `max_edge`, returning packed
/// RGBA8. Returns an empty buffer when no thumbnail is available.
fn decode_thumbnail(path: &std::path::Path, max_edge: u32) -> BgResult {
    if fldr_core::fs::preview::is_cloud_placeholder(path) {
        return BgResult::GridThumbnailReady { path: path.to_path_buf(), rgba: Vec::new(), width: 0, height: 0 };
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() == 0 {
            return BgResult::GridThumbnailReady {
                path: path.to_path_buf(),
                rgba: Vec::new(),
                width: 0,
                height: 0,
            };
        }
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let result = if fldr_core::fs::preview::heif::supported(path) {
        fldr_core::fs::preview::heif::thumbnail(path,max_edge)
    } else if fldr_model::preview_cache::is_audio_ext(&ext) {
        fldr_core::fs::preview::extract_audio_thumbnail(path, max_edge)
    } else if ext == "svg" {
        fldr_core::fs::preview::decode_svg(path, max_edge)
    } else if fldr_model::preview_cache::is_model_ext(&ext) {
        fldr_core::fs::preview::model_thumbnail(path, max_edge)
    } else if ext == "gif" {
        gif_thumbnail(path, max_edge)
    } else {
        // The core path sniffs the actual format, applies EXIF once and
        // preserves the reduced WIC fast path for eligible JPEGs.
        fldr_core::fs::preview::raster_thumbnail(path, max_edge, true).ok()
    };

    #[cfg(target_os = "linux")]
    let result = result.or_else(|| {
        fldr_core::fs::preview::freedesktop_thumbnail(path, max_edge)
    });

    match result {
        Some((rgba, width, height)) => BgResult::GridThumbnailReady {
            path: path.to_path_buf(),
            rgba,
            width,
            height,
        },
        None => BgResult::GridThumbnailReady {
            path: path.to_path_buf(),
            rgba: Vec::new(),
            width: 0,
            height: 0,
        },
    }
}


#[test]
fn grid_thumbnail_uses_camera_orientation_and_detects_mislabeled_files() {
    use image::ImageEncoder as _;
    let dir = tempfile::tempdir().unwrap();
    let pixels = image::RgbImage::from_pixel(40, 20, image::Rgb([30, 60, 90]));
    let mut bytes = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut bytes);
    let mut exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
    exif.extend_from_slice(&[6, 0, 0, 0, 0, 0, 0, 0]);
    encoder.set_exif_metadata(exif).unwrap();
    encoder.encode_image(&pixels).unwrap();
    drop(encoder);
    for name in ["camera.jpg", "camera.png"] {
        let path = dir.path().join(name);
        std::fs::write(&path, &bytes).unwrap();
        let BgResult::GridThumbnailReady { width, height, .. } = decode_thumbnail(&path, 80) else { panic!() };
        assert_eq!((width, height), (40, 80));
    }
}
