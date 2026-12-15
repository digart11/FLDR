//! One Size cell policy for the existing virtualized and fallback Details paths.
use atlas_model::folder_stats::SizeCell;
pub(crate) fn text(cell: SizeCell) -> String {
    match cell {
        SizeCell::Exact(bytes) | SizeCell::Cached(bytes) | SizeCell::Partial(bytes) | SizeCell::Previous(bytes) =>
            atlas_core::util::display::format_size(bytes),
        SizeCell::Calculating => "\u{2026}".into(),
        SizeCell::Failed => "!".into(),
        SizeCell::Cancelled => "×".into(),
        SizeCell::Unknown | SizeCell::Stale => {
            "\u{2014}".into()
        }
    }
}

/// Cached snapshots remain readable but are visually quieter than fresh results.
pub(crate) fn subdued(cell: SizeCell) -> bool {
    matches!(cell, SizeCell::Cached(_) | SizeCell::Partial(_) | SizeCell::Previous(_))
}

/// Counts share the size state policy, without a byte unit.
pub(crate) fn count(cell: SizeCell) -> String {
    match cell {
        SizeCell::Exact(n) | SizeCell::Cached(n) | SizeCell::Partial(n) | SizeCell::Previous(n) => n.to_string(),
        other => text(other),
    }
}

#[cfg(test)]
#[test]
fn numbers_have_no_status_prefix() {
    for cell in [SizeCell::Cached(42), SizeCell::Partial(42)] {
        assert_eq!(text(cell), "42 B");
        assert_eq!(count(cell), "42");
        assert!(subdued(cell));
    }
}
