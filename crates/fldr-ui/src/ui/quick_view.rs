//! One transient viewer per file window. No subscription to the inspector or its result queue.
use super::{
    preview_image::{self, CanvasOwner, ImageGeometry},
    window_geometry,
};
use crate::app::{App, PreviewView};
use fldr_core::fs::preview::heif;
use fldr_core::{
    fs::preview::quick::{self, Version},
    util::{config, display::format_size},
};
use fldr_model::{file_entry::FileEntry, layout_tree::TileId, settings::WindowGeometry};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex, v_flex, ActiveTheme, Icon, IconName, Root, Selectable, Sizable, TitleBar,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

#[cfg(windows)]
use super::views::portable::quick::DevicePreview;

mod animation;
#[cfg(windows)]
mod footer;
#[cfg(windows)]
mod media;

static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const CPU_CACHE: usize = 128 * 1024 * 1024;
const GPU_FRAME: usize = 64 * 1024 * 1024;

struct Frame {
    version: Version,
    edge: u32,
    original: (usize, usize),
    bytes: usize,
    image: Option<Arc<RenderImage>>,
    reading: Option<quick::Reading>,
    info: Vec<String>,
    page: u32,
    pages: u32,
    turn: u8,
    media: bool,
    video: bool,
    transparent: bool,
    animation: Option<Arc<Vec<u8>>>,
    scalable: bool,
}

fn files_in_order(entries: &[FileEntry], cells: &[usize]) -> Vec<usize> {
    cells.iter().copied().filter(|&i| {
        entries.get(i).is_some_and(|e| e.kind() == fldr_model::file_entry::FileKind::File)
    }).collect()
}

#[cfg(test)]
mod quick_view_tests {
    use super::*;
    use ::core::prelude::v1::test;
    use fldr_model::file_entry::{FileEntryData, FileKind};

    #[test]
    fn grouped_order_omits_directories_hidden_entries_and_layout_cells() {
        let entries: Vec<FileEntry> = [("a",FileKind::File),("folder",FileKind::Dir),
            ("hidden",FileKind::File),("b",FileKind::File)].into_iter().map(|(name,kind)|
                FileEntryData { name:name.into(), path:name.into(), kind, size:None, modified:None,
                    _is_hidden:false, _is_symlink:false, archive_root:None, recycle_info:None }.into()).collect();
        assert_eq!(files_in_order(&entries, &[usize::MAX,3,1,0]), vec![3,0]);
        assert!(files_in_order(&entries, &[1]).is_empty());
    }

    #[test]
    fn actual_size_accounts_for_display_scale() {
        assert!((Viewer::double_click_zoom(0.25, 2.)-2.).abs() < 0.001);
    }
}

enum Reader {
    Text(Entity<gpui_component::input::InputState>),
    Formatted(Entity<gpui_component::text::TextViewState>),
}

struct Viewer {
    #[cfg(windows)]
    device: Option<DevicePreview>,
    reader: Option<Reader>,
    owner: WeakEntity<App>,
    page: u32,
    turn: u8,
    glass: bool,
    prefs: fldr_model::settings::QuickViewMedia,
    animation: Option<Task<()>>,
    current: Option<Arc<RenderImage>>,
    animation_alpha: bool,
    awake: bool,
    resume_animation: Option<flume::Sender<()>>,
    #[cfg(windows)]
    player: Option<media::Controller>,
    media_error: bool,
    focus: FocusHandle,
    font: String,
    tile: TileId,
    entries: Arc<[FileEntry]>,
    cells: Arc<Vec<usize>>,
    order: Vec<usize>,
    pos: usize,
    rt: tokio::runtime::Handle,
    generation: Arc<AtomicU64>,
    job: Option<tokio::task::AbortHandle>,
    heif_control: Option<heif::DecodeControl>,
    cache: Vec<Arc<Frame>>,
    active: Option<Arc<Frame>>,
    status: String,
    view: PreviewView,
    drag: Option<Point<Pixels>>,
    requested: u32,
    geometry: Option<WindowGeometry>,
}

impl CanvasOwner for Viewer {
    fn checkerboard(&self) -> bool {
        self.prefs.checkerboard && (self.animation_alpha || self.active.as_ref().is_some_and(|f| f.transparent))
    }
    fn double_click_zoom(fit: f32, dpi: f32) -> f32 {
        1. / (fit * dpi)
    }
    fn canvas_state(
        &mut self,
        _: TileId,
    ) -> Option<(&mut PreviewView, &mut Option<Point<Pixels>>)> {
        Some((&mut self.view, &mut self.drag))
    }
}
impl Drop for Viewer {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl App {
    pub(crate) fn toggle_quick_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.any_text_input_focused(window, cx)
            || self.modal_overlay_active()
            || self.rename_edit.is_some()
            || self.state.batch_rename.is_some()
            || self.state.overlay.show_goto_bar
            || self.state.overlay.show_palette
            || self.state.overlay.show_settings
            || !self.focus_handle.is_focused(window)
        {
            cx.propagate();
            return;
        }
        if let Some(old) = self.quick_view.take() {
            if old.update(cx, |_, w, _| w.remove_window()).is_ok() {
                return;
            }
        }
        let tile = self.state.focused_tile;
        #[cfg(windows)]
        if self.toggle_device_preview(tile, window, cx) {
            return;
        }
        if !self
            .tab_data_for(tile)
            .is_some_and(|t| t.location.is_directory())
        {
            return;
        }
        let cells = self.view_cells(tile);
        let Some(ts) = self.state.tab_states.get(&tile) else {
            return;
        };
        let Some(index) = ts
            .selection
            .keyboard_cursor
            .filter(|i| ts.selection.selected.contains(i))
            .or_else(|| ts.selection.selected.iter().copied().min())
        else {
            return;
        };
        let order = files_in_order(&ts.entries, &cells);
        let Some(pos) = order.iter().position(|i| *i == index) else {
            return;
        };
        let entries = ts.entries.clone();
        self.open_viewer(tile, entries, cells, order, pos, #[cfg(windows)] None, window, cx);
    }

    #[cfg(windows)]
    pub(crate) fn preview_portable_file(&mut self, tile: TileId, order: Vec<usize>, pos: usize,
        read: DevicePreview, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.focused_tile != tile || self.active_portable_device(tile).is_none()
            || self.tab_closing.contains_key(&tile) || self.pane_closing.contains_key(&tile)
        {
            return;
        }
        if let Some(old) = self.quick_view.take() {
            let _ = old.update(cx, |_, w, _| w.remove_window());
        }
        // Device indices are positions in the current filtered WPD listing.
        // Never turn a device label into a local file entry.
        self.open_viewer(tile, Arc::from([]), Arc::new(vec![]), order, pos, Some(read), window, cx);
    }

    fn open_viewer(&mut self, tile: TileId, entries: Arc<[FileEntry]>, cells: Arc<Vec<usize>>,
        order: Vec<usize>, pos: usize, #[cfg(windows)] device: Option<DevicePreview>,
        window: &mut Window, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        let prefs = self.state.settings.quick_view_media;
        let font = self.state.settings.font_family.clone();
        let owner = cx.entity();
        let glass = self.state.profiles.active().theme.ends_with(" Glass") || cx.theme().background.alpha < 0.999;
        let saved = self.state.settings.quick_view_geometry.clone().or_else(|| {
            window_geometry::capture(window, cx).map(|mut g| {
                let w = g.width.min(960.);
                let h = g.height.min(720.);
                g.x += (g.width - w) * 0.5;
                g.y += (g.height - h) * 0.5;
                g.width = w;
                g.height = h;
                g.maximized = false;
                g
            })
        });
        let (bounds, display_id) = window_geometry::restore(saved.as_ref(), cx);
        let options = WindowOptions {
            window_bounds: Some(bounds),
            show: !cfg!(windows),
            focus: !cfg!(windows),
            #[cfg(windows)]
            windows_precompose: true,
            #[cfg(windows)]
            windows_window_background: if glass { WindowsWindowBackground::Blurred }
                else { WindowsWindowBackground::Opaque },
            display_id,
            titlebar: Some(TitleBar::title_bar_options()),
            window_min_size: Some(size(px(640.), px(400.))),
            app_id: Some("digART.FLDR".into()),
            ..Default::default()
        };
        // Keep the ownership links weak. FLDR's main window registry must
        // never serialize a viewer as a restorable file window.
        let mut child = None;
        let result = cx.open_window(options, |w, cx| {
            // Root already paints FLDR's opacity-adjusted material. A second
            // translucent fill on DX11 would make the backdrop almost opaque.
            #[cfg(not(windows))]
            w.set_background_appearance(if glass { WindowBackgroundAppearance::Blurred }
                else { WindowBackgroundAppearance::Opaque });
            let view = cx.new(|cx: &mut Context<Viewer>| {
                let focus = cx.focus_handle();
                w.focus(&focus, cx);
                cx.observe_window_activation(w, |this, w, cx| {
                    this.awake = w.is_window_active();
                    if this.awake {
                        if let Some(tx) = &this.resume_animation { let _ = tx.try_send(()); }
                    }
                    #[cfg(windows)]
                    if let Some(player) = &this.player { player.activate(this.awake); }
                    cx.notify();
                }).detach();
                cx.observe_window_bounds(w, |this, w, cx| {
                    if !w.is_fullscreen() {
                        if let Some(g) = window_geometry::capture(w, cx) {
                            this.geometry = Some(g);
                        }
                    }
                    cx.notify();
                })
                .detach();
                cx.observe_release_in(&owner, w, |_, _, w, _| w.remove_window())
                    .detach();
                let mut this = Viewer {
                    #[cfg(windows)]
                    device,
                    reader: None,
                    owner: owner.downgrade(),
                    page: 0,
                    turn: 0,
                    glass,
                    #[cfg(windows)]
                    player: None,
                    prefs,
                    animation: None,
                    current: None,
                    animation_alpha: false,
                    awake: w.is_window_active(),
                    resume_animation: None,
                    media_error: false,
                    focus,
                    font,
                    tile,
                    entries,
                    cells,
                    order,
                    pos,
                    rt,
                    generation: Default::default(),
                    job: None,
                    heif_control: None,
                    cache: vec![],
                    active: None,
                    status: String::new(),
                    view: Default::default(),
                    drag: None,
                    requested: 0,
                    geometry: saved,
                };
                this.start(w, cx);
                this
            });
            child = Some(view.clone());
            cx.new(|cx| Root::new(view, w, cx))
        });
        if let (Ok(handle), Some(child)) = (result, child) {
            let id = AnyWindowHandle::from(handle);
            self.quick_view = Some(id);
            cx.observe_release_in(&child, window, move |this, viewer, w, cx| {
                viewer.cancel();
                if let Some(image) = viewer.current.take() {
                    cx.drop_image(image, Some(w));
                }
                if let Some(image) = viewer.active.take().and_then(|f| f.image.clone()) {
                    cx.drop_image(image, Some(w));
                }
                viewer.cache.clear();
                if this
                    .quick_view
                    .is_some_and(|h| h.window_id() != id.window_id())
                {
                    return;
                }
                this.quick_view = None;
                if let Some(g) = viewer.geometry.take() {
                    this.state.settings.quick_view_geometry = Some(g);
                    let settings = this.state.settings.clone();
                    let ticket = config::settings_write_ticket();
                    this.rt.spawn_blocking(move || {
                        config::save_settings_if_current(&settings, ticket)
                    });
                }
                if this.state.tab_states.contains_key(&tile) && !this.modal_overlay_active() {
                    if this.state.focused_tile != tile {
                        this.activate_tab(tile);
                    }
                    w.activate();
                    w.focus(&this.focus_handle, cx);
                    cx.notify();
                }
            })
            .detach();
        }
    }
}

impl Viewer {
    fn path(&self) -> PathBuf {
        #[cfg(windows)]
        if let Some(device) = &self.device {
            return device.file.as_ref().map(|(_, path)| path.clone()).unwrap_or_default();
        }
        self.entries[self.order[self.pos]].path()
    }
    fn display_name(&self) -> String {
        #[cfg(windows)]
        if let Some(device) = &self.device {
            return device.name.clone();
        }
        self.path().file_name().unwrap_or_default().to_string_lossy().into_owned()
    }
    fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        #[cfg(windows)]
        { self.player = None; }
        self.animation = None;
        self.resume_animation = None;
        if let Some(ctrl) = self.heif_control.take() { ctrl.cancel(); }
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
    fn start(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.animation_alpha = false;
        if let Some(old) = self.current.take() { let _ = w.drop_image(old); }
        self.media_error = false;
        if self.reader.take().is_some() { w.focus(&self.focus, cx); }
        self.view = Default::default();
        self.drag = None;
        if let Some(old) = self.active.take().and_then(|f| f.image.clone()) {
            let _ = w.drop_image(old);
        }
        self.status = "Loading…".into();
        w.set_window_title(&format!("{} — FLDR Quick View", self.display_name()));
        #[cfg(windows)]
        if let Some(device) = &mut self.device {
            if let Some(task) = device.read(&self.rt) {
                self.cancel();
                self.cache.clear();
                self.status = "Reading from device…".into();
                let serial = self.generation.load(Ordering::Acquire);
                cx.spawn_in(w, async move |weak, cx| {
                    let result = task.await.unwrap_or_else(|_| Err("Device reader stopped".into()));
                    let _ = weak.update_in(cx, |this, w, cx| {
                        if this.generation.load(Ordering::Acquire) != serial {
                            return;
                        }
                        let Some(device) = &mut this.device else { return };
                        match result {
                            Ok((dir, path)) => {
                                let valid = this.owner.update(cx, |app, _| {
                                    app.device_preview_current(this.tile, device)
                                }).unwrap_or(false);
                                if valid {
                                    device.file = Some((Arc::new(dir), path));
                                    this.request(this.edge(w), w, cx);
                                    return;
                                }
                                this.status = "The folder changed. Close Quick View and refresh.".into();
                            }
                            Err(error) => this.status = format!("Preview unavailable. {error}"),
                        }
                        cx.notify();
                    });
                }).detach();
                cx.notify();
                return;
            }
            if device.file.is_none() { return; }
        }
        self.request(self.edge(w), w, cx);
    }
    fn edge(&self, w: &Window) -> u32 {
        let s = w.viewport_size();
        let edge = f32::from(s.width.max(s.height)) * w.scale_factor() * self.view.zoom.max(1.);
        let limit = if self.view.zoom > 1. && self.active.as_ref().is_some_and(|f| heif::supported(&f.version.path)) {
            16384
        } else { quick::MAX_EDGE };
        ((edge.ceil() as u32).clamp(512, limit)).next_multiple_of(512)
    }
    // Aborting the Tokio task removes a waiter immediately. A running
    // blocking decoder retains its permit until it actually exits.
    fn request(&mut self, edge: u32, w: &Window, cx: &mut Context<Self>) {
        self.cancel();
        self.requested = edge;
        let path = self.path();
        // Preserve the temp directory until even a cancelled blocking decoder
        // has closed its handles. Stale results cannot re-enter a later view.
        #[cfg(windows)]
        let lease = self.device.as_ref().and_then(|d| d.file.as_ref().map(|(dir, _)| dir.clone()));
        #[cfg(windows)]
        let device_image = self.device.as_ref().is_some_and(|d| d.image);
        #[cfg(not(windows))]
        let device_image = false;
        let generation = self.generation.clone();
        let serial = generation.load(Ordering::Acquire);
        // Start the native worker independently of Shell metadata. A failed
        // player re-enters this request once, for the static fallback only.
        let video = is_video_path(&path);
        #[cfg(windows)]
        if video && !self.media_error { self.open_media(None, true, serial, w, cx); }
        let fallback = video && self.media_error;
        let page = self.page;
        let turn = self.turn;
        let cached = self
            .cache
            .iter()
            .find(|f| !fallback && f.version.path == path && f.edge >= edge && f.page == page && f.turn == turn)
            .cloned();
        let started = Instant::now();
        let control = heif::supported(&path).then(heif::DecodeControl::new);
        self.heif_control = control.clone();
        let (early, preview) = tokio::sync::oneshot::channel::<Arc<Frame>>();
        let task = self.rt.spawn(async move {
            let permit = WORKERS.acquire().await.map_err(|e| e.to_string())?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                #[cfg(windows)]
                let _lease = lease;
                let cancelled = || generation.load(Ordering::Acquire) != serial;
                if cancelled() {
                    return Err("Cancelled".into());
                }
                let version = quick::version(&path)?;
                if let Some(frame) =
                    cached.filter(|f| version.modified.is_some() && f.version == version)
                {
                    return Ok(frame);
                }
                let first = |picture| {
                    let content = quick::Content { photo: true, picture: Some(picture),
                        details: vec!["Embedded preview".into()], ..Default::default() };
                    if let Ok(frame) = compose(version.clone(), 0, page, turn, false, &cancelled, content) {
                        let _ = early.send(frame);
                    }
                };
                let content = match quick::load_progressive(&version, edge, page, &cancelled, control.as_ref(), first) {
                    Ok(content) if device_image && content.picture.is_none() => {
                        return Err("Image format unavailable or file damaged.".into());
                    }
                    Err(error) if device_image => return Err(format!("Cannot preview this image. {error}")),
                    Err(error) => quick::Content { details: vec![error], ..Default::default() },
                    Ok(content) => content,
                };
                compose(version, edge, page, turn, fallback, cancelled, content)
            })
            .await
            .map_err(|e| e.to_string())?
        });
        self.job = Some(task.abort_handle());
        cx.spawn_in(w, async move |weak, cx| {
            if let Ok(frame) = preview.await {
                let _ = weak.update_in(cx, |this, _, cx| {
                    if this.generation.load(Ordering::Acquire) == serial && this.active.is_none() {
                        this.active = Some(frame);
                        if std::env::var_os("FLDR_QUICK_VIEW_TIMING").is_some() {
                            eprintln!("Quick View embedded {:?}", started.elapsed());
                        }
                        cx.notify();
                    }
                });
            }
            let result = task.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = weak.update_in(cx, |this, w, cx| {
                if this.generation.load(Ordering::Acquire) != serial {
                    return;
                }
                this.job = None;
                this.heif_control = None;
                // The decoder may already have presented a frame while metadata loaded.
                if !video {
                    if let Some(old) = this.current.take() { let _ = w.drop_image(old); }
                }
                this.animation_alpha = false;
                if let Some(old) = this.active.take().and_then(|f| f.image.clone()) {
                    let _ = w.drop_image(old);
                }
                match result {
                    Ok(frame) => {
                        this.cache.retain(|f| f.version.path != frame.version.path ||
                            (f.version == frame.version && f.page != frame.page));
                        if !fallback { this.cache.insert(0, frame.clone()); }
                        while this.cache.len() > 8
                            || this.cache.iter().map(|f| f.bytes).sum::<usize>() > CPU_CACHE
                        {
                            this.cache.pop();
                        }
                        #[cfg(windows)]
                        if frame.media && !frame.video { this.open_media(Some(frame.version.clone()), false, serial, w, cx); }
                        if frame.animation.is_some() {
                            this.animate(&frame, serial, w, cx);
                        }
                        this.reader = frame.reading.as_ref().map(|reading|
                            Reader::new(reading, &frame.version.path, w, cx));
                        this.active = Some(frame);
                    }
                    Err(message) => this.status = message,
                }
                if std::env::var_os("FLDR_QUICK_VIEW_TIMING").is_some() {
                    eprintln!("Quick View ready {:?}", started.elapsed());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn step(&mut self, d: isize, w: &mut Window, cx: &mut Context<Self>) {
        let tile = self.tile;
        let origin = self.owner.clone();
        #[cfg(windows)]
        if let Some(device) = &self.device {
            let Some(next) = self.pos.checked_add_signed(d) else { return };
            let Some(&visible_pos) = self.order.get(next) else { return };
            let result = origin.update(cx, |app, cx| app.step_device_preview(tile, device, visible_pos, cx));
            match result {
                Ok(Ok(read)) => {
                    self.device = Some(read);
                    self.page = 0;
                    self.turn = 0;
                    self.pos = next;
                    self.start(w, cx);
                }
                Ok(Err(reason)) => {
                    self.cancel();
                    if let Some(image) = self.current.take() { let _ = w.drop_image(image); }
                    if let Some(image) = self.active.take().and_then(|f| f.image.clone()) {
                        let _ = w.drop_image(image);
                    }
                    self.status = reason;
                    cx.notify();
                }
                Err(_) => w.remove_window(),
            }
            return;
        }
        let selected = origin.update(cx, |owner, cx| {
            let cells = owner.view_cells(tile);
            let tab = owner.state.tab_states.get_mut(&tile)?;
            let next = if Arc::ptr_eq(&cells, &self.cells) && Arc::ptr_eq(&tab.entries, &self.entries) {
                self.pos.checked_add_signed(d)?
            } else {
                let path = self.path();
                let order = files_in_order(&tab.entries, &cells);
                let pos = order.iter().position(|&i| tab.entries[i].matches_path(&path));
                // If the current file disappeared, continue at its old slot.
                let next = match pos {
                    Some(pos) => pos.checked_add_signed(d)?,
                    None => {
                        let first = tab.entries[*order.first()?].path();
                        if first.parent() != path.parent() { return None; }
                        if d > 0 { self.pos } else { self.pos.checked_sub(1)? }
                    }
                };
                order.get(next)?;
                self.cells = cells;
                self.entries = tab.entries.clone();
                self.order = order;
                next
            };
            tab.selection.select(*self.order.get(next)?, &self.order, false, false);
            owner.scroll_selected_into_view(tile, gpui::ScrollStrategy::Nearest);
            owner.notify_all_panes(cx);
            cx.notify();
            Some(next)
        });
        let Ok(Some(next)) = selected else { return };
        self.page = 0;
        self.turn = 0;
        self.pos = next;
        self.start(w, cx);
    }
    fn zoom(&mut self, actual: bool, w: &Window, cx: &mut Context<Self>) {
        let Some((frame, viewport)) = self.active.as_ref().zip(self.view.viewport) else {
            return;
        };
        let fit = ImageGeometry::new(viewport, frame.original, self.view).fit_scale;
        self.view.zoom = if actual {
            1. / (fit * w.scale_factor())
        } else {
            1.
        };
        self.view.pan_x = 0.;
        self.view.pan_y = 0.;
        cx.notify();
    }
}

fn is_video_path(path: &std::path::Path) -> bool {
    path.extension().and_then(|s| s.to_str())
        .is_some_and(|ext| fldr_model::preview_cache::is_video_ext(&ext.to_ascii_lowercase()))
}

fn compose(version: Version, edge: u32, page: u32, turn: u8, video_fallback: bool,
    cancelled: impl Fn() -> bool, mut content: quick::Content) -> Result<Arc<Frame>, String> {
    let path = &version.path;
    if cancelled() { return Err("Cancelled".into()); }
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_uppercase();
    let kind = if ext.is_empty() { "File".into() } else { ext };
    let mut info = vec![format!("{} · {}", kind, format_size(version.bytes))];
    for detail in content.details {
        let row = info.last_mut().unwrap();
        if row.chars().count() + detail.chars().count() < 78 {
            row.push_str("  ·  ");
            row.push_str(&detail);
        } else {
            info.push(detail);
        }
    }
    let video = is_video_path(path) && content.reading.is_none();
    #[cfg(windows)]
    if (!video || video_fallback) && content.picture.is_none() && content.reading.is_none() {
        let fallback = if matches!(kind.as_str(), "PSD" | "PSB" | "HEIC" | "HEIF") || video {
            crate::shell_thumb::shell_thumbnail_or_icon(path, 1024)
        } else {
            crate::shell_thumb::shell_icon_only(path, 128)
        };
        if matches!(kind.as_str(), "PSD" | "PSB" | "HEIC" | "HEIF") {
            if let Some((_, w, h)) = &fallback {
                info.push(format!("Shell preview {w} × {h}"));
            }
        }
        content.picture = fallback.map(|(rgba, w, h)| quick::Picture {
            rgba, size: (w,h), original: (w,h), exif: Vec::new()
        });
    }
    if cancelled() || quick::version(path)? != version { return Err("File changed".into()); }
    let mut bytes = match &content.reading {
        Some(quick::Reading::Plain(s) | quick::Reading::Markdown(s)) => s.len(),
        Some(quick::Reading::Code(source)) => source.len(),
        None => 0,
    };

    let mut transparent = false;
    let mut original = (1,1);
    let image = if let Some(mut pic) = content.picture {
        // One active full-resolution HEIF can exceed the ordinary frame budget.
        // The existing 128 MiB aggregate cache still evicts oversized frames.
        let budget = if heif::supported(path) && edge > quick::MAX_EDGE { 320_000_000 } else { GPU_FRAME };
        if pic.rgba.len() > budget { return Err("Image exceeds preview budget".into()); }
        original = pic.original;
        bytes += pic.rgba.len();
        for pixel in pic.rgba.chunks_exact_mut(4) {
            transparent |= content.photo && pixel[3] != 255;
            pixel.swap(0, 2);
        }
        let buf = image::RgbaImage::from_raw(pic.size.0 as u32, pic.size.1 as u32, pic.rgba)
            .ok_or("Invalid image")?;
        if turn % 2 == 1 { original = (original.1,original.0); }
        let buf = match turn {
            1 => image::imageops::rotate90(&buf),
            2 => image::imageops::rotate180(&buf),
            3 => image::imageops::rotate270(&buf),
            _ => buf,
        };
        Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
    } else { None };
    bytes += content.animation.as_ref().map_or(0, Vec::capacity);
    Ok(Arc::new(Frame { version, edge, original, bytes, image, info, reading:content.reading,
        animation: content.animation.map(Arc::new),
        page, pages:content.pages, turn, media:content.audio || video, video, transparent,
        scalable:content.photo || content.pages>0 }))
}

impl Viewer {
    fn rotate(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.active.as_ref().is_some_and(|f| f.image.is_some() && !f.media) {
            self.turn = (self.turn + 1) % 4;
            self.start(w,cx);
        }
    }

    fn change_page(&mut self, delta:i32, w:&mut Window, cx:&mut Context<Self>) {
        let Some(frame) = &self.active else { return };
        if let Some(next) = self.page.checked_add_signed(delta).filter(|&i| i<frame.pages) {
            self.page = next;
            self.start(w,cx);
        }
    }

    #[cfg(windows)]
    fn transport(&mut self, key: &str, _cx: &mut Context<Self>) {
        if let Some(player) = &self.player { player.key(key); }
    }
}

impl Viewer {
    fn save_preferences(&self, cx: &mut Context<Self>) {
        let _ = self.owner.update(cx, |owner, _| {
            owner.state.settings.quick_view_media = self.prefs;
            let settings = owner.state.settings.clone();
            let ticket = config::settings_write_ticket();
            owner.rt.spawn_blocking(move || config::save_settings_if_current(&settings, ticket));
        });
    }
}

impl Reader {
    fn new(reading: &quick::Reading, path: &std::path::Path, w: &mut Window, cx: &mut Context<Viewer>) -> Self {
        use gpui_component::{input::InputState, text::TextViewState};
        match reading {
            quick::Reading::Markdown(s) => Self::Formatted(cx.new(|cx| {
                TextViewState::markdown(s, cx).selectable(true).scrollable(true)
            })),
            quick::Reading::Plain(source) | quick::Reading::Code(source) => {
                let state = cx.new(|cx| {
                    let mut input = InputState::new(w, cx);
                    if matches!(reading, quick::Reading::Code(_)) {
                        let language = super::inspector::preview_language_for_path(path);
                        let ext = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
                        input = input.code_editor(language).folding(false).indent_guides(false).line_number(false);
                        input.lsp.semantic_tokens_provider = Some(std::rc::Rc::new(
                            super::syntax_provider::FldrSyntaxTokensProvider::new(ext)
                        ));
                    } else {
                        input = input.multi_line(true);
                    }
                    input.set_value(source.clone(), w, cx);
                    input
                });
                w.focus(&state.read(cx).focus_handle(cx), cx);
                Self::Text(state)
            }
        }
    }

    fn element(&self) -> AnyElement {
        match self {
            Self::Text(state) => gpui_component::input::Input::new(state)
                .disabled(true).appearance(false).h_full().cursor_text().into_any_element(),
            Self::Formatted(state) => gpui_component::text::TextView::new(state)
                .style(gpui_component::text::TextViewStyle {
                    preview_link_filter: Some(fldr_core::fs::preview::web_link),
                    ..Default::default()
                })
                .selectable(true).scrollable(true).h_full().into_any_element(),
        }
    }
}

fn footer_button(id: &'static str) -> Button {
    Button::new(id).ghost().with_size(gpui_component::Size::Size(px(26.)))
}

impl Render for Viewer {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let edge=self.edge(w);
        if edge>self.requested && self.active.as_ref().is_some_and(|f|
            f.scalable && self.current.is_none() && (f.pages>0 || f.original.0.max(f.original.1)>self.requested as usize ||
            f.version.path.extension().is_some_and(|x|x.eq_ignore_ascii_case("svg")))) {
            self.request(edge,w,cx);
        }
        let name = self.display_name();
        let button=|id:&'static str|Button::new(id).small().compact().ghost();
        let navigation = h_flex().gap_1().items_center().flex_shrink_0()
            .child(footer_button("previous").icon(IconName::ChevronLeft).tooltip("Previous file (←)")
                .on_click(cx.listener(|this,_,w,cx| this.step(-1,w,cx))))
            .child(div().text_xs().whitespace_nowrap().child(format!("{} / {}", self.pos+1, self.order.len())))
            .child(footer_button("next").icon(IconName::ChevronRight).tooltip("Next file (→)")
                .on_click(cx.listener(|this,_,w,cx| this.step(1,w,cx))))
            .child(footer_button("fullscreen")
                .icon(if w.is_fullscreen() { IconName::Minimize } else { IconName::Maximize })
                .tooltip(if w.is_fullscreen() { "Exit fullscreen (F11)" } else { "Fullscreen (F11)" })
                .on_click(|_,w,_| w.toggle_fullscreen()));
        let mut actions=h_flex().gap_1().flex_shrink_0();
        let mut metadata=h_flex().flex_1().min_w(px(0.)).text_xs().gap_2();
        let video = self.active.as_ref().map_or_else(
            || is_video_path(&self.path()), |frame| frame.video);
        if let Some(frame)=&self.active {
            let details = frame.info.join("  ·  ");
            metadata = metadata.child(div().id("file-metadata").flex_1().min_w(px(0.)).truncate()
                .child(details.clone())
                .tooltip(move |w,cx| gpui_component::tooltip::Tooltip::new(details.clone()).build(w,cx)));
            if frame.pages>0 {
                actions=actions.child(button("page-back").label("Pg−").on_click(cx.listener(|this,_,w,cx|this.change_page(-1,w,cx))))
                    .child(button("page-forward").label("Pg+").on_click(cx.listener(|this,_,w,cx|this.change_page(1,w,cx))));
            }
            if frame.media && self.media_error {
                metadata = metadata.child(div().flex_shrink_0().child("Playback unavailable"));
            }
        }
        let content = if video && (!self.media_error || self.active.is_some()) {
            if let Some(image) = self.current.as_ref().or_else(|| self.active.as_ref()?.image.as_ref()) {
                // Keep the frame's intrinsic aspect ratio out of flex measurement.
                // The title and footer have already taken their space at paint time.
                let image = image.clone();
                canvas(|_, _, _| (), move |viewport, _, window, _| {
                    if viewport.size.width <= px(0.) || viewport.size.height <= px(0.) { return; }
                    let fitted = ObjectFit::Contain.get_bounds(viewport, image.size(0));
                    let _ = window.paint_image(fitted, fitted, Corners::default(), image, 0, false);
                }).absolute().inset_0().into_any_element()
            } else {
                div().into_any_element()
            }
        } else if let Some(frame) = &self.active {
            if let Some(reader) = &self.reader {
                reader.element()
            } else if let Some(image)=self.current.as_ref().or(frame.image.as_ref()) {
                if frame.transparent || self.animation_alpha {
                    actions=actions.child(footer_button("checkerboard")
                        .icon(Icon::default().path("icons/checkerboard.svg"))
                        .selected(self.prefs.checkerboard)
                        .tooltip(if self.prefs.checkerboard { "Hide transparency grid" } else { "Show transparency grid" })
                        .on_click(cx.listener(|this,_,_,cx|{
                            this.prefs.checkerboard = !this.prefs.checkerboard;
                            this.save_preferences(cx);
                            cx.notify();
                        })));
                }
                if !frame.media {
                    actions=actions.child(button("fit").label(rust_i18n::t!("inspector_fit").to_string()).on_click(cx.listener(|this,_,w,cx|this.zoom(false,w,cx))))
                        .child(button("actual").label("100%").on_click(cx.listener(|this,_,w,cx|this.zoom(true,w,cx))))
                        .child(button("rotate").label("↻").tooltip("Rotate (R)").on_click(cx.listener(|this,_,w,cx|this.rotate(w,cx))));
                }
                preview_image::image_canvas(cx.entity(),self.tile,image.clone(),frame.original,self.view,cx).into_any_element()
            } else {
                v_flex().size_full().items_center().justify_center().gap_2()
                    .child(gpui_component::Icon::new(IconName::File).with_size(gpui_component::Size::Large))
                    .child(name.clone()).into_any_element()
            }
        }else{
            v_flex().size_full().items_center().justify_center().text_sm().child(self.status.clone()).into_any_element()
        };
        let top = h_flex().w_full().items_center().gap_2()
            .child(metadata).child(actions).child(navigation);
        let footer = v_flex().w_full().flex_shrink_0().px_2().py_1()
            .bg(super::glass::navigation_material(cx.theme(), self.glass))
            .child(top);
        #[cfg(windows)]
        let footer = footer.children(self.playback_row(w, cx));
        v_flex().size_full().font_family(self.font.clone()).track_focus(&self.focus)
            .text_color(cx.theme().foreground)
            .capture_key_down(cx.listener(|this,event:&KeyDownEvent,w,cx|{
                let key=event.keystroke.key.as_str();
                let mods = &event.keystroke.modifiers;
                // Input owns its normal selection/copy actions. TextView only
                // takes focus after a click, so support Ctrl+A immediately too.
                if mods.control && !mods.shift && !mods.alt && !mods.platform {
                    if let Some(Reader::Formatted(state)) = &this.reader {
                        match key {
                            "a" => state.update(cx, |s, cx| s.select_all(cx)),
                            "c" => {
                                let text = state.read(cx).selected_text();
                                if !text.is_empty() { cx.write_to_clipboard(ClipboardItem::new_string(text)); }
                            }
                            _ => return,
                        }
                        cx.stop_propagation();
                    }
                    return;
                }
                if mods.control || mods.shift || mods.alt || mods.platform { return; }
                match key {
                    "escape"|"space"=>if !event.is_held{w.remove_window()},
                    "left"|"up"=>this.step(-1,w,cx),
                    "right"|"down"=>this.step(1,w,cx),
                    "pageup" if this.page>0=>this.change_page(-1,w,cx),
                    "pagedown" if this.active.as_ref().is_some_and(|f|f.pages>0)=>this.change_page(1,w,cx),
                    "enter" if !event.is_held=>{
                        // The disposable copy must never become a launch or edit target.
                        #[cfg(windows)]
                        if this.device.is_some() { cx.stop_propagation(); return; }
                        let path=this.path();
                        if !fldr_core::vault::live::is_private(&path) && !fldr_core::vault::is_private_path(&path) {
                            let _=this.owner.update(cx,|app,_|app.process_actions([crate::input::action::Action::Open(vec![path])]));
                        }
                    }
                    "f11" if !event.is_held=>w.toggle_fullscreen(),
                    "r" if !event.is_held=>this.rotate(w,cx),
                    "0"=>this.zoom(false,w,cx),
                    "1"=>this.zoom(true,w,cx),
                    #[cfg(windows)]
                    "k"|"j"|"l"|"m"|"+"|"-" if this.player.is_some()=>this.transport(key,cx),
                    _=>return,
                }
                cx.stop_propagation();
            }))
            .when(!w.is_fullscreen(),|root|root.child(TitleBar::new().on_close_window(|_, w, _| w.remove_window()).child(div().flex_1().truncate().text_sm().child(name))))
            .child(div().flex_1().min_h(px(0.)).overflow_hidden()
                .capture_any_mouse_down(|event,w,cx|{
                    if event.button==MouseButton::Right {cx.stop_propagation();w.remove_window();}
                }).child(content))
            .child(footer)
    }
}
