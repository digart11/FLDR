//! One transient viewer per file window. No subscription to the inspector or its result queue.
use super::{
    preview_image::{self, CanvasOwner, ImageGeometry},
    window_geometry,
};
use crate::app::{App, PreviewView};
use atlas_core::{
    fs::preview::quick::{self, Version},
    util::{config, display::format_size},
};
use atlas_model::{file_entry::FileEntry, layout_tree::TileId, settings::WindowGeometry};
use gpui::{prelude::*, *};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex, v_flex, ActiveTheme, IconName, Root, Sizable, TitleBar,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const CPU_CACHE: usize = 128 * 1024 * 1024;
const GPU_FRAME: usize = 64 * 1024 * 1024;

struct Frame {
    version: Version,
    edge: u32,
    original: (usize, usize),
    bytes: usize,
    image: Arc<RenderImage>,
    info: String,
}

struct Viewer {
    focus: FocusHandle,
    font: String,
    tile: TileId,
    entries: Arc<[FileEntry]>,
    order: Arc<Vec<usize>>,
    pos: usize,
    rt: tokio::runtime::Handle,
    generation: Arc<AtomicU64>,
    job: Option<tokio::task::AbortHandle>,
    cache: Vec<Arc<Frame>>,
    active: Option<Arc<Frame>>,
    status: String,
    view: PreviewView,
    drag: Option<Point<Pixels>>,
    requested: u32,
    geometry: Option<WindowGeometry>,
}

impl CanvasOwner for Viewer {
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
        if !self
            .tab_data_for(tile)
            .is_some_and(|t| t.location.is_directory())
        {
            return;
        }
        let order = self.flat_visible_indices(tile);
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
        let Some(pos) = order.iter().position(|i| *i == index) else {
            return;
        };
        let entries = ts.entries.clone();
        let rt = self.rt.clone();
        let font = self.state.settings.font_family.clone();
        let owner = cx.entity();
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
            let view = cx.new(|cx: &mut Context<Viewer>| {
                let focus = cx.focus_handle();
                w.focus(&focus, cx);
                cx.observe_window_bounds(w, |this, w, cx| {
                    if let Some(g) = window_geometry::capture(w, cx) {
                        this.geometry = Some(g);
                    }
                    cx.notify();
                })
                .detach();
                cx.observe_release_in(&owner, w, |_, _, w, _| w.remove_window())
                    .detach();
                let mut this = Viewer {
                    focus,
                    font,
                    tile,
                    entries,
                    order,
                    pos,
                    rt,
                    generation: Default::default(),
                    job: None,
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
                if let Some(active) = viewer.active.take() {
                    cx.drop_image(active.image.clone(), Some(w));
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
        self.entries[self.order[self.pos]].path()
    }
    fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
    fn start(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.view = Default::default();
        self.drag = None;
        if let Some(old) = self.active.take() {
            let _ = w.drop_image(old.image.clone());
        }
        self.status = "Loading…".into();
        w.set_window_title(&format!(
            "{} — FLDR Quick View",
            self.path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        ));
        self.request(self.edge(w), w, cx);
    }
    fn edge(&self, w: &Window) -> u32 {
        let s = w.viewport_size();
        let edge = f32::from(s.width.max(s.height)) * w.scale_factor() * self.view.zoom.max(1.);
        ((edge.ceil() as u32).clamp(512, quick::MAX_EDGE)).next_multiple_of(512)
    }
    // Aborting the Tokio task removes a waiter immediately. A running
    // blocking decoder retains its permit until it actually exits.
    fn request(&mut self, edge: u32, w: &Window, cx: &mut Context<Self>) {
        self.cancel();
        self.requested = edge;
        let path = self.path();
        let generation = self.generation.clone();
        let serial = generation.load(Ordering::Acquire);
        let cached = self
            .cache
            .iter()
            .find(|f| f.version.path == path && f.edge >= edge)
            .cloned();
        let started = Instant::now();
        let task = self.rt.spawn(async move {
            let permit = WORKERS.acquire().await.map_err(|e| e.to_string())?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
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
                let size = format_size(version.bytes);
                let Some(mut pic) = quick::decode(&version, edge, cancelled)? else {
                    return Err(if version.file {
                        format!(
                            "{} file  ·  {}",
                            path.extension()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_uppercase(),
                            size
                        )
                    } else {
                        "Folder".into()
                    });
                };
                if cancelled() || quick::version(&path)? != version {
                    return Err("File changed".into());
                }
                let bytes = pic.rgba.len();
                if bytes > GPU_FRAME {
                    return Err("Image exceeds preview budget".into());
                }
                for pixel in pic.rgba.chunks_exact_mut(4) {
                    pixel.swap(0, 2)
                }
                let buf =
                    image::RgbaImage::from_raw(pic.size.0 as u32, pic.size.1 as u32, pic.rgba)
                        .ok_or("Invalid image")?;
                let image = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                let mut info = format!("{} × {}  ·  {}", pic.original.0, pic.original.1, size);
                if let Some((_, model)) = pic.exif.iter().find(|(k, _)| k == "Model") {
                    info.push_str(&format!("  ·  {model}"));
                }
                Ok(Arc::new(Frame {
                    image,
                    bytes,
                    version,
                    edge,
                    original: pic.original,
                    info,
                }))
            })
            .await
            .map_err(|e| e.to_string())?
        });
        self.job = Some(task.abort_handle());
        cx.spawn_in(w, async move |weak, cx| {
            let result = task.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = weak.update_in(cx, |this, w, cx| {
                if this.generation.load(Ordering::Acquire) != serial {
                    return;
                }
                this.job = None;
                if let Some(old) = this.active.take() {
                    let _ = w.drop_image(old.image.clone());
                }
                match result {
                    Ok(frame) => {
                        this.cache.retain(|f| f.version.path != frame.version.path);
                        this.cache.insert(0, frame.clone());
                        while this.cache.len() > 8
                            || this.cache.iter().map(|f| f.bytes).sum::<usize>() > CPU_CACHE
                        {
                            this.cache.pop();
                        }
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
        let Some(next) = self
            .pos
            .checked_add_signed(d)
            .filter(|i| *i < self.order.len())
        else {
            return;
        };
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

impl Render for Viewer {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let edge = self.edge(w);
        if edge > self.requested
            && self.active.as_ref().is_some_and(|f| {
                f.original.0.max(f.original.1) > self.requested as usize
                    || f.version
                        .path
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("svg"))
            })
        {
            self.request(edge, w, cx);
        }
        let name = self
            .path()
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let muted = cx.theme().muted_foreground;
        let button = |id: &'static str| Button::new(id).small().compact().ghost();
        let mut footer = h_flex()
            .h(px(36.))
            .px_2()
            .gap_1()
            .flex_shrink_0()
            .child(
                button("previous")
                    .icon(IconName::ChevronLeft)
                    .on_click(cx.listener(|this, _, w, cx| this.step(-1, w, cx))),
            )
            .child(
                button("next")
                    .icon(IconName::ChevronRight)
                    .on_click(cx.listener(|this, _, w, cx| this.step(1, w, cx))),
            );
        let content = if let Some(frame) = &self.active {
            footer = footer
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(frame.info.clone()),
                )
                .child(
                    button("fit")
                        .label("Fit")
                        .on_click(cx.listener(|this, _, w, cx| this.zoom(false, w, cx))),
                )
                .child(
                    button("actual")
                        .label("100%")
                        .on_click(cx.listener(|this, _, w, cx| this.zoom(true, w, cx))),
                );
            preview_image::image_canvas(
                cx.entity(),
                self.tile,
                frame.image.clone(),
                frame.original,
                self.view,
                cx,
            )
            .into_any_element()
        } else {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(muted)
                .child(self.status.clone())
                .into_any_element()
        };
        v_flex()
            .size_full()
            .font_family(self.font.clone())
            .track_focus(&self.focus)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, w, cx| {
                match event.keystroke.key.as_str() {
                    "escape" | "space" => {
                        if !event.is_held {
                            w.remove_window()
                        }
                    }
                    "left" | "up" => this.step(-1, w, cx),
                    "right" | "down" => this.step(1, w, cx),
                    "0" => this.zoom(false, w, cx),
                    "1" => this.zoom(true, w, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(TitleBar::new().child(div().flex_1().truncate().text_sm().child(name)))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(content),
            )
            .child(footer)
    }
}
