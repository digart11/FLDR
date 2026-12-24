use crate::ui::icons::{icon, FldrIcon};
use gpui::{AnyElement, Hsla};

#[allow(dead_code)]
pub(crate) fn search_icon(color: Hsla) -> AnyElement {
    icon(FldrIcon::Search, 16.0, color)
}
