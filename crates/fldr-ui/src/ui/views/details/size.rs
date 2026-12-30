//! Consistent metrics for the retained canvas and the ordinary GPUI rows.
use crate::ui::folder_stats_presentation::parts;
use gpui::{
    canvas, div, point, AbsoluteLength, App, Bounds, ColorExt as _, Div, Font, Hsla,
    Pixels, ShapedLine, SharedString, Styled, TextRun, Window, WindowTextSystem,
};
use gpui::prelude::*;
use std::sync::Arc;

/// Reuse the same small set of suffixes on all visible rows. The text ring
/// holds these by reference, never one large shaped suffix per file.
#[derive(Default)]
pub(crate) struct Units {
    lines: Vec<(&'static str, Arc<ShapedLine>)>,
    figures: Option<Font>,
}

impl Units {
    pub(crate) fn shape(
        &mut self, bytes: u64, font: &Font, size: Pixels, ts: &WindowTextSystem,
    ) -> (ShapedLine, Arc<ShapedLine>) {
        let (number, unit) = parts(bytes);
        let figures = self.figures.get_or_insert_with(|| {
            let mut font = font.clone();
            let features = Arc::make_mut(&mut font.features.0);
            features.retain(|(tag, _)| tag != "pnum" && tag != "tnum");
            features.push(("tnum".to_string(), 1));
            font
        });
        let shape = |text: SharedString, font: &Font, size: Pixels| {
            let run = TextRun {
                len: text.len(), font: font.clone(), color: gpui::transparent_black(),
                background_color: None, underline: None, strikethrough: None, letter_spacing: None,
            };
            ts.shape_line(text, size, &[run], None)
        };
        let digits = shape(number.into(), figures, size);
        let suffix = if let Some((_, line)) = self.lines.iter().find(|(name, _)| *name == unit) {
            line.clone()
        } else {
            let line = Arc::new(shape(SharedString::new_static(unit), font, size * 0.88));
            self.lines.push((unit, line.clone()));
            line
        };
        (digits, suffix)
    }
}

/// Position the decimal anchor from shaped advances. This also handles fonts
/// whose fallback digits are proportional or lack the tnum feature.
pub(crate) fn paint(
    number: &ShapedLine, unit: &ShapedLine, bounds: Bounds<Pixels>, color: Hsla,
    window: &mut Window, cx: &mut App,
) {
    let em = number.font_size;
    let unit_x = bounds.right() - em * 1.55;
    let end = unit_x - em * 0.38;
    let x = if let Some(i) = number.text.find('.') {
        end - em * 0.86 - number.x_for_index(i)
    } else {
        end - number.width()
    };
    // A cropped leading digit would make the displayed size incorrect.
    if x < bounds.left() || unit_x + unit.width() > bounds.right() {
        return;
    }
    let _ = number.paint_mono_truncated(
        point(x, bounds.top()), bounds.size.height, number.width(), number, color, window, cx,
    );
    let _ = unit.paint_mono_truncated(
        point(unit_x, bounds.top()), bounds.size.height, unit.width(), unit,
        color.opacity(0.75), window, cx,
    );
}

/// Used by network and portable rows and the inline-rename overlay.
pub(crate) fn size_column(bytes: Option<u64>, size: impl Into<AbsoluteLength>, color: Hsla) -> Div {
    let size = size.into();
    let cell = div().h_full().min_w_0().overflow_hidden();
    let Some(bytes) = bytes else { return cell };
    cell.child(canvas(
        move |_, window, _| Units::default().shape(
            bytes, &window.text_style().font(), size.to_pixels(window.rem_size()), window.text_system(),
        ),
        move |bounds, (number, unit), window, cx| {
            paint(&number, &unit, bounds, color, window, cx);
        },
    ).size_full())
}
