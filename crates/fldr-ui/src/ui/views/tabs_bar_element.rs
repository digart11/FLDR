//! Flat TabsBar surface: math layout + measured labels + hit slots (1 layout node).

use crate::app::App;
use crate::input::action::Action;
use crate::ui::dg::cut::RectCut;
use crate::ui::drag_hover::{DragHoverCommand, DragHoverId, DragHoverKind, DragHoverTarget};
use crate::ui::icons::FldrIcon;
use crate::ui::surface::{
    chrome_font_size_tabs, paint_rounded,
    paint_theme_icon, shape_text, shape_text_truncated, text_origin_y, Slot,
};
use fldr_model::pane::TabId;
use gpui::ColorExt as _;
use gpui::{
    point, px, size, App as GpuiApp, Bounds, ContentMask, Corners, DispatchPhase, Element,
    ElementId, Font, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Refineable, ShapedLine, SharedString,
    Style, StyleRefinement, Styled, TextAlign, WeakEntity, Window,
};
use std::sync::Arc;
use std::{cell::RefCell, rc::Rc};

/// Resting slots from the final compressed/visible projection, without FLIP.
/// Insertion uses these slots so animated neighbors cannot move the target.
#[derive(Default)]
pub(crate) struct TabDropGeometry {
    slots: Vec<(usize, Slot)>,
    count: usize,
}

impl TabDropGeometry {
    pub(crate) fn boundary_at(&self, x: f32) -> usize {
        self.slots
            .iter()
            .find(|(_, slot)| x < slot.x + slot.w * 0.5)
            .map_or_else(|| self.slots.last().map_or(self.count, |(i, _)| i + 1), |(index, _)| *index)
    }
}

#[derive(Clone)]
pub(crate) struct TabBarItem {
    pub pane_id: TabId,
    pub label: String,
    pub is_active: bool,
    pub tag_rgb: Option<[u8; 3]>,
    pub closing: Option<std::time::Instant>,
    /// Location glyph drawn before the label (folder, recycle bin, ...).
    pub icon: FldrIcon,
    /// Icon-pack texture (Shell / icon theme folder); wins over `icon`.
    pub icon_tex: Option<std::sync::Arc<gpui::RenderImage>>,
}

#[derive(Clone, Copy, Debug)]
enum TabHit {
    Activate(usize),
    Close(usize),
    NewTab,
    PreviousPage,
    NextPage,
}

pub(crate) struct TabsBarElement {
    id: ElementId,
    app: WeakEntity<App>,
    tabs: Arc<Vec<TabBarItem>>,
    drop_geometry: Rc<RefCell<TabDropGeometry>>,
    reorder: Option<crate::ui::tab_reorder::TabReorderPreview>,
    instant: bool,
    window_count: Option<usize>,
    active: Option<TabId>,
    font: Font,
    font_size: Pixels,
    windows_theme: bool,
    bar_bg: Hsla,
    active_bg: Hsla,
    hover_bg: Hsla,
    active_fg: Hsla,
    tab_fg: Hsla,
    muted: Hsla,
    border: Hsla,
    outline: Hsla,
    style: StyleRefinement,
}

struct TabGeom {
    tab: Slot,
    advance: f32,
    label: Slot,
    close: Slot,
    tag: Option<Slot>,
    icon: Option<Slot>,
    visible: bool,
    opacity: f32,
}

struct TabCount {
    tooltip: gpui::AnyElement,
    pill: Slot,
    digits: ShapedLine,
}

pub(crate) struct TabsBarPrepaint {
    counter: Option<TabCount>,
    labels: Vec<ShapedLine>,
    geoms: Vec<TabGeom>,
    new_btn: Slot,
    previous: Option<Slot>,
    next: Option<Slot>,
    page_size: usize,
    strip_h: f32,
    radius: f32,
    hitboxes: Arc<Vec<gpui::Hitbox>>,
}

fn tab_hover_targets(
    tabs: &[TabBarItem],
    geoms: &[TabGeom],
    bounds: Bounds<Pixels>,
    mask: Bounds<Pixels>,
    zoom: f32,
) -> Vec<DragHoverTarget> {
    let mut order: Vec<_> = (0..tabs.len()).collect();
    // The drag-hover broker searches targets in reverse paint order.
    order.sort_by_key(|i| tabs[*i].is_active);
    order.into_iter().map(|i| (&tabs[i], &geoms[i]))
        .filter(|(tab, geom)| geom.visible && tab.closing.is_none())
        .filter_map(|(tab, geom)| {
            let full = geom.tab.to_bounds(bounds.origin);
            let bounds = full.intersect(&bounds).intersect(&mask);
            (bounds.size.width > px(0.0) && bounds.size.height > px(0.0)).then(|| DragHoverTarget {
                id: DragHoverId::Tab(tab.pane_id),
                bounds,
                kind: DragHoverKind::Tab { full, radius: px(crate::ui::tab_shape::RADIUS * zoom) },
                command: DragHoverCommand::Process(Action::FocusTab(tab.pane_id)),
                // The destination is resolved from the live tab at drop time.
                drop_command: None,
            })
        })
        .collect()
}

// Tessellate adjacent pieces together so their shared edges are internal.
fn paint_material(window: &mut Window, origin: gpui::Point<Pixels>,
    pieces: &[Vec<crate::ui::tab_shape::Point>], color: Hsla) {
    if pieces.is_empty() { return; }
    let mut path = gpui::PathBuilder::fill();
    for points in pieces {
        if points.len() < 3 { continue; }
        path.move_to(origin + point(px(points[0].0), px(points[0].1)));
        for p in &points[1..] { path.line_to(origin + point(px(p.0), px(p.1))); }
        path.close();
    }
    if let Ok(path) = path.build() { window.paint_path(path, color); }
}

/// Subdue the label by tone. Fading both glyphs and their parent makes
/// small text especially hard to read over a translucent tab.
pub(crate) fn inactive_label(active: Hsla, inactive: Hsla) -> Hsla {
    let a = gpui::hsla_to_rgba(active);
    let b = gpui::hsla_to_rgba(inactive);
    let mix = |x: f32, y: f32| x + (y - x) * 0.5;
    gpui::rgb_to_hsla(gpui::Rgba::new(
        mix(a.red, b.red), mix(a.green, b.green), mix(a.blue, b.blue), 1.0,
    ))
}

impl TabsBarElement {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        app: WeakEntity<App>,
        tabs: Vec<TabBarItem>,
        active: Option<TabId>,
        font: Font,
        font_size: Pixels,
        windows_theme: bool,
        bar_bg: Hsla,
        active_bg: Hsla,
        hover_bg: Hsla,
        active_fg: Hsla,
        tab_fg: Hsla,
        muted: Hsla,
        border: Hsla,
        outline: Hsla,
    ) -> Self {
        Self {
            id: ElementId::Name(SharedString::from("tabs-bar-surface")),
            app,
            tabs: Arc::new(tabs),
            drop_geometry: Rc::default(),
            reorder: None,
            instant: false,
            window_count: None,
            active,
            font,
            font_size,
            windows_theme,
            bar_bg,
            active_bg,
            hover_bg,
            active_fg,
            tab_fg,
            muted,
            border,
            outline,
            style: StyleRefinement::default(),
        }
    }

    pub(crate) fn window_count(mut self, total: Option<usize>) -> Self {
        self.window_count = total;
        self
    }

    pub(crate) fn interaction(
        mut self,
        geometry: Rc<RefCell<TabDropGeometry>>,
        reorder: Option<crate::ui::tab_reorder::TabReorderPreview>,
        instant: bool,
    ) -> Self {
        self.drop_geometry = geometry;
        self.reorder = reorder;
        self.instant = instant;
        self
    }
}

impl IntoElement for TabsBarElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Styled for TabsBarElement {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

fn count_hint(total: usize) -> String {
    let noun = if total == 1 { "tab" } else { "tabs" };
    format!("{total} open {noun} in this window")
}

// Keep the page and all hit regions untouched. When the add button is flush
// right, the space above its centered plus glyph is still free.
fn count_position(width: f32, height: f32, add_right: f32, label: f32, zoom: f32) -> (f32, f32) {
    if width - add_right >= label + 12.0 * zoom {
        (width - label - 8.0 * zoom, (height - 12.0 * zoom) * 0.5)
    } else {
        ((width - label - 4.0 * zoom).max(0.0), 0.5 * zoom)
    }
}

// Keep the original pixel-snapped digit center independent of the fill and hit area.
fn count_bounds(x: f32, y: f32, label: f32, zoom: f32) -> Slot {
    let pad_y = y.min(1.5 * zoom);
    Slot::new(x - 3.0 * zoom, y - pad_y, label + 6.0 * zoom, 12.0 * zoom + pad_y * 2.0)
}

// Above the add glyph the compact slot has only one spare pixel at the
// right edge. In the normal gutter leave a gap next to the add button.
fn count_capsule(anchor: &Slot, add_right: f32, zoom: f32) -> Slot {
    let extra = if anchor.y <= 0.0 {
        0.5 * zoom
    } else {
        (anchor.x - add_right - zoom).clamp(0.0, 2.5 * zoom)
    };
    Slot::new(anchor.x - extra, anchor.y, anchor.w + 2.0 * extra, anchor.h)
}

// DirectWrite bounds are relative to the baseline, with positive Y up.
// Preserve shaped positions and bearings, including the narrow ink of a 1.
fn count_ink(line: &ShapedLine, window: &Window) -> Option<Bounds<Pixels>> {
    let mut ink: Option<Bounds<Pixels>> = None;
    for run in &line.runs {
        for glyph in &run.glyphs {
            let digit = char::from(*line.text.as_bytes().get(glyph.index)?);
            let b = window.text_system().typographic_bounds(run.font_id, line.font_size, digit).ok()?;
            let origin = glyph.position + point(b.left(), -b.bottom());
            let bounds = Bounds::new(origin, b.size);
            ink = Some(ink.map_or(bounds, |previous| previous.union(&bounds)));
        }
    }
    ink
}

fn count_origin(
    pill: Bounds<Pixels>,
    ink: Bounds<Pixels>,
    baseline: Pixels,
    snap: impl Fn(Pixels) -> Pixels,
) -> gpui::Point<Pixels> {
    // GPUI snaps the two edges of a quad separately. Center on those edges
    // and leave the text renderer in charge of subpixel glyph placement.
    let center = Bounds::from_corners(pill.origin.map(&snap), pill.bottom_right().map(snap)).center();
    center - ink.center() - point(px(0.), baseline)
}

impl Element for TabsBarElement {
    type RequestLayoutState = Style;
    type PrepaintState = TabsBarPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) -> (LayoutId, Self::RequestLayoutState) {
        crate::perf::count("tabs.bar.layout");
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        let strip_h = if self.windows_theme { 46.0 } else { 40.0 } * zoom;
        let mut style = Style::default();
        style.refine(&self.style);
        style.size.width =
            gpui::Length::Definite(gpui::DefiniteLength::Relative(gpui::relative(1.0)));
        style.size.height = gpui::Length::Definite(gpui::DefiniteLength::Absolute(
            gpui::AbsoluteLength::Pixels(px(strip_h)),
        ));
        (window.request_layout(style.clone(), [], cx), style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Style,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) -> Self::PrepaintState {
        let _perf = crate::perf::span("tabs.bar.prepaint");
        crate::perf::count("tabs.bar.prepaint");
        let mut hitboxes = vec![window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)];

        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        // Force chrome type scale (ignore body font_size from caller).
        self.font_size = chrome_font_size_tabs(window, self.windows_theme);
        let strip_h = if self.windows_theme { 46.0 } else { 40.0 } * zoom;
        let tab_h = if self.windows_theme { 38.0 } else { 30.0 } * zoom;
        let tab_width = crate::ui::tab_shape::WIDTH * zoom;
        let overlap = crate::ui::tab_shape::OVERLAP * zoom;
        let gap = 2.0 * zoom;
        let close_sz = if self.windows_theme { 22.0 } else { 18.0 } * zoom;
        let pad_x = 8.0 * zoom;
        let pad_in = 18.0 * zoom;
        let radius = 3.0 * zoom;
        let new_sz = if self.windows_theme { 32.0 } else { 26.0 } * zoom;
        let tag_dot = 9.0 * zoom;
        let icon_w = if self.windows_theme { 18.0 } else { 16.0 } * zoom;

        let mut labels = Vec::with_capacity(self.tabs.len());
        let mut label_font = self.font.clone();
        label_font.weight = gpui::FontWeight::SEMIBOLD;

        let show_add = crate::ui::tab_overflow::add_button_fits(f32::from(bounds.size.width), pad_x, new_sz, gap);
        let avail = (f32::from(bounds.size.width) - pad_x * 2.0 - if show_add { new_sz + gap } else { 0. }).max(0.0);

        let overflow = self.tabs.len() as f32 * (tab_width - overlap) + overlap > avail;
        let show_pagers = overflow && crate::ui::tab_overflow::pagers_fit(avail, new_sz, gap, zoom);
        let nav_space = if show_pagers { 2.0 * (new_sz + gap) } else { 0.0 };
        let tab_area = (avail - nav_space).max(1.0);
        let page_size = crate::ui::tab_shape::page_size(tab_area, zoom);
        let page = window.use_keyed_state("tabs-overflow-page", cx, |_, _| (0usize, None::<TabId>, 0usize));
        let first = page.update(cx, |state, _| {
            let active = self.tabs.iter().position(|tab| tab.is_active).unwrap_or(0);
            state.0 = crate::ui::tab_overflow::page_start(state.0, self.tabs.len(), page_size,
                active, state.1 != self.active || state.2 != page_size);
            state.1 = self.active;
            state.2 = page_size;
            state.0
        });
        let visible_tabs: Vec<_> = (0..self.tabs.len()).map(|i| i >= first && i < first + page_size).collect();
        let scale = (tab_area / tab_width).min(1.0);
        let y0 = (strip_h - tab_h) * 0.5;
        let mut slicer = RectCut::new(pad_x + nav_space, y0, tab_area, tab_h);
        let mut geoms = Vec::with_capacity(self.tabs.len());
        for (i, tab) in self.tabs.iter().enumerate() {
            if !visible_tabs[i] {
                labels.push(shape_text("", &self.font, self.font_size, self.tab_fg, window));
                // Tabs on other pages retain their original tree indices.
                geoms.push(TabGeom {
                    tab: Slot::new(slicer.x, y0, 0.0, 0.0),
                    advance: 0.,
                    label: Slot::new(slicer.x, y0, 0.0, 0.0),
                    close: Slot::new(slicer.x, y0, 0.0, 0.0),
                    tag: None,
                    icon: None,
                    visible: false,
                    opacity: 0.0,
                });
                continue;
            }

            let openness = tab.closing.map_or(1.0, |started| {
                if self.instant {
                    return 0.0;
                }
                let t = started.elapsed().as_secs_f32() * 1000.0 / crate::ui::motion::TAB_MS as f32;
                if t < 1.0 {
                    window.request_animation_frame();
                }
                1.0 - crate::ui::motion::ease_out_quart(t)
            });
            // The feet overlap, but the outer width includes them. Only a
            // viewport narrower than one tab limits its visible slot.
            let advance = (tab_width - overlap) * openness;
            let mut tab_slot = slicer.cut_left(advance);
            tab_slot.w = tab_width.min(tab_area) * openness;
            if tab.is_active { tab_slot.h = strip_h - y0; }
            let mut tab_cut = RectCut::new(tab_slot.x, tab_slot.y, tab_slot.w, tab_slot.h);
            tab_cut.pad(pad_in * scale.max(0.5), 0.0);

            let tag = if tab.tag_rgb.is_some() {
                let tag_cut = tab_cut.cut_left(tag_dot);
                tab_cut.cut_left(6.0 * zoom);
                Some(Slot::new(
                    tag_cut.x,
                    y0 + (tab_h - tag_dot) * 0.5,
                    tag_dot,
                    tag_dot,
                ))
            } else {
                None
            };
            let icon = if tag.is_none() && tab_cut.w > icon_w + close_sz + 24.0 * zoom {
                let icon_cut = tab_cut.cut_left(icon_w);
                tab_cut.cut_left(6.0 * zoom);
                Some(Slot::new(icon_cut.x, y0 + (tab_h - icon_w) * 0.5, icon_w, icon_w))
            } else {
                None
            };
            let close_raw = tab_cut.cut_right(close_sz);
            let close = Slot::new(
                close_raw.x,
                y0 + (tab_h - close_sz) * 0.5,
                close_sz,
                close_sz,
            );
            tab_cut.cut_right(4.0 * zoom);
            let label_rem = tab_cut.remaining();
            let label = Slot::new(label_rem.x, y0, label_rem.w, tab_h);
            geoms.push(TabGeom {
                tab: tab_slot,
                advance,
                label,
                close,
                tag,
                icon,
                visible: true,
                opacity: openness,
            });
            let color = if tab.is_active { self.active_fg } else { self.tab_fg };
            labels.push(shape_text_truncated(&tab.label, &label_font, self.font_size,
                color, label.w.max(0.0), window));
        }

        // Paint, drag starts, and reorder boundaries share this exact projection.
        self.drop_geometry.replace(TabDropGeometry {
            slots: geoms
                .iter()
                .enumerate()
                .filter(|(i, g)| g.visible && self.tabs[*i].closing.is_none())
                .map(|(i, g)| (i, g.tab))
                .collect(),
            count: self.tabs.len(),
        });
        let viewport = [f32::from(bounds.size.width), tab_width, zoom];
        let now = std::time::Instant::now();
        let motion = window.use_keyed_state("tabs-neighbor-motion", cx, |_, _| {
            crate::ui::dg::motion::RowMotion::<TabId>::new(0, viewport)
        });
        let mut targets: Vec<_> = geoms
            .iter()
            .enumerate()
            .filter(|(_, g)| g.visible)
            .map(|(i, g)| (self.tabs[i].pane_id, i, g.tab.x))
            .collect();
        if let Some(preview) = self.reorder.as_ref().filter(|preview| !preview.copying) {
            let ids: Vec<_> = self.tabs.iter().map(|tab| tab.pane_id).collect();
            let mut x = pad_x + nav_space;
            for pane in
                crate::ui::tab_reorder::projected_order(&ids, preview.dragged, preview.boundary)
            {
                if let Some(target) = targets.iter_mut().find(|(id, _, _)| *id == pane) {
                    target.2 = x;
                    x += geoms[target.1].advance;
                }
            }
        }
        // Closing slots already release their width on their own timeline.
        let instant = self.instant || self.tabs.iter().any(|tab| tab.closing.is_some());
        let (positions, animating) = motion.update(cx, |motion, _| {
            motion.sample(&targets, 0, viewport, instant, now)
        });
        for (i, x, opacity) in positions {
            let g = &mut geoms[i];
            let offset = x - g.tab.x;
            g.tab.x += offset;
            g.label.x += offset;
            g.close.x += offset;
            if let Some(tag) = &mut g.tag {
                tag.x += offset;
            }
            g.opacity *= opacity;
        }
        if animating {
            window.request_animation_frame();
        }

        let last_tab_right = geoms.iter().filter(|geom| geom.visible)
            .map(|geom| geom.tab.x + geom.tab.w).fold(pad_x + nav_space, f32::max);
        let new_x = crate::ui::tab_overflow::new_tab_x(last_tab_right, gap,
            f32::from(bounds.size.width) - pad_x - new_sz);
        let new_btn = if show_add { Slot::new(new_x, y0 + (tab_h - new_sz) * 0.5, new_sz, new_sz) }
            else { Slot::new(0., 0., 0., 0.) };
        let previous = show_pagers.then(|| Slot::new(pad_x, y0, new_sz, tab_h));
        let next = show_pagers.then(|| Slot::new(pad_x + new_sz + gap, y0, new_sz, tab_h));

        let targets = tab_hover_targets(&self.tabs, &geoms, bounds, window.content_mask().bounds, zoom);
        // Native caption hit testing must stop at real controls, just as it did
        // for the old tab chips. During DnD the strip's parent owns the drop, so
        // these foreground hitboxes must not hide that parent's hitbox.
        if !cx.has_active_drag() {
            for control in targets.iter().map(|target| target.bounds)
                .chain([Some(new_btn), previous, next].into_iter().flatten().map(|slot| slot.to_bounds(bounds.origin).intersect(&bounds)))
            {
                hitboxes.push(window.insert_hitbox(control, gpui::HitboxBehavior::BlockMouseExceptScroll));
            }
        }
        if let Some(app) = self.app.upgrade() {
            app.update(cx, |this, _| {
                // Replace this strip's projection: hidden/closing tabs must not
                // keep old drop rectangles while the other panes remain cached.
                this.pending_drag_hover_targets.retain(|target| {
                    !matches!(target.id, DragHoverId::Tab(id) if self.tabs.iter().any(|tab| tab.pane_id == id))
                });
                for target in targets {
                    this.register_drag_hover_target(target);
                }
            });
        }

        let counter = self.window_count.filter(|n| *n != 0 && show_add).map(|total| {
            use gpui::prelude::*;
            let text = total.to_string();
            let width = (text.len() as f32 * 7.0 + 2.0) * zoom;
            let (x, y) = count_position(bounds.size.width.into(), strip_h, new_x + new_sz, width, zoom);
            let digits = shape_text(text, &self.font, px(10.5 * zoom), self.muted, window);
            let mut label = gpui::div()
                .id("window-tab-count")
                .w(px(width))
                .h(px(12.0 * zoom))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(count_hint(total)).build(window, cx)
                })
                .into_any_element();
            label.layout_as_root(
                size(gpui::AvailableSpace::Definite(px(width)), gpui::AvailableSpace::Definite(px(12.0 * zoom))),
                window,
                cx,
            );
            label.prepaint_at(bounds.origin + point(px(x), px(y)), window, cx);
            TabCount { tooltip: label, pill: count_bounds(x, y, width, zoom), digits }
        });

        TabsBarPrepaint {
            counter,
            labels,
            geoms,
            new_btn,
            previous,
            next,
            page_size,
            strip_h,
            radius,
            hitboxes: Arc::new(hitboxes),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut GpuiApp,
    ) {
        let _perf = crate::perf::span("tabs.bar.paint");
        crate::perf::count("tabs.bar.paint");

        let app = self.app.clone();
        let tabs = self.tabs.clone();
        let active_bg = self.active_bg;
        let hover_bg = self.hover_bg;
        let muted = self.muted;
        let border = self.border;
        let radius = prepaint.radius;
        let strip_h = prepaint.strip_h;
        let origin = bounds.origin;

        // Hover from live mouse (no extra state).
        let mouse = window.mouse_position();
        let mlx = f32::from(mouse.x - origin.x);
        let mly = f32::from(mouse.y - origin.y);
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        let shape = |g: &TabGeom| crate::ui::tab_shape::polygon(
            g.tab.x, g.tab.y, g.tab.w, g.tab.h, crate::ui::tab_shape::RADIUS * zoom,
        );
        let hit_shapes: Vec<_> = prepaint.geoms.iter().map(shape).collect();
        let mut hit_order: Vec<_> = (0..tabs.len()).collect();
        hit_order.sort_by_key(|i| (!tabs[*i].is_active, std::cmp::Reverse(*i)));
        let hover_i = hit_order.iter().copied().find(|i| prepaint.geoms[*i].visible
            && tabs[*i].closing.is_none()
            && crate::ui::tab_shape::contains(&hit_shapes[*i], (mlx,mly)));
        let hover_state = window.use_keyed_state("fileop-tab-hover", cx, |_, _|
            std::collections::HashMap::<TabId, (f32, std::time::Instant)>::new());
        let now = std::time::Instant::now();
        let instant = self.instant || cx.reduce_motion();
        let visible_ids: std::collections::HashSet<_> = self.tabs.iter().map(|tab| tab.pane_id).collect();
        let hover_levels = hover_state.update(cx, |levels, _| {
            levels.retain(|id, _| visible_ids.contains(id));
            self.tabs.iter().enumerate().map(|(index, tab)| {
                let target = if hover_i == Some(index) { 1.0 } else { 0.0 };
                let (value, last) = levels.entry(tab.pane_id).or_insert((0.0, now));
                let step = (now.duration_since(*last).as_secs_f32() / 0.10).min(1.0);
                *value = if instant { target } else { *value + (target - *value).clamp(-step, step) };
                *last = now;
                (*value, (*value - target).abs() > 0.001)
            }).collect::<Vec<_>>()
        });
        if hover_levels.iter().any(|(_, active)| *active) { window.request_animation_frame(); }
        if prepaint.hitboxes.iter().any(|hitbox| hitbox.is_hovered(window))
            && (hover_i.is_some() || prepaint.new_btn.contains(mlx, mly))
        {
            if let Some(hitbox) = prepaint.hitboxes.iter().find(|hitbox| hitbox.is_hovered(window)) {
                window.set_cursor_style(gpui::CursorStyle::PointingHand, hitbox);
            }
        }

        let windows_theme = self.windows_theme;
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        // Match old theme_icon sizes (px @ 16rem, then zoom).
        let close_icon_px = if windows_theme { 11.0 } else { 10.0 } * zoom;
        let plus_icon_px = if windows_theme { 15.0 } else { 13.0 } * zoom;

        style.paint(bounds, window, cx, |window, cx| {
            // Geometry and hit priority stay unchanged. Partition ALL coats,
            // not just the active tab, so overlap never changes material density.
            let mut paint_order: Vec<_> = (0..tabs.len()).filter(|i| prepaint.geoms[*i].visible).collect();
            paint_order.sort_by_key(|index| tabs[*index].is_active);
            let silhouettes: Vec<_> = paint_order.iter().map(|i| hit_shapes[*i].clone()).collect();
            let bar = vec![(0.,0.), (f32::from(bounds.size.width),0.),
                (f32::from(bounds.size.width),strip_h), (0.,strip_h)];
            let partition = crate::ui::tab_shape::partition(bar, &silhouettes);
            paint_material(window, origin, &partition.bar, self.bar_bg);
            let active_layer = paint_order.iter().position(|&i| tabs[i].is_active);
            let active = active_layer.map(|layer| silhouettes[layer].as_slice());
            let line_h = 1.0 / window.scale_factor();

            // Paint background tabs first and the active surface last. Pointer
            // priority uses the reverse order with the same curved silhouette.
            for (layer, i) in paint_order.into_iter().enumerate() {
                let tab = &tabs[i];
                let g = &prepaint.geoms[i];
                if !g.visible {
                    continue;
                }
                let tab_b = g.tab.to_bounds(origin);
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: Bounds {
                            origin: point(tab_b.origin.x - px(line_h), tab_b.origin.y - px(line_h)),
                            size: size(tab_b.size.width + px(2.0 * line_h),
                                tab_b.size.height + px(2.0 * line_h)),
                        }.intersect(&bounds),
                        fade_out: Default::default(),
                    }),
                    |window| {
                        let weight = crate::ui::tab_shape::surface_hover(tab.is_active, hover_levels[i].0);
                        let material = if tab.is_active { active_bg } else {
                            crate::ui::address_surface::darker(active_bg, crate::ui::address_policy::inactive_reduction(weight) * 0.25)
                        };
                        // Material density is stable during open/close/overflow fades;
                        // geometry still animates and content keeps its opacity below.
                        paint_material(window, origin, &partition.tabs[layer], material);
                        let icon_opacity = g.opacity * if tab.is_active { 1.0 } else { 0.65 };
                        window.with_element_opacity(Some(icon_opacity), |window| {
                            // Active state is conveyed by the connected navigation material.
                            if let (Some(tag_slot), Some(rgb)) = (g.tag, tab.tag_rgb) {
                                let c = gpui::rgb(
                                    (u32::from(rgb[0]) << 16)
                                        | (u32::from(rgb[1]) << 8)
                                        | u32::from(rgb[2]),
                                );
                                paint_rounded(
                                    window,
                                    tag_slot.to_bounds(origin),
                                    tag_slot.h * 0.5,
                                    gpui::rgb_to_hsla(c),
                                );
                            }

                            if let (Some(icon_slot), Some(tex)) = (g.icon, tab.icon_tex.clone()) {
                                let side = icon_slot.w.min(icon_slot.h);
                                let image = Slot::new(
                                    icon_slot.x + (icon_slot.w - side) * 0.5,
                                    icon_slot.y + (icon_slot.h - side) * 0.5,
                                    side,
                                    side,
                                );
                                let image = crate::ui::thumbs::contain_bounds(
                                    &tex,
                                    image.to_bounds(origin),
                                );
                                let _ = window.paint_image(
                                    image,
                                    image,
                                    Corners::default(),
                                    tex,
                                    0,
                                    false,
                                );
                            } else if let Some(icon_slot) = g.icon {
                                let icon_color = if tab.is_active { self.active_fg } else { muted };
                                paint_theme_icon(
                                    window,
                                    cx,
                                    origin,
                                    icon_slot,
                                    tab.icon,
                                    windows_theme,
                                    14.0 * zoom,
                                    icon_color,
                                );
                            }
                        });
                        window.with_element_opacity(Some(g.opacity), |window| {
                            if let Some(line) = prepaint.labels.get(i) {
                                let lb = g.label.to_bounds(origin);
                                window.with_content_mask(
                                    Some(ContentMask {
                                        bounds: lb.intersect(&bounds),
                                        fade_out: gpui::Edges {
                                            right: if line.width() > lb.size.width {
                                                px(8.0 * zoom)
                                            } else {
                                                px(0.0)
                                            },
                                            ..Default::default()
                                        },
                                    }),
                                    |window| {
                                        // origin = top of label slot; line_height = slot h → GPUI centers glyphs.
                                        let ty = origin.y + px(text_origin_y(g.label.y, zoom));
                                        let _ = line.paint(
                                            point(lb.origin.x, ty),
                                            px(g.label.h),
                                            TextAlign::Left,
                                            None,
                                            window,
                                            cx,
                                        );
                                    },
                                );
                            }
                        });
                        window.with_element_opacity(Some(icon_opacity), |window| {
                            if g.close.contains(mlx, mly) {
                                paint_rounded(
                                    window,
                                    g.close.to_bounds(origin),
                                    radius * 0.6,
                                    border.opacity(0.45),
                                );
                            }
                            paint_theme_icon(
                                window,
                                cx,
                                origin,
                                g.close,
                                FldrIcon::X,
                                windows_theme,
                                close_icon_px,
                                muted,
                            );
                        });
                    },
                );
            }

            // All exposed inactive edges share one faint stroke. Only the
            // active contour joins the full-width navigation baseline.
            crate::ui::window_chrome::paint_inactive_tab_outlines(
                window, bounds, partition.inactive_contours(active_layer), self.outline,
            );
            crate::ui::window_chrome::paint_tab_outline(window, bounds, active, self.outline);

            if prepaint.new_btn.w > 0. {
            if prepaint.new_btn.contains(mlx, mly) {
                paint_rounded(window, prepaint.new_btn.to_bounds(origin), radius, hover_bg);
            }
            paint_theme_icon(
                window,
                cx,
                origin,
                prepaint.new_btn,
                FldrIcon::Plus,
                windows_theme,
                plus_icon_px,
                muted,
            );

            }

            for (slot, glyph) in [(prepaint.previous, FldrIcon::ArrowLeft), (prepaint.next, FldrIcon::CaretRight)] {
                if let Some(slot) = slot {
                    if slot.contains(mlx, mly) { paint_rounded(window, slot.to_bounds(origin), radius, hover_bg); }
                    paint_theme_icon(window, cx, origin, slot, glyph, windows_theme, plus_icon_px, muted);
                }
            }
            if let Some(TabCount { tooltip, pill, digits }) = &mut prepaint.counter {
                let anchor = pill.to_bounds(origin);
                let add = &prepaint.new_btn;
                let bg = count_capsule(pill, add.x + add.w, zoom);
                paint_rounded(window, bg.to_bounds(origin), bg.h * 0.5, muted.opacity(0.10));
                let height = px(12.0 * zoom);
                let baseline = (height + digits.ascent - digits.descent) * 0.5;
                let ink = count_ink(digits, window).unwrap_or_else(|| {
                    Bounds::new(point(px(0.), -baseline), size(digits.width(), height))
                });
                let at = count_origin(anchor, ink, baseline, |p| window.pixel_snap(p));
                let _ = digits.paint(at, height, TextAlign::Left, None, window, cx);
                tooltip.paint(window, cx);
            }
            // Hit table for input
            let mut hits: Vec<(Slot, TabHit)> = Vec::with_capacity(tabs.len() * 2 + 1);
            for i in hit_order.iter().copied() {
                let g = &prepaint.geoms[i];
                if !g.visible || tabs[i].closing.is_some() {
                    continue;
                }
                let close = g
                    .close
                    .to_bounds(origin)
                    .intersect(&g.tab.to_bounds(origin));
                hits.push((
                    Slot::new(
                        f32::from(close.origin.x - origin.x),
                        f32::from(close.origin.y - origin.y),
                        f32::from(close.size.width),
                        f32::from(close.size.height),
                    ),
                    TabHit::Close(i),
                ));
                hits.push((g.tab, TabHit::Activate(i)));
            }
            hits.push((prepaint.new_btn, TabHit::NewTab));
            if let Some(slot) = prepaint.previous { hits.push((slot, TabHit::PreviousPage)); }
            if let Some(slot) = prepaint.next { hits.push((slot, TabHit::NextPage)); }
            let page_size = prepaint.page_size;
            let page = window.use_keyed_state("tabs-overflow-page", cx, |_, _| (0usize, None::<TabId>, 0usize));

            let Some(app_entity) = app.upgrade() else {
                return;
            };
            let tabs_hit = tabs.clone();
            let active_for_new = self.active;
            let hits = Arc::new(hits);

            let hit_view = app_entity.clone();
            let press = window.use_keyed_state("tab-drag-press", cx, |_, _| {
                None::<(gpui::Point<Pixels>, TabId, gpui::Point<Pixels>)>
            });
            let wheel_page = page.clone();
            let wheel_app = app_entity.clone();
            let wheel_count = tabs.len();
            window.on_mouse_event::<gpui::ScrollWheelEvent>(move |event, phase, window, cx| {
                if phase != DispatchPhase::Bubble || !bounds.contains(&event.position) { return; }
                let delta = event.delta.pixel_delta(window.line_height());
                let amount = if delta.x != px(0.) { delta.x } else { delta.y };
                if amount == px(0.) { return; }
                wheel_page.update(cx, |state, _| {
                    state.0 = if amount < px(0.) { (state.0 + page_size).min(wheel_count.saturating_sub(1) / page_size * page_size) }
                        else { state.0.saturating_sub(page_size) };
                });
                wheel_app.update(cx, |this, cx| {
                    for view in this.pane_tabs_cache.values() { view.update(cx, |_, cx| cx.notify()); }
                    cx.notify();
                });
                window.refresh();
                cx.stop_propagation();
            });
            let down_press = press.clone();
            let hitboxes = prepaint.hitboxes.clone();
            let geoms: Vec<_> = prepaint.geoms.iter().map(|g| g.tab).collect();
            window.on_mouse_event::<MouseDownEvent>(move |ev, phase, window, cx| {
                if phase != DispatchPhase::Bubble || ev.button != MouseButton::Left {
                    return;
                }
                if !bounds.contains(&ev.position) || !hitboxes.iter().any(|hitbox| hitbox.is_hovered(window)) {
                    return;
                }
                let lx = f32::from(ev.position.x - bounds.origin.x);
                let ly = f32::from(ev.position.y - bounds.origin.y);
                let Some(hit) = hits.iter().find_map(|(slot, hit)| {
                    if !slot.contains(lx,ly) { return None; }
                    match hit {
                        TabHit::Activate(i) | TabHit::Close(i) if !crate::ui::tab_shape::contains(&hit_shapes[*i], (lx,ly)) => None,
                        _ => Some(*hit),
                    }
                }) else {
                    return;
                };
                match hit {
                    TabHit::PreviousPage | TabHit::NextPage => {
                        page.update(cx, |state, _| {
                            state.0 = if matches!(hit, TabHit::PreviousPage) { state.0.saturating_sub(page_size) }
                                else { (state.0 + page_size).min(tabs_hit.len().saturating_sub(1) / page_size * page_size) };
                        });
                        hit_view.update(cx, |this, cx| {
                            for view in this.pane_tabs_cache.values() { view.update(cx, |_, cx| cx.notify()); }
                            cx.notify();
                        });
                        window.refresh();
                    }
                    TabHit::Close(i) => {
                        if let Some(tab) = tabs_hit.get(i) {
                            hit_view.update(cx, |this, cx| {
                                this.process_actions(vec![Action::CloseTab(tab.pane_id)]);
                                cx.notify();
                            });
                        }
                    }
                    TabHit::Activate(i) => {
                        if let Some(tab) = tabs_hit.get(i) {
                            let tab_origin = origin + point(px(geoms[i].x), px(geoms[i].y));
                            down_press.update(cx, |press, _| {
                                *press = Some((ev.position, tab.pane_id, tab_origin))
                            });
                            tracing::debug!(pane = tab.pane_id.0, "dnd tab press");
                        }
                    }
                    TabHit::NewTab => {
                        if let Some(anchor) = active_for_new {
                            hit_view.update(cx, |this, cx| {
                                this.process_actions(vec![Action::NewTab(anchor)]);
                                cx.notify();
                            });
                        }
                    }
                }
                cx.stop_propagation();
            });
            let move_press = press.clone();
            let drag_view = app_entity.clone();
            let hover_hitboxes = prepaint.hitboxes.clone();
            window.on_mouse_event::<MouseMoveEvent>(move |ev, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if bounds.contains(&ev.position) && hover_hitboxes.iter().any(|hitbox| hitbox.is_hovered(window)) {
                    window.refresh();
                }
                let pending = move_press.update(cx, |press, _| {
                    if ev.pressed_button != Some(MouseButton::Left) {
                        *press = None;
                        return None;
                    }
                    if press
                        .as_ref()
                        // A deliberate move, not click jitter, starts a tab drag.
                        .is_some_and(|(at, _, _)| (ev.position - *at).magnitude() > 6.0)
                    {
                        press.take()
                    } else {
                        None
                    }
                });
                if cx.has_active_drag() {
                    return;
                }
                let Some((_, pane, tab_origin)) = pending else {
                    return;
                };
                let payload = drag_view.update(cx, |this, cx| {
                    if this.tab_closing.contains_key(&pane) || this.pane_closing.contains_key(&pane)
                    {
                        tracing::debug!(pane = pane.0, "dnd tab start blocked by close");
                        return None;
                    }
                    if !window.modifiers().control {
                        this.animate_pane_drag(pane, true);
                    }
                    this.state.dragging_pane = Some(pane);
                    this.state.drag_pending = false;
                    let content = this.get_or_make_file_panel(pane, cx).clone().into();
                    let container = this.state.find_tabs_container(pane);
                    let size = this
                        .pane_view_bounds
                        .get(&pane)
                        .map(|b| b.size)
                        .or_else(|| {
                            active_for_new
                                .and_then(|a| this.pane_view_bounds.get(&a).map(|b| b.size))
                        })
                        .or_else(|| {
                            container
                                .and_then(|c| this.pane_layout_bounds.get(&c).map(|b| b.size))
                        })
                        .or_else(|| {
                            active_for_new
                                .and_then(|a| this.pane_layout_bounds.get(&a).map(|b| b.size))
                        })
                        .or_else(|| {
                            this.pane_layout_bounds.get(&pane).map(|b| b.size)
                        })
                        .or_else(|| {
                            this.pane_view_bounds
                                .get(&this.state.focused_tile)
                                .map(|b| b.size)
                        });
                    cx.notify();
                    Some(crate::ui::dock::drag::TabDrag {
                        pane_id: pane,
                        origin: window.window_handle().window_id(),
                        content,
                        size,
                    })
                });
                let Some(payload) = payload else {
                    return;
                };
                let view = crate::ui::dock::drag::tab_drag_entity(payload.clone(), cx);
                cx.start_drag(gpui::AnyDrag::new(payload, view).offset(ev.position - tab_origin));
                tracing::debug!(pane = pane.0, "dnd tab started");
                window.refresh();
                cx.stop_propagation();
            });
            let up_press = press.clone();
            let up_view = app_entity;
            window.on_mouse_event::<MouseUpEvent>(move |ev, _, _, cx| {
                if ev.button == MouseButton::Left {
                    let clicked = up_press.update(cx, |press, _| press.take());
                    if let Some((_, pane_id, _)) = clicked {
                        up_view.update(cx, |this, cx| {
                            this.process_actions(vec![Action::FocusTab(pane_id)]);
                            cx.notify();
                        });
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_tab_counter_fits_the_right_gutter_or_the_space_above_add() {
        assert_eq!(count_hint(1), "1 open tab in this window");
        for n in [9, 10, 100, 1000] {
            assert_eq!(count_hint(n), format!("{n} open tabs in this window"));
            for scale in [0.75, 1.0, 1.5, 2.0] {
                let width = (n.to_string().len() as f32 * 7.0 + 2.0) * scale;
                for (height, button, glyph) in [(40., 26., 13.), (46., 32., 15.)] {
                    let (x, y) = count_position(200. * scale, height * scale, 192. * scale, width, scale);
                    assert!(x >= (192. - button) * scale);
                    assert!(y + 12. * scale <= (height - glyph) * 0.5 * scale);
                    let ring = count_bounds(x, y, width, scale);
                    assert!(ring.y >= 0. && ring.y + ring.h <= (height - glyph) * 0.5 * scale);
                    assert!(ring.x + ring.w <= 200. * scale);
                    let (x, y) = count_position(400. * scale, height * scale, 192. * scale, width, scale);
                    assert!(x > 192. * scale);
                    let ring = count_bounds(x, y, width, scale);
                    assert!(ring.x > 192. * scale && ring.x + ring.w <= 400. * scale);
                    assert_eq!(y, (height - 12.) * 0.5 * scale);
                }
            }
        }
    }

    #[test]
    fn window_tab_counter_fill_stays_centered_and_within_the_strip() {
        for zoom in [0.75, 1.0, 1.25, 1.5, 2.0] {
            for digits in 1..=3 {
                let label = (digits as f32 * 7.0 + 2.0) * zoom;
                let add = 192.0 * zoom;
                for width in [200.0 * zoom, add + label + 12.0 * zoom, 400.0 * zoom] {
                    let (x, y) = count_position(width, 40.0 * zoom, add, label, zoom);
                    let slot = count_bounds(x, y, label, zoom);
                    let fill = count_capsule(&slot, add, zoom);
                    assert!((fill.x + fill.w * 0.5 - (x + label * 0.5)).abs() < 0.001);
                    assert_eq!(fill.y, slot.y);
                    assert_eq!(fill.h, slot.h);
                    assert!(fill.x + fill.w <= width);
                    if fill.y > 0.0 { assert!(fill.x > add); }
                    if width == 400.0 * zoom { assert!(fill.w >= 20.0 * zoom); }
                    assert!(fill.w >= fill.h);
                }
            }
        }
    }

    #[test]
    fn window_tab_counter_centers_ink_across_zoom_and_dpi() {
        // Simulate narrow and asymmetric bearings with two- and three-digit runs.
        for (count, left, right) in [(1, 1.4, 4.1), (18, 1.4, 11.6), (101, 1.4, 16.8)] {
            for zoom in [0.75, 1., 1.25, 1.5, 2.] {
                let width = (count.to_string().len() as f32 * 7. + 2.) * zoom;
                for available in [200., 400.] {
                    let (x, y) = count_position(available * zoom, 40. * zoom, 192. * zoom, width, zoom);
                    let ring = count_bounds(x, y, width, zoom).to_bounds(point(px(4.2), px(7.3)));
                    let ink = Bounds::new(point(px(left * zoom), px(-7.6 * zoom)),
                        size(px((right - left) * zoom), px(7.8 * zoom)));
                    let baseline = px(9.8 * zoom);
                    for dpi in [96., 120., 144., 192.] {
                        let scale = dpi / 96.;
                        let snap = |p: Pixels| px((f32::from(p) * scale).round() / scale);
                        let p = count_origin(ring, ink, baseline, snap);
                        let target = point((snap(ring.left()) + snap(ring.right())) * 0.5,
                            (snap(ring.top()) + snap(ring.bottom())) * 0.5);
                        let dx = f32::from(p.x + ink.center().x - target.x) * scale;
                        let dy = f32::from(snap(p.y + baseline) + ink.center().y - target.y) * scale;
                        assert!(dx.abs() < 0.001 && dy.abs() <= 0.501);
                    }
                }
            }
        }
    }

    #[test]
    fn inactive_text_retains_full_coverage_and_an_intermediate_tone() {
        for (active, muted) in [(gpui::white(), gpui::black()), (gpui::black(), gpui::white())] {
            let ink = gpui::hsla_to_rgba(inactive_label(active, muted.opacity(0.3)));
            assert_eq!(ink.alpha, 1.0);
            assert!((ink.red - 0.5).abs() < 0.001);
        }
    }

    #[test]
    fn hover_targets_follow_painted_tabs_and_exclude_hidden_closing_and_clipped_tabs() {
        use fldr_model::layout_tree::TileId;

        let mut tabs: Vec<_> = (1..=5).map(|id| TabBarItem {
            pane_id: TileId(id),
            label: String::new(),
            is_active: id == 1,
            tag_rgb: None,
            closing: None,
            icon: FldrIcon::Folder,
            icon_tex: None,
        }).collect();
        tabs[2].closing = Some(std::time::Instant::now());
        let geom = |x, w, visible| TabGeom {
            tab: Slot::new(x, 4.0, w, 26.0),
            advance: w,
            label: Slot::default(),
            close: Slot::default(),
            tag: None,
            icon: None,
            visible,
            opacity: 1.0,
        };
        // Final animated slots in a moved pane, with an ancestor clipping both
        // edges. These exact rectangles also protect tabs from native caption
        // dragging and give them priority over the root split zones.
        let geoms = vec![
            geom(20.0, 90.0, true),
            geom(10.0, 70.0, false),
            geom(60.0, 60.0, true),
            geom(160.0, 40.0, true),
            geom(120.0, 80.0, true),
        ];
        let bounds = Bounds::new(point(px(400.0), px(120.0)), size(px(200.0), px(34.0)));
        let mask = Bounds::new(point(px(450.0), px(120.0)), size(px(100.0), px(34.0)));
        let targets = tab_hover_targets(&tabs, &geoms, bounds, mask, 1.);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[1].id, DragHoverId::Tab(TileId(1)));
        assert_eq!(targets[1].bounds, Bounds::new(point(px(450.0), px(124.0)), size(px(60.0), px(26.0))));
        assert_eq!(targets[0].id, DragHoverId::Tab(TileId(5)));
        assert_eq!(targets[0].bounds, Bounds::new(point(px(520.0), px(124.0)), size(px(30.0), px(26.0))));
        assert!(matches!(targets[0].command, DragHoverCommand::Process(Action::FocusTab(TileId(5)))));
        assert!(targets.iter().all(|target| target.drop_command.is_none()));
    }

    #[test]
    fn end_of_overflow_page_is_not_end_of_all_tabs() {
        use crate::ui::tab_shape::{OVERLAP, WIDTH};
        let page = TabDropGeometry {count: 10, slots: vec![
            (2, Slot::new(0.,0.,WIDTH,30.)), (3, Slot::new(WIDTH - OVERLAP,0.,WIDTH,30.))]};
        assert_eq!(page.boundary_at(89.),2);
        assert_eq!(page.boundary_at(100.),3);
        assert_eq!(page.boundary_at(180.),3);
        assert_eq!(page.boundary_at(264.),3);
        assert_eq!(page.boundary_at(265.),4);
        assert_eq!(page.boundary_at(350.),4);
    }

    #[test]
    fn drop_boundaries_use_compressed_slots_and_preserve_hidden_tab_indices() {
        // A narrow pane paints only children 0 and 3, each compressed to 60 px.
        // Reordering must return tree indices, rather than natural-width slots
        // or indices in the visible subset.
        let geometry = TabDropGeometry {
            count: 4,
            slots: vec![
                (0, Slot::new(8.0, 0.0, 60.0, 26.0)),
                (3, Slot::new(74.0, 0.0, 60.0, 26.0)),
            ],
        };
        assert_eq!(geometry.boundary_at(20.0), 0);
        assert_eq!(geometry.boundary_at(80.0), 3);
        assert_eq!(geometry.boundary_at(120.0), 4);
    }
}
