mod geometry;
pub(crate) use geometry::placement;

pub(crate) fn clearance(width: f32, window: &gpui::Window, focused: bool) -> gpui::Rems {
    let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
    crate::ui::rem_px(placement(width / zoom, focused).bottom + 38.)
}
