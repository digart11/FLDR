#![allow(dead_code)] // reason: retained API surface not exercised by every GPUI flow yet
use std::path::Path;

/// Present legacy preset identifiers with the current product name.
/// Stored IDs and bundled/custom palette contents remain unchanged.
pub fn theme_label(name: &str) -> String {
    name.to_owned()
}

pub fn format_exact_bytes(bytes: u128, separator: char) -> String {
    let digits = bytes.to_string();
    let mut result = String::with_capacity(digits.len() + digits.len() / 3 + 6);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 { result.push(separator); }
        result.push(ch);
    }
    result.push_str(" bytes");
    result
}

pub fn clipboard_path_text(paths: &[std::path::PathBuf]) -> String {
    if let Some(text) = fldr_model::file_presentation::copy_path(paths) { return text; }
    paths.iter().map(|path| {
        let text = path.to_string_lossy().replace('\0', "");
        if text.chars().any(char::is_whitespace) { format!("\"{}\"", text.replace('"', "\\\"")) }
        else { text }
    }).collect::<Vec<_>>().join("\r\n")
}
use std::time::SystemTime;

/// Consistent color for folder/directory icons across all views, as neutral RGB.
pub const FOLDER_ICON_COLOR: [u8; 3] = [200, 180, 80];

pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;

    for (unit, label) in [(TB, "TB"), (GB, "GB"), (MB, "MB"), (KB, "KB")] {
        if bytes >= unit {
            let value = format!("{:.1}", bytes as f64 / unit as f64);
            return format!("{} {label}", value.strip_suffix(".0").unwrap_or(&value));
        }
    }
    format!("{bytes} B")
}

/// A lower bound takes precedence over a cached estimate; byte values stay exact.
pub fn format_size_state(bytes: u64, complete: bool, cached: bool) -> String {
    let prefix = if complete && cached { "~" } else { "" };
    format!("{prefix}{}", format_size(bytes))
}

pub fn format_date(t: SystemTime) -> String {
    #[cfg(windows)]
    if let Some(text) = shell_date(t) {
        return text;
    }
    chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M").to_string()
}

/// Pass the original UTC instant to Shell. It applies the user's regional
/// settings and the offset for that date without opening a file or a COM store.
#[cfg(windows)]
#[allow(unsafe_code)]
fn shell_date(t: SystemTime) -> Option<String> {
    use std::time::{Duration, UNIX_EPOCH};
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::UI::Shell::{
        SHFormatDateTimeW, FDTF_NOAUTOREADINGORDER, FDTF_SHORTDATE, FDTF_SHORTTIME,
    };

    // FILETIME counts 100 ns ticks from 1601, including dates before 1970.
    let epoch = UNIX_EPOCH.checked_sub(Duration::from_secs(11_644_473_600))?;
    let ticks = u64::try_from(t.duration_since(epoch).ok()?.as_nanos() / 100).ok()?;
    let filetime = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut flags = FDTF_SHORTDATE | FDTF_SHORTTIME | FDTF_NOAUTOREADINGORDER;
    let mut buffer = [0u16; 256];
    // SAFETY: both inputs are live for the call and the binding supplies the
    // size of the writable UTF-16 slice. The returned count excludes the NUL.
    let len = unsafe { SHFormatDateTimeW(&filetime, Some(&mut flags), &mut buffer) };
    (len > 0).then(|| String::from_utf16_lossy(&buffer[..len as usize]))
}

#[cfg(all(test, windows))]
mod date_tests {
    use super::*;
    use std::fs::{File, FileTimes};

    #[test]
    fn modified_dates_match_windows_shell_properties() {
        let root = tempfile::tempdir().unwrap();
        // UTC instants on either side of midnight, both US DST changes, and
        // a historical date before the 2007 rule change. Use the host's zone.
        for (index, stamp) in [
            "2024-01-01T03:00:00Z", "2024-07-01T03:59:00Z",
            "2024-03-10T06:59:00Z", "2024-03-10T07:00:00Z",
            "2024-11-03T05:30:00Z", "2024-11-03T06:30:00Z",
            "2006-03-20T12:00:00Z",
        ].iter().enumerate() {
            let time = SystemTime::from(chrono::DateTime::parse_from_rfc3339(stamp).unwrap());
            let path = root.path().join(format!("{index}.txt"));
            File::create(&path).unwrap().set_times(FileTimes::new().set_modified(time)).unwrap();
            let actual = path.metadata().unwrap().modified().unwrap();
            let (_, _, shell) = fldr_win_space::metadata::named_properties(&path)
                .into_iter().find(|(key, _, _)| key == "System.DateModified").unwrap();
            let visible = |s: &str| s.replace(['\u{200e}', '\u{200f}'], "");
            assert_eq!(visible(&format_date(actual)), visible(&shell), "{stamp}");
            assert_eq!(actual, time);
        }
    }

    #[test]
    fn dates_before_unix_epoch_are_not_clamped() {
        let epoch = std::time::UNIX_EPOCH;
        let earlier = format_date(epoch - std::time::Duration::from_secs(86_400));
        assert!(!earlier.is_empty());
        assert_ne!(earlier, format_date(epoch));
    }
}

/// Check if a path is hidden (name starts with '.').
pub fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.'))
}

/// Extract a human-readable display name from a path.
pub fn display_name(path: &Path) -> String {
    if let Some(name) = crate::vault::live::display_name(path) { return name; }
    path.file_name().map_or_else(
        || {
            #[cfg(windows)]
            if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
                if let Some(label) = unc_share_label(prefix.kind()) {
                    return label;
                }
            }
            path.to_string_lossy().to_string()
        },
        |n| n.to_string_lossy().to_string(),
    )
}

/// A UNC root's useful name is its share (the distro for WSL). Keep the actual
/// path intact for navigation, history and file operations.
#[cfg(windows)]
pub fn unc_share_label(prefix: std::path::Prefix<'_>) -> Option<String> {
    match prefix {
        std::path::Prefix::UNC(_, share) | std::path::Prefix::VerbatimUNC(_, share) =>
            Some(share.to_string_lossy().into_owned()),
        _ => None,
    }
}

#[cfg(all(test, windows))]
mod path_label_tests {
    use super::*;

    #[test]
    fn network_roots_show_the_share_and_children_show_the_folder() {
        for root in [r"\\wsl.localhost\Arch\", r"\\wsl$\Arch", r"\\?\UNC\wsl.localhost\Arch\"] {
            assert_eq!(display_name(Path::new(root)), "Arch");
        }
        assert_eq!(display_name(Path::new(r"\\server\Projects\")), "Projects");
        assert_eq!(display_name(Path::new(r"\\wsl.localhost\Arch\home\me")), "me");
        assert_eq!(display_name(Path::new(r"C:\")), r"C:\");
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;
    #[test]
    fn file_sizes_have_at_most_one_decimal_without_trailing_zero() {
        let gb = 1024_u64.pow(3);
        for (bytes, expected) in [(0, "0 B"), (1023, "1023 B"), (1024, "1 KB"),
            (1536, "1.5 KB"), (4 * gb, "4 GB"), (129 * gb / 10, "12.9 GB"),
            (4 * 1024_u64.pow(4), "4 TB")] {
            assert_eq!(format_size(bytes), expected);
        }
        for bytes in [1024, 1024_u64.pow(2), gb, 1024_u64.pow(4), u64::MAX] {
            let text = format_size(bytes);
            let number = text.split(' ').next().unwrap();
            assert!(number.split_once('.').is_none_or(|(_, fraction)| fraction.len() == 1));
        }
    }
    #[test]
    fn incomplete_and_cached_markers_preserve_the_exact_byte_input() {
        let gb = 1024_u64.pow(3);
        assert_eq!(format_size_state(158 * gb / 10, false, false), "15.8 GB");
        assert_eq!(format_size_state(213 * gb / 10, true, true), "~21.3 GB");
        assert_eq!(format_size_state(4 * gb, false, true), "4 GB");
        assert_eq!(format_size_state(4 * gb, true, false), "4 GB");
        assert_eq!(format_exact_bytes(4 * gb as u128 + 123, ','), "4,294,967,419 bytes");
    }
}
