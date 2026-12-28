//! Popup selection is discrete; its Grid-only slider never changes view mode.
use fldr_model::settings::ViewMode;

pub(crate) const MODES: [ViewMode; 5] = [
    ViewMode::Details,
    ViewMode::Grid,
    ViewMode::List,
    ViewMode::Miller,
    ViewMode::Tree,
];

pub(crate) const PORTABLE_MODES: [ViewMode; 3] = [ViewMode::Details, ViewMode::Grid, ViewMode::List];

pub(crate) fn grid_thumbnail_size(value: f32) -> f32 {
    64. + (value.round().clamp(3., 23.) - 3.) * 16.
}

pub(crate) fn keyboard_mode(current: &ViewMode, key: &str) -> Option<ViewMode> {
    keyboard_mode_in(&MODES, current, key)
}

pub(crate) fn keyboard_mode_in(modes: &[ViewMode], current: &ViewMode, key: &str) -> Option<ViewMode> {
    let index = modes.iter().position(|m| m == current)?;
    let index = match key {
        "up" => index.saturating_sub(1),
        "down" => (index + 1).min(modes.len() - 1),
        "home" => 0,
        "end" => modes.len() - 1,
        _ => return None,
    };
    Some(modes[index].clone())
}

#[test]
fn portable_popup_navigation_stays_within_supported_modes() {
    use ViewMode::*;
    let select = |mode, key| keyboard_mode_in(&PORTABLE_MODES, &mode, key);
    assert_eq!(select(Details, "down"), Some(Grid));
    assert_eq!(select(Grid, "down"), Some(List));
    assert_eq!(select(List, "down"), Some(List));
    assert_eq!(select(Details, "end"), Some(List));
    assert_eq!(select(List, "home"), Some(Details));
    assert_eq!(select(Miller, "up"), None);
    assert_eq!(select(Tree, "down"), None);
    assert_eq!(keyboard_mode(&Details, "end"), Some(Tree));
}
