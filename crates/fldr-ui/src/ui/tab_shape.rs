//! The same sampled cubic contour drives GPUI fills, the open stroke and hits.
pub(crate) type Point = (f32, f32);
pub(crate) const WIDTH: f32 = 190.;
pub(crate) const RADIUS: f32 = 9.;
// Both curved feet turn inward before the sides meet. Allow another two
// pixels so the sides overlap even where the inactive tab ends higher up.
pub(crate) const OVERLAP: f32 = 2. * RADIUS + 2.;

pub(crate) fn page_size(space: f32, zoom: f32) -> usize {
    (((space / zoom - OVERLAP) / (WIDTH - OVERLAP) + 0.00001).floor() as usize).max(1)
}

pub(crate) fn polygon(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Vec<Point> {
    if w <= 0. || h <= 0. {
        return vec![];
    }
    // Horizontal tangents at the toolbar and crest. Both joins have the
    // same gentle slope as the straight middle section, even during close.
    let r = radius.min(h * 0.29).min(w * 0.16);
    let run = (h - 2. * r) * 0.18;
    let run = run.min(w * 0.08);
    let tilt = run / (h - 2. * r);
    let end = 2. * r + run;
    let mut left = Vec::with_capacity(26);
    for i in 0..=12 {
        let t = i as f32 / 12.;
        let u = 1. - t;
        left.push((
            r * (3. * u * u * t * 0.56 + 3. * u * t * t * (1. - 0.48 * tilt) + t * t * t),
            r * (3. * u * t * t * 0.52 + t * t * t),
        ));
    }
    for i in (0..=12).rev() {
        let (dx, dy) = left[i];
        left.push((end - dx, h - dy));
    }
    let mut p = Vec::with_capacity(52);
    p.extend(left.iter().map(|&(dx, dy)| (x + dx, y + h - dy)));
    p.extend(left.iter().rev().map(|&(dx, dy)| (x + w - dx, y + h - dy)));
    p
}

pub(crate) fn contains(poly: &[Point], (x, y): Point) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut a = poly[poly.len() - 1];
    for &b in poly {
        if (a.1 > y) != (b.1 > y) && x < a.0 + (y - a.1) * (b.0 - a.0) / (b.1 - a.1) {
            inside = !inside;
        }
        a = b;
    }
    inside
}

// A horizontal band contains only straight boundaries. Split at crossings
// (including animated reorder), then assign each interval to its top coat.
// Stitch adjacent bands so the renderer sees no internal horizontal seams.
#[derive(Clone, Copy)]
struct Edge {
    x0: f32,
    x1: f32,
    layer: usize,
}
impl Edge {
    fn at(self, t: f32) -> f32 {
        self.x0 + (self.x1 - self.x0) * t
    }
}
#[derive(Default)]
struct Strip {
    left: Vec<Point>,
    right: Vec<Point>,
}

pub(crate) type OpenContour = std::collections::VecDeque<Point>;

pub(crate) struct Partition {
    pub bar: Vec<Vec<Point>>,
    pub tabs: Vec<Vec<Vec<Point>>>,
    contours: Vec<Vec<OpenContour>>,
}

impl Partition {
    pub(crate) fn inactive_contours(
        &self,
        active: Option<usize>,
    ) -> impl Iterator<Item = &OpenContour> {
        self.contours
            .iter()
            .enumerate()
            .filter(move |(layer, _)| Some(*layer) != active)
            .flat_map(|(_, paths)| paths)
    }
}

fn joint(p: &Point, q: Point) -> bool {
    (p.0 - q.0).abs() < 0.0005 && (p.1 - q.1).abs() < 0.0005
}

// The sweep runs from the crest down. Grow its two ends toward the feet.
// An occluded run starts a new path when it becomes visible again.
fn extend_contour(paths: &mut Vec<OpenContour>, from: Point, to: Point) {
    if joint(&from, to) {
        return;
    }
    for path in paths.iter_mut().rev() {
        if path.front().is_some_and(|p| joint(p, from)) {
            path.push_front(to);
            return;
        }
        if path.back().is_some_and(|p| joint(p, from)) {
            path.push_back(to);
            return;
        }
    }
    let mut path = OpenContour::with_capacity(64);
    path.extend([from, to]);
    paths.push(path);
}

pub(crate) fn partition(bar: Vec<Point>, layers: &[Vec<Point>]) -> Partition {
    let mut contours = vec![Vec::new(); layers.len()];
    if layers.iter().all(Vec::is_empty) {
        return Partition {
            bar: vec![bar],
            tabs: vec![vec![]; layers.len()],
            contours,
        };
    }
    let mut strips: Vec<Vec<Strip>> = (0..=layers.len()).map(|_| vec![]).collect();
    let mut ys = vec![bar[0].1, bar[2].1];
    for p in layers {
        ys.extend(p.iter().map(|p| p.1));
    }
    ys.sort_unstable_by(f32::total_cmp);
    ys.dedup();
    let mut edges = Vec::new();
    let mut cuts = Vec::new();
    let mut live = vec![false; layers.len() + 1];
    for pair in ys.windows(2) {
        let (lo, hi) = (pair[0], pair[1]);
        edges.clear();
        for (i, p) in layers.iter().enumerate() {
            for e in p.windows(2) {
                let (a, b) = (e[0], e[1]);
                if a.1.min(b.1) > lo || a.1.max(b.1) < hi {
                    continue;
                }
                let at = |y| a.0 + (b.0 - a.0) * ((y - a.1) / (b.1 - a.1));
                edges.push(Edge {
                    x0: at(lo),
                    x1: at(hi),
                    layer: i + 1,
                });
            }
        }
        for x in [bar[0].0, bar[2].0] {
            edges.push(Edge {
                x0: x,
                x1: x,
                layer: 0,
            });
        }
        cuts.clear();
        cuts.extend([0., 1.]);
        for (i, a) in edges.iter().enumerate() {
            for b in &edges[..i] {
                let (u, v) = (a.x0 - b.x0, a.x1 - b.x1);
                if u * v < 0. {
                    cuts.push(u / (u - v));
                }
            }
        }
        cuts.sort_unstable_by(f32::total_cmp);
        cuts.dedup();
        for band in cuts.windows(2) {
            let (s, t) = (band[0], band[1]);
            let mid = (s + t) * 0.5;
            edges.sort_unstable_by(|a, b| a.at(mid).total_cmp(&b.at(mid)));
            live.fill(false);
            let mut start = edges[0];
            let mut owner = None;
            for &edge in &edges {
                live[edge.layer] = !live[edge.layer];
                let next = if live[0] {
                    live.iter().rposition(|&v| v)
                } else {
                    None
                };
                if next == owner {
                    continue;
                }
                if let Some(i) = owner {
                    let y0 = lo + (hi - lo) * s;
                    let y1 = lo + (hi - lo) * t;
                    let a = (start.at(s), y0);
                    let b = (edge.at(s), y0);
                    let c = (start.at(t), y1);
                    let d = (edge.at(t), y1);
                    // Trace only the visible owner's original edges. A cut made
                    // by the viewport or a higher tab is not a second outline.
                    if i != 0 && (a.0 < b.0 || c.0 < d.0) {
                        let paths = &mut contours[i - 1];
                        let shape = &layers[i - 1];
                        if s == 0. && y0 == shape[shape.len() / 2].1 {
                            extend_contour(paths, a, b);
                        }
                        if start.layer == i {
                            extend_contour(paths, a, c);
                        }
                        if edge.layer == i {
                            extend_contour(paths, b, d);
                        }
                    }
                    let list = &mut strips[i];
                    let strip = if let Some(k) = list.iter().rposition(|r| {
                        r.left.last().is_some_and(|p| joint(p, a))
                            && r.right.last().is_some_and(|p| joint(p, b))
                    }) {
                        &mut list[k]
                    } else {
                        list.push(Strip {
                            left: vec![a],
                            right: vec![b],
                        });
                        list.last_mut().unwrap()
                    };
                    strip.left.push(c);
                    strip.right.push(d);
                }
                start = edge;
                owner = next;
            }
        }
    }
    let mut coats = strips.into_iter().map(|pieces| {
        pieces
            .into_iter()
            .map(|mut strip| {
                strip.left.extend(strip.right.into_iter().rev());
                strip.left
            })
            .collect()
    });
    Partition {
        bar: coats.next().unwrap(),
        tabs: coats.collect(),
        contours,
    }
}

pub(crate) fn outline(
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    active: Option<&[Point]>,
    half_width: f32,
) -> Vec<Point> {
    let baseline = bottom - half_width;
    let mut line = vec![(left, baseline)];
    if let Some(p) = active.filter(|p| !p.is_empty()) {
        let h = p[0].1 - p[p.len() / 2].1;
        // Match the stroke center to the silhouette, keeping its feet on the baseline.
        line.extend(
            p.iter()
                .map(|&(x, y)| (left + x, top + y - half_width * (1. - (p[0].1 - y) / h))),
        );
    }
    line.push((right, baseline));
    line
}
/// Active surfaces stay connected to navigation even while the pointer moves.
pub(crate) fn surface_hover(active: bool, amount: f32) -> f32 {
    if active || !amount.is_finite() {
        0.0
    } else {
        amount.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curved_outline_and_fixed_paging() {
        assert_eq!(WIDTH, 190.);
        for z in [0.8, 1., 1.25, 1.5, 2.] {
            assert_eq!(page_size(359. * z, z), 1);
            assert_eq!(page_size(360. * z, z), 2);
            assert_eq!(page_size(529. * z, z), 2);
            assert_eq!(page_size(530. * z, z), 3);
            let p = polygon(8., 4., WIDTH * z, 36. * z, RADIUS * z);
            let line = outline(0., 0., 600., 4. + 36. * z, Some(&p), 0.75 * z);
            assert_eq!(line[0].1, line[1].1);
            assert!(line[2..line.len() - 2].iter().all(|p| p.1 < line[0].1));
            for (a, b) in p.iter().zip(p.iter().rev()) {
                assert!((a.0 + b.0 - 16. - WIDTH * z).abs() < 0.001);
                assert_eq!(a.1, b.1);
            }
            assert!(!contains(&p, (8. + 2. * z, 4. + 30. * z)));
            assert!(contains(&p, (8. + 6. * z, 4. + 35.9 * z)));
        }
    }

    #[test]
    fn curved_tabs_overlap_above_the_feet_and_keep_their_crests_separate() {
        for zoom in [0.8, 1., 1.25, 1.5, 2.] {
            for (strip, height) in [(46., 38.), (40., 30.)] {
                let top = (strip - height) / 2.;
                for active_left in [true, false] {
                    let shape = |active: bool| {
                        let x = if active == active_left {
                            0.
                        } else {
                            WIDTH - OVERLAP
                        };
                        let h = if active { strip - top } else { height };
                        polygon(x * zoom, top * zoom, WIDTH * zoom, h * zoom, RADIUS * zoom)
                    };
                    let layers = [shape(false), shape(true)];
                    let middle = (WIDTH - OVERLAP * 0.5) * zoom;
                    let shared = (middle, (top + height - 8.) * zoom);
                    let gap = (middle, (top + 2.) * zoom);
                    for layer in &layers {
                        assert!(contains(layer, shared));
                        assert!(!contains(layer, gap));
                    }
                    let (w, h) = (360. * zoom, strip * zoom);
                    let bar = vec![(0., 0.), (w, 0.), (w, h), (0., h)];
                    let coats = partition(bar, &layers).tabs;
                    assert!(!coats[0].iter().any(|piece| contains(piece, shared)));
                    assert!(coats[1].iter().any(|piece| contains(piece, shared)));
                }
            }
        }
    }

    #[test]
    fn inactive_tab_outlines_only_trace_exposed_sides_and_crests() {
        for zoom in [0.8, 1., 1.25, 1.5, 2.] {
            for (strip, height) in [(46., 38.), (40., 30.)] {
                let top = (strip - height) / 2.;
                for active in 0..3 {
                    let mut order = [0, 1, 2];
                    order.sort_by_key(|&i| i == active);
                    let layers: Vec<_> = order
                        .iter()
                        .map(|&i| {
                            let h = if i == active { strip - top } else { height };
                            polygon(
                                i as f32 * (WIDTH - OVERLAP) * zoom,
                                top * zoom,
                                WIDTH * zoom,
                                h * zoom,
                                RADIUS * zoom,
                            )
                        })
                        .collect();
                    let (w, h) = (530. * zoom, strip * zoom);
                    let paint = partition(vec![(0., 0.), (w, 0.), (w, h), (0., h)], &layers);
                    let contours: Vec<_> = paint.inactive_contours(Some(2)).collect();
                    assert_eq!(contours.len(), 2);
                    let crossings = |y: f32| {
                        contours
                            .iter()
                            .map(|path| {
                                path.iter()
                                    .zip(path.iter().skip(1))
                                    .filter(|(a, b)| (a.1 > y) != (b.1 > y))
                                    .count()
                            })
                            .sum::<usize>()
                    };
                    // Both shoulders face the strip near each crest. Near
                    // the feet the two covered shoulders must disappear.
                    assert_eq!(crossings((top + 2.) * zoom), 4);
                    assert_eq!(crossings((top + height - 2.) * zoom), 2);
                    for path in contours {
                        assert!(path.iter().zip(path.iter().skip(1)).any(|(a, b)| (a.1
                            - top * zoom)
                            .abs()
                            < 0.001
                            && (b.0 - a.0).abs() > 100. * zoom));
                        assert!(path.iter().all(|p| p.1 < h));
                        assert!(path
                            .iter()
                            .zip(path.iter().skip(1))
                            .all(|(a, b)| a.1 != b.1 || (a.1 - top * zoom).abs() < 0.001));
                    }
                }
            }
        }
    }

    #[test]
    fn inactive_tab_outlines_omit_clips_hidden_tabs_and_duplicate_edges() {
        let bar = vec![(0., 0.), (100., 0.), (100., 40.), (0., 40.)];
        let clipped = polygon(-45., 4., WIDTH, 32., RADIUS);
        let paint = partition(bar.clone(), &[clipped, vec![]]);
        let paths: Vec<_> = paint.inactive_contours(None).collect();
        assert_eq!(paths.len(), 1);
        assert_eq!(
            paths[0].iter().copied().collect::<Vec<_>>(),
            vec![(0., 4.), (100., 4.)]
        );

        // During a reorder two silhouettes can coincide. The lower one
        // contributes no visible edge, even through a translucent top coat.
        let shape = polygon(0., 4., 100., 32., RADIUS);
        let paint = partition(bar, &[shape.clone(), shape]);
        assert_eq!(paint.inactive_contours(None).count(), 1);
        assert_eq!(paint.inactive_contours(Some(1)).count(), 0);
    }

    #[test]
    fn every_tab_position_has_one_material_coat_even_in_overlaps() {
        for zoom in [0.8, 1.0, 1.25, 2.0] {
            for (width, overlap) in [(12., 8.), (80., 8.), (WIDTH, OVERLAP)] {
                for active in 0..3 {
                    let mut order = vec![0, 1, 2];
                    order.sort_by_key(|i| *i == active);
                    let layers: Vec<_> = order
                        .iter()
                        .map(|i| {
                            polygon(
                                (10.0 + *i as f32 * (width - overlap)) * zoom,
                                4.0 * zoom,
                                width * zoom,
                                if *i == active { 36. * zoom } else { 31. * zoom },
                                RADIUS * zoom,
                            )
                        })
                        .collect();
                    let Partition { bar, tabs, .. } = partition(
                        vec![
                            (0., 0.),
                            (500. * zoom, 0.),
                            (500. * zoom, 40. * zoom),
                            (0., 40. * zoom),
                        ],
                        &layers,
                    );
                    for x in (1..499).step_by(3) {
                        for y in 1..39 {
                            let p = ((x as f32 + 0.173) * zoom, (y as f32 + 0.219) * zoom);
                            let coats = bar.iter().filter(|piece| contains(piece, p)).count()
                                + tabs
                                    .iter()
                                    .flatten()
                                    .filter(|piece| contains(piece, p))
                                    .count();
                            assert_eq!(
                                coats, 1,
                                "active={active}, width={width}, zoom={zoom}, p={p:?}"
                            );
                            for (i, pieces) in tabs.iter().enumerate() {
                                let expected =
                                    layers.iter().rposition(|shape| contains(shape, p)) == Some(i);
                                assert_eq!(pieces.iter().any(|piece| contains(piece, p)), expected);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn active_material_is_unchanged_by_hover_and_empty_strip_is_fully_painted() {
        for amount in [0., 0.5, 1., f32::NAN] {
            assert_eq!(surface_hover(true, amount), 0.);
        }
        assert_eq!(surface_hover(false, 0.5), 0.5);
        let bar = vec![(0., 0.), (100., 0.), (100., 40.), (0., 40.)];
        let Partition {
            bar: pieces, tabs, ..
        } = partition(bar.clone(), &[]);
        assert_eq!(pieces, [bar]);
        assert!(tabs.is_empty());
    }

    #[test]
    fn zero_width_closing_tabs_cannot_erase_or_recoat_the_strip() {
        let bar = vec![(0., 0.), (200., 0.), (200., 40.), (0., 40.)];
        let closing = polygon(50., 4., 0., 36., 5.);
        let Partition {
            bar: pieces, tabs, ..
        } = partition(bar.clone(), &[closing.clone()]);
        assert_eq!(pieces, [bar]);
        assert!(tabs[0].is_empty());
        let front = polygon(0., 4., 160., 36., 5.);
        assert!(!contains(&closing, (50., 10.)));
        assert!(contains(&front, (55., 10.)));
    }
}

pub(crate) fn active_child<T: Copy + PartialEq>(
    children: &[T],
    active: Option<T>,
    focused: T,
) -> Option<T> {
    if children.contains(&focused) {
        Some(focused)
    } else {
        active
            .filter(|id| children.contains(id))
            .or_else(|| children.first().copied())
    }
}
