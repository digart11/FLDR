//! Neutral window controls and a native caption area behind the top row.
//! This layer floats over the shell and never changes the workspace's insets.

use crate::app::App;
use crate::ui::glass::control_colors;
#[cfg(not(windows))]
use crate::ui::icons::{icon, FldrIcon};
use crate::ui::motion::MotionFeedbackExt as _;
use gpui::prelude::*;
use gpui::ColorExt as _;
use gpui::{
    div, px, AnyElement, Bounds, Context, Hsla, MouseButton, Pixels, Window, WindowControlArea,
};
use gpui_component::{h_flex, tooltip::Tooltip, ActiveTheme, InteractiveElementExt};

const CONTROL_SIZE: f32 = 28.0;
const GAP: f32 = super::chrome_geometry::CONTROL_GAP;
const WIDTH: f32 = super::chrome_geometry::CONTROL_WIDTH;
pub(crate) const HEIGHT: f32 = super::chrome_geometry::CONTROL_HEIGHT;
const INSET: f32 = super::chrome_geometry::CONTROL_INSET;

pub(crate) fn tab_outline_color(mut foreground: Hsla) -> Hsla {
    foreground.alpha = 0.29;
    foreground
}

/// Pane painting is clipped to the rounded workspace card. Continue through
/// the outer padding only on sides where the strip meets the window.
pub(crate) fn tab_outline_margins(
    inset: Pixels, height: Pixels, left: bool, right: bool, foreground: Hsla,
) -> impl IntoElement {
    let color = tab_outline_color(foreground);
    gpui::canvas(|_, _, _| {}, move |bounds, _, window, _| {
        let size = gpui::size(inset, bounds.size.height);
        if left {
            paint_tab_outline(window, Bounds::new(bounds.origin, size), None, color);
        }
        if right {
            let origin = gpui::point(bounds.right() - inset, bounds.top());
            paint_tab_outline(window, Bounds::new(origin, size), None, color);
        }
    }).absolute().top_0().left_0().w_full().h(height)
}

fn tab_outline_width(window: &Window) -> f32 {
    1.5 * f32::from(window.rem_size()) / crate::ui::BASE_PX
}

fn inactive_outline_color(active: Hsla) -> Hsla {
    active.opacity(0.25)
}

fn contrast_ink(color: Hsla) -> Hsla {
    // Dark glass themes already have a light stroke. Reverse the pair when
    // a light theme supplies a dark foreground.
    let tone = if color.lightness >= 0.5 { gpui::black() } else { gpui::white() };
    tone.opacity(color.alpha * 0.6)
}

// Follow the outward normal so the second line stays beside the steep
// shoulders too. Inactive contours can run in either direction after clipping.
fn parallel_point(
    before: super::tab_shape::Point,
    p: super::tab_shape::Point,
    after: super::tab_shape::Point,
    distance: f32,
) -> super::tab_shape::Point {
    let (dx, dy) = (after.0 - before.0, after.1 - before.1);
    let length = (dx * dx + dy * dy).sqrt();
    if length < 0.0001 {
        return (p.0, p.1 - distance);
    }
    let shift = distance.copysign(dx) / length;
    (p.0 + dy * shift, p.1 - dx * shift)
}

fn paint_tab_edges(
    window: &mut Window,
    contours: impl Iterator<Item = impl Iterator<Item = super::tab_shape::Point>>,
    color: Hsla,
) {
    let width = tab_outline_width(window);
    let hairline = 1.0 / window.scale_factor();
    let distance = (width + hairline) * 0.5;
    let mut edge = gpui::PathBuilder::stroke(px(width));
    let mut contrast = gpui::PathBuilder::stroke(px(hairline));
    let at = |(x, y)| gpui::point(px(x), px(y));
    for path in contours {
        let mut points = path.peekable();
        let mut previous = None;
        while let Some(p) = points.next() {
            let q = parallel_point(previous.unwrap_or(p), p, points.peek().copied().unwrap_or(p), distance);
            if previous.is_none() {
                edge.move_to(at(p));
                contrast.move_to(at(q));
            } else {
                edge.line_to(at(p));
                contrast.line_to(at(q));
            }
            previous = Some(p);
        }
    }
    if let Ok(path) = contrast.build() {
        window.paint_path(path, contrast_ink(color));
    }
    if let Ok(path) = edge.build() {
        window.paint_path(path, color);
    }
}

pub(crate) fn paint_inactive_tab_outlines<'a>(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    paths: impl Iterator<Item = &'a super::tab_shape::OpenContour>,
    active_color: Hsla,
) {
    let mut paths = paths.peekable();
    if paths.peek().is_none() { return; }
    let (left, top) = (f32::from(bounds.left()), f32::from(bounds.top()));
    let contours = paths.map(|path| path.iter().map(move |&(x, y)| (x + left, y + top)));
    paint_tab_edges(window, contours, inactive_outline_color(active_color));
}

/// The strip and the reserved caption area meet at a physical pixel boundary.
/// Use the same open strokes and pixel alignment on both sides of that boundary.
pub(crate) fn paint_tab_outline(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    active: Option<&[super::tab_shape::Point]>,
    color: Hsla,
) {
    let points = super::tab_shape::outline(
        bounds.left().into(), bounds.top().into(), bounds.right().into(),
        bounds.bottom().into(), active, tab_outline_width(window) * 0.5,
    );
    paint_tab_edges(window, std::iter::once(points.into_iter()), color);
}

pub(crate) fn controls_top(row_height: Pixels, workspace_inset: Pixels, zoom: f32) -> Pixels {
    px(super::chrome_geometry::caption_top(row_height.into(), workspace_inset.into(), zoom))
}

/// Only chrome that actually reaches the floating corner gives up horizontal
/// space. Other split panes keep their entire tab strip.
#[cfg(test)]
pub(crate) fn unobstructed_width(
    bounds: Bounds<Pixels>,
    viewport_width: Pixels,
    controls_top: Pixels,
    zoom: f32,
) -> Pixels {
    px(super::chrome_geometry::available_width(bounds.left().into(), bounds.top().into(),
        bounds.size.width.into(), bounds.size.height.into(), viewport_width.into(),
        controls_top.into(), zoom, 1.))
}

/// Measures the real div-based tab strip after its window-space bounds are
/// known, as GPUI's virtual lists do. This avoids reserving space in every pane
/// or estimating a split's position from last frame's cached bounds.
pub(crate) struct CornerTabStrip {
    strip: AnyElement,
    height: f32,
    workspace_inset: Pixels,
    surface: Hsla,
    outline: Hsla,
}

impl CornerTabStrip {
    pub(crate) fn new(strip: AnyElement, height: Pixels, workspace_inset: Pixels, surface: Hsla, outline: Hsla) -> Self {
        Self {
            strip,
            height: f32::from(height),
            workspace_inset,
            surface,
            outline,
        }
    }
}

impl IntoElement for CornerTabStrip {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl gpui::Element for CornerTabStrip {
    type RequestLayoutState = ();
    type PrepaintState = Bounds<Pixels>;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, ()) {
        let mut style = gpui::Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = px(self.height * f32::from(window.rem_size()) / crate::ui::BASE_PX).into();
        style.flex_shrink = 0.0;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        mut bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Bounds<Pixels> {
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        // Re-evaluate against the current frame, not a retained pane's old zoom.
        let top = controls_top(bounds.size.height, self.workspace_inset, zoom);
        bounds.size.width = px(super::chrome_geometry::available_width(
            bounds.left().into(), bounds.top().into(), bounds.size.width.into(), bounds.size.height.into(),
            window.viewport_size().width.into(), top.into(), zoom, window.scale_factor()));
        self.strip.layout_as_root(
            gpui::size(
                gpui::AvailableSpace::Definite(bounds.size.width),
                gpui::AvailableSpace::Definite(bounds.size.height),
            ),
            window,
            cx,
        );
        window.with_content_mask(
            Some(gpui::ContentMask {
                bounds,
                ..Default::default()
            }),
            |window| {
                self.strip.prepaint_at(bounds.origin, window, cx);
            },
        );
        bounds
    }

    fn paint(
        &mut self,
        _id: Option<&gpui::GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        full_bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        bounds: &mut Bounds<Pixels>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        // Layout/hit-testing still reserve the exact same corner. Only paint its
        // formerly bare tail, using the same material as the tab strip beside it.
        if full_bounds.right() > bounds.right() {
            let tail = Bounds { origin: gpui::point(bounds.right(), full_bounds.top()),
                size: gpui::size(full_bounds.right() - bounds.right(), full_bounds.size.height) };
            let radius = 12. * f32::from(window.rem_size()) / crate::ui::BASE_PX;
            crate::ui::surface::paint_rounded_corners(window, tail, gpui::Corners {
                top_left: px(0.), top_right: px(radius), bottom_left: px(0.), bottom_right: px(0.),
            }, self.surface);
            paint_tab_outline(window, tail, None, self.outline);
        }

        window.with_content_mask(
            Some(gpui::ContentMask {
                bounds: *bounds,
                ..Default::default()
            }),
            |window| {
                self.strip.paint(window, cx);
            },
        );
    }
}

#[derive(Clone, Copy)]
enum Control {
    Minimize,
    Maximize,
    Close,
}

/// A real caption hitbox, separate from tabs and window buttons. Windows handles
/// dragging, double-click maximize/restore and the caption menu natively.
pub(crate) fn drag_region(height: Pixels) -> impl IntoElement {
    let hint = rust_i18n::t!("window_drag_hint").to_string();
    div()
        .id("window-drag-region")
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(height)
        .window_control_area(WindowControlArea::Drag)
        .when(!cfg!(windows), |s| {
            s.on_double_click(|_, window, _| window.titlebar_double_click())
                .on_mouse_move(|ev, window, _| {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        window.start_window_move();
                    }
                })
        })
        .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
}

pub(crate) fn corner_titlebar(
    top: Pixels,
    window: &mut Window,
    cx: &mut Context<App>,
) -> AnyElement {
    let colors = control_colors(cx.theme(), false);
    let foreground = colors.foreground;
    let hover = colors.hover;
    let maximized = window.is_maximized();

    h_flex()
        .id("titlebar")
        .absolute()
        .top(top)
        .right(crate::ui::rem_px(INSET))
        .w(crate::ui::rem_px(WIDTH))
        .h(crate::ui::rem_px(HEIGHT))
        .gap(crate::ui::rem_px(GAP))
        .items_center()
        .child(control(Control::Minimize, maximized, foreground, hover))
        .child(control(Control::Maximize, maximized, foreground, hover))
        .child(control(Control::Close, maximized, foreground, hover))
        .into_any_element()
}

fn control(action: Control, maximized: bool, foreground: Hsla, hover: Hsla) -> impl IntoElement {
    let (id, area, label) = match action {
        Control::Minimize => ("wc-min", WindowControlArea::Min, "window_minimize"),
        Control::Maximize => (
            "wc-max",
            WindowControlArea::Max,
            if maximized {
                "window_restore"
            } else {
                "window_maximize"
            },
        ),
        Control::Close => ("wc-close", WindowControlArea::Close, "window_close"),
    };
    let label = rust_i18n::t!(label).to_string();
    // Caption glyphs use the Windows icon font rather than heavier toolbar SVGs.
    #[cfg(windows)]
    let symbol = div()
        .size(crate::ui::rem_px(10.0))
        .flex_none()
        .font_family("Segoe MDL2 Assets")
        .text_size(crate::ui::rem_px(10.0))
        .line_height(crate::ui::rem_px(10.0))
        .child(match action {
            Control::Minimize => "\u{E921}",
            Control::Maximize if maximized => "\u{E923}",
            Control::Maximize => "\u{E922}",
            Control::Close => "\u{E8BB}",
        })
        .into_any_element();
    #[cfg(not(windows))]
    let symbol = icon(
        match action {
            Control::Minimize => FldrIcon::Minus,
            Control::Maximize if maximized => FldrIcon::Copy,
            Control::Maximize => FldrIcon::Square,
            Control::Close => FldrIcon::X,
        },
        10.0,
        foreground.opacity(0.72),
    );
    div()
        .id(id)
        .size(crate::ui::rem_px(CONTROL_SIZE))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(crate::ui::rem_px(8.0))
        .block_mouse_except_scroll()
        .bg(hover.opacity(0.0))
        .text_color(foreground.opacity(0.72))
        .motion_feedback()
        .hover(move |s| s.bg(hover).text_color(foreground))
        // Windows owns these non-client controls, including maximize's Snap UI.
        .when(cfg!(windows), |s| s.window_control_area(area))
        .when(!cfg!(windows), |s| {
            s.on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                match action {
                    Control::Minimize => window.minimize_window(),
                    Control::Maximize => window.zoom_window(),
                    Control::Close => window.remove_window(),
                }
            })
        })
        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
        .child(symbol)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};

    #[test]
    fn inactive_tab_ink_keeps_the_active_tone_at_quarter_opacity() {
        for foreground in [gpui::black(), gpui::white(), gpui::hsla(0.4, 0.7, 0.6, 0.85)] {
            let active = tab_outline_color(foreground);
            let mut expected = active;
            expected.alpha *= 0.25;
            assert_eq!(inactive_outline_color(active), expected);
            assert_eq!(active.alpha, 0.29);
        }
    }

    #[test]
    fn tab_outline_contrast_tracks_crest_shoulders_and_separator() {
        use crate::ui::tab_shape::{outline, polygon, RADIUS, WIDTH};
        for zoom in [0.75, 1., 1.25, 1.5, 2.] {
            let shape = polygon(8. * zoom, 4. * zoom, WIDTH * zoom, 36. * zoom, RADIUS * zoom);
            let edge = outline(0., 0., 600. * zoom, 40. * zoom, Some(&shape), 0.75 * zoom);
            for scale in [1., 1.25, 1.5, 2.] {
                let distance = (1.5 * zoom + 1. / scale) * 0.5;
                for (i, &p) in edge.iter().enumerate() {
                    let a = edge[i.saturating_sub(1)];
                    let b = edge.get(i + 1).copied().unwrap_or(p);
                    let q = parallel_point(a, p, b, distance);
                    let dx = q.0 - p.0;
                    let dy = q.1 - p.1;
                    assert!((dx.hypot(dy) - distance).abs() < 0.0001);
                    assert!(dy <= 0.);
                    if i == 0 || i + 1 == edge.len() {
                        assert_eq!(q, (p.0, p.1 - distance));
                    } else {
                        assert_eq!(q, parallel_point(b, p, a, distance));
                    }
                }
            }
        }
        for fg in [gpui::white(), gpui::black()] {
            let light = tab_outline_color(fg);
            let second = contrast_ink(light);
            assert!((second.lightness - light.lightness).abs() > 0.9);
            assert!(second.alpha > 0.1 && second.alpha < 0.2);
            assert_eq!(contrast_ink(inactive_outline_color(light)).alpha, second.alpha * 0.25);
        }
    }

    #[test]
    fn corner_reserves_space_only_in_the_overlapping_top_pane() {
        let viewport_width = px(1280.0);
        let left = Bounds::new(point(px(300.0), px(10.0)), size(px(320.0), px(46.0)));
        let right = Bounds::new(point(px(958.0), px(10.0)), size(px(312.0), px(46.0)));
        let below = Bounds::new(point(px(958.0), px(340.0)), size(px(312.0), px(46.0)));
        let top = controls_top(px(34.0), px(6.0), 1.0);
        assert_eq!(
            unobstructed_width(left, viewport_width, top, 1.0),
            left.size.width
        );
        assert_eq!(
            unobstructed_width(right, viewport_width, top, 1.0),
            px(210.0)
        );
        assert_eq!(
            unobstructed_width(below, viewport_width, top, 1.0),
            below.size.width
        );
    }

    #[test]
    fn controls_scale_and_narrow_tabs_never_have_negative_width() {
        let top = controls_top(px(68.0), px(6.0), 2.0);
        assert_eq!(top, px(10.0));
        let right = Bounds::new(point(px(958.0), px(6.0)), size(px(312.0), px(68.0)));
        assert_eq!(unobstructed_width(right, px(1280.0), top, 2.0), px(98.0));
        let narrow = Bounds::new(point(px(1250.0), px(6.0)), size(px(20.0), px(68.0)));
        assert_eq!(unobstructed_width(narrow, px(1280.0), top, 2.0), px(0.0));
    }
}
