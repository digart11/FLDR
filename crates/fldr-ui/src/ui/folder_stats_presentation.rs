//! Shared, allocation-free scale selection. Only format numbers on a row cache miss.
use fldr_model::folder_stats::SizeCell;

pub(crate) fn bytes(cell: SizeCell) -> Option<u64> {
    match cell {
        SizeCell::Exact(n) | SizeCell::Cached(n) | SizeCell::Previous(n) => Some(n),
        // An incomplete tree with no readable bytes is not evidence of an empty folder.
        SizeCell::Partial(n) if n != 0 => Some(n),
        _ => None,
    }
}

pub(crate) fn parts(n: u64) -> (String, &'static str) {
    const UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    if n < 1024 {
        return (n.to_string(), UNITS[0]);
    }
    let power = ((63 - n.leading_zeros()) / 10) as usize;
    let divisor = 1_u64 << (power * 10);
    (format!("{:.1}", n as f64 / divisor as f64), UNITS[power])
}

pub fn text(cell: SizeCell) -> String {
    let Some(n) = bytes(cell) else { return String::new() };
    let (mut number, unit) = parts(n);
    number.push(' ');
    number.push_str(unit);
    number
}

/// Auxiliary count columns retain their independent state presentation.
pub(crate) fn subdued(cell: SizeCell) -> bool {
    matches!(cell, SizeCell::Cached(_) | SizeCell::Partial(_) | SizeCell::Previous(_))
}

pub(crate) fn count(cell: SizeCell) -> String {
    match cell {
        SizeCell::Exact(n) | SizeCell::Cached(n) | SizeCell::Partial(n) | SizeCell::Previous(n) => n.to_string(),
        SizeCell::Calculating => "…".into(),
        SizeCell::Failed => "!".into(),
        SizeCell::Cancelled => "×".into(),
        SizeCell::Unknown | SizeCell::Stale => "—".into(),
    }
}

#[cfg(test)]
#[test]
fn size_cells_hide_status_symbols_and_preserve_decimal_places() {
    use SizeCell::*;
    for (bytes, expected) in [
        (0, "0 B"), (1, "1 B"), (1023, "1023 B"), (1024, "1.0 KB"),
        (62 << 10, "62.0 KB"), (2 << 20, "2.0 MB"), (1 << 40, "1.0 TB"),
        (1 << 50, "1.0 PB"), (u64::MAX, "16.0 EB"),
    ] {
        assert_eq!(text(Exact(bytes)), expected);
    }
    for cell in [Exact(5120), Cached(5120), Partial(5120), Previous(5120)] {
        assert_eq!(text(cell), "5.0 KB");
        assert_eq!(count(cell), "5120");
    }
    for cell in [Unknown, Calculating, Failed, Cancelled, Stale, Partial(0)] {
        assert_eq!(text(cell), "");
    }
}
