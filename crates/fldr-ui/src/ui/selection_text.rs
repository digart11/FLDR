//! Selected file labels can sit on a thin tint or a solid accent. Resolve their
//! contrast against the painted layers once per pane, outside the row loops.
use crate::app::App;
use fldr_model::layout_tree::TileId;
use gpui::{hsla_to_rgba, ColorExt as _, Hsla, Rgba};
use gpui_component::Theme;

impl App {
    pub(crate) fn pane_focus_tint(&self, pane: TileId, accent: Hsla) -> Option<Hsla> {
        let settings = &self.state.settings;
        (settings.active_pane_highlight
            && self.state.focused_tile == pane
            && self.state.pane_tree.visible_panes().len() > 1)
            .then(|| {
                accent.opacity(settings.active_pane_highlight_strength.clamp(1.0, 10.0) * 0.015)
            })
    }

    pub(crate) fn selection_surface(&self, pane: TileId, theme: &Theme) -> SelectionSurface {
        let surface = SelectionSurface::new(theme);
        self.pane_focus_tint(pane, theme.accent)
            .map_or(surface, |tint| surface.overlay(tint))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SelectionSurface {
    background: Rgba,
    foreground: Hsla,
}

impl SelectionSurface {
    fn new(theme: &Theme) -> Self {
        // The OS doesn't expose the wallpaper under Glass. Use the theme's
        // canvas RGB as the backing, then composite the actual pane layers.
        Self {
            background: composite(hsla_to_rgba(theme.background), theme.colors.list),
            foreground: theme.foreground,
        }
    }

    pub(crate) fn overlay(mut self, color: Hsla) -> Self {
        self.background = composite(self.background, color);
        self
    }

    pub(crate) fn foreground(self, fill: Hsla, preferred: Hsla) -> Hsla {
        let row = composite(self.background, fill);
        let background = luminance(row);
        let readable = |ink| contrast(background, luminance(composite(row, ink))) >= 4.5;
        if readable(preferred) {
            return preferred;
        }
        let mut text = self.foreground;
        text.alpha = 1.0;
        if readable(text) {
            text
        } else if contrast(background, 0.0) > contrast(background, 1.0) {
            gpui::black()
        } else {
            gpui::white()
        }
    }
}

fn composite(base: Rgba, layer: Hsla) -> Rgba {
    let color = hsla_to_rgba(layer);
    let mix = |under: f32, over: f32| under + (over - under) * color.alpha;
    Rgba::new(
        mix(base.red, color.red),
        mix(base.green, color.green),
        mix(base.blue, color.blue),
        1.0,
    )
}

fn luminance(color: Rgba) -> f32 {
    let linear = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.red) + 0.7152 * linear(color.green) + 0.0722 * linear(color.blue)
}

fn contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{black, white, ColorExt as _};
    use gpui_component::ThemeSet;
    use std::rc::Rc;

    #[test]
    fn selected_names_and_columns_keep_contrast_on_all_presets() {
        let themes: ThemeSet =
            serde_json::from_str(include_str!("../../assets/themes/fldr-themes.json")).unwrap();
        for config in themes.themes {
            let config = Rc::new(config);
            let mut theme = Theme::default();
            theme.apply_config(&config);
            let surface = SelectionSurface::new(&theme);
            let mut fill = theme.accent;
            fill.alpha = fldr_model::settings::Workspace::default().file_selection_opacity;
            let text = surface.foreground(fill, theme.accent_foreground);
            if matches!(
                config.name.as_ref(),
                "Evergreen Bloom Glass" | "Violet Veil Glass" | "Porcelain Glow Glass"
            ) {
                assert_eq!(text, theme.foreground, "{}", config.name);
            }

            for (mut fill, preferred) in [
                (theme.accent, theme.accent_foreground),
                (theme.muted_foreground, theme.foreground),
                (black(), black()),
                (white(), white()),
            ] {
                for alpha in [0.10, 0.12, 0.30, 0.70, 1.0] {
                    fill.alpha = alpha;
                    for surface in [surface, surface.overlay(theme.foreground.opacity(0.14))] {
                        let row = composite(surface.background, fill);
                        let text = surface.foreground(fill, preferred);
                        let ratio = contrast(luminance(row), luminance(composite(row, text)));
                        assert!(ratio >= 4.5, "{} @ {alpha}: {ratio}", config.name);
                    }
                }
            }
        }
    }

    #[test]
    fn contrast_accounts_for_pane_stripe_and_text_alpha() {
        let mut theme = Theme::default();
        theme.background = black();
        theme.colors.list = white().opacity(0.20);
        theme.foreground = white();
        let surface = SelectionSurface::new(&theme);
        let fill = white().opacity(0.27);
        // The unstriped row is 41.6% gray. The stripe takes it over 49%.
        assert_eq!(surface.foreground(fill, black()), white());
        let striped = surface.overlay(white().opacity(0.14));
        assert_eq!(striped.foreground(fill, black()), black());
        assert_eq!(surface.foreground(black(), white().opacity(0.05)), white());
        let readable = white().opacity(0.85);
        assert_eq!(surface.foreground(black(), readable), readable);
    }
}
