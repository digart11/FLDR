//! File text uses the saved logical pixel size. UI zoom is applied once,
//! then GPUI converts logical pixels to device pixels at raster time.
use crate::app::App;
use gpui::{px, Font, Pixels, Window};

pub(crate) fn content_px(size: f32) -> f32 {
    size.clamp(10.0, 24.0)
}

pub(crate) fn row_height(base: f32, size: f32) -> f32 {
    base.max((content_px(size) * 1.35 + 4.0).ceil())
}

// Match GPUI text_sm / text_xs at the 16 px rem baseline. Canvas labels
// have no CSS inheritance, so resolve these same roles explicitly there.
pub(crate) const UI_LABEL: f32 = 14.0;
pub(crate) const UI_SECONDARY: f32 = 12.0;
pub(crate) const UI_COMPACT: f32 = 11.0;

pub(crate) fn ui_px(logical: f32, zoom: f32) -> Pixels {
    px(logical * zoom)
}

impl App {
    pub(crate) fn file_typeface(&self, window: &Window) -> (Font, Pixels) {
        let settings = &self.state.settings;
        let mut font = window.text_style().font();
        font.family = settings.font_family.clone().into();
        let zoom = f32::from(window.rem_size()) / super::BASE_PX;
        (font, px(content_px(settings.font_size) * zoom))
    }

    // Keep the hierarchy of secondary text without shrinking small labels twice.
    pub(crate) fn file_text(&self, secondary: bool) -> gpui::Rems {
        let size = content_px(self.state.settings.font_size);
        super::rem_px(if secondary { (size - 2.).max(10.) } else { size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_grows_and_has_room_at_each_display_scale() {
        for scale in [1., 1.25, 1.5, 2.] {
            let mut previous = 0.;
            for size in [10., 12., 14., 16., 18., 20., 24.] {
                let em = content_px(size) * scale;
                assert!(em > previous);
                previous = em;
                for base in [24., 26., 32.] {
                    let height = row_height(base, size);
                    assert!(height >= base);
                    assert!(height * scale >= em * 1.35 + 4. * scale);
                }
            }
        }
        assert_eq!(row_height(24., 14.), 24.);
        assert_eq!(row_height(32., 20.), 32.);
    }
}
