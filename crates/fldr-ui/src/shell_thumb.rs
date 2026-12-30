#![allow(unsafe_code)]
//! Fast thumbnail extraction via the Windows Shell thumbnail cache.
//!
//! Replaces the per-file ffmpeg subprocess approach with
//! `IShellItemImageFactory::GetImage`, which reads from (and writes into) the
//! same `thumbcache_*.db` that Explorer uses.  Second visits are instant; no
//! temp files; no spawned processes; Windows manages eviction.
//!
//! **Call only from `tokio::task::spawn_blocking`** — `GetImage` may block
//! while generating the thumbnail for the first visit.

use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName};

// SIIGBF flag constants (from Windows SDK ShObjIdl_core.h).
// Declare locally — named constants appeared later in windows-rs; avoids tracking
//           which exact crate release exports them.
const SIIGBF_THUMBNAILONLY: i32 = 0x0000_0008;
const SIIGBF_ICONONLY: i32 = 0x0000_0004;

thread_local! {
    /// COM is initialized once per blocking-pool thread.  Each tokio blocking
    /// thread is an independent STA, so all concurrent `GetImage` calls proceed
    /// in parallel without serialization.
    static COM_INITED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn ensure_com_init() {
    COM_INITED.with(|flag| {
        if !flag.get() {
            // S_FALSE (already initialized on this thread) is fine — we ignore it.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            flag.set(true);
        }
    });
}

/// Query the current user's aggregate bin state without enumerating its files.
pub(crate) fn recycle_bin_contains_items() -> Option<bool> {
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};
    ensure_com_init();
    let mut info = SHQUERYRBINFO { cbSize: size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info).ok()?; }
    Some(info.i64NumItems > 0)
}

/// Extract a thumbnail for `path` from the Windows Shell thumbnail cache.
///
/// Returns `(RGBA pixels, width, height)` where `width * height * 4 == pixels.len()`.
/// The longest edge is at most `max_edge` pixels (Windows scales down if needed).
///
/// Returns `None` when:
/// - The path is invalid / not found.
/// - No thumbnail provider is registered for this file type.
/// - `IShellItemImageFactory::GetImage` fails for any other reason.
///
/// The caller falls back to the file-type glyph on `None`, matching the
/// existing behavior for unknown formats.
pub fn shell_thumbnail(path: &Path, max_edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    if fldr_core::vault::live::is_private(path) { return None; }
    let (pixels, w, h) = shell_image(path, max_edge, SIIGBF_THUMBNAILONLY)?;
    Some(trim_black_bars(pixels, w, h, &path.display().to_string()))
}

/// Extract the best Shell image for a folder: thumbnail/custom icon when Windows
/// has one, otherwise the Shell icon.
pub fn shell_thumbnail_or_icon(path: &Path, max_edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    if fldr_core::vault::live::is_private(path) { return None; }
    if fldr_core::fs::preview::is_cloud_placeholder(path) { return None; }
    let (pixels, w, h) = shell_image_from_parsing_name(&path.to_string_lossy(), max_edge, 0)?;
    Some(clean_shell_image(pixels, w, h, &path.display().to_string()))
}

/// Extract the plain Shell *file-type icon* for `path` (never a thumbnail or a
/// folder content peek). Returned untrimmed so the bitmap stays square — cropping
/// to the visible bbox made folder icons render narrow.
pub fn shell_icon_only(path: &Path, max_edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    if fldr_core::fs::preview::is_cloud_placeholder(path) { return None; }
    shell_image_from_parsing_name(&path.to_string_lossy(), max_edge, SIIGBF_ICONONLY)
}

/// Shell icon at four crisp tiers (32/64/128/256). 32 is requested natively so the
/// hinted 32px icon is used; 64/128 are Lanczos-downscaled from the 256 jumbo icon
/// instead of letting the Shell upscale its 48px bitmap.
///
/// `compact` (per-file icons: exe/lnk/no-extension…) produces only 32 + 64 to keep
/// memory and CPU small when a directory has thousands of unique icons.
pub fn shell_icon_tiers(path: &Path, compact: bool) -> Vec<(Vec<u8>, usize, usize)> {
    let Some((full, fw, fh)) = shell_icon_only(path, 256) else { return Vec::new() };
    let Some(src) = image::RgbaImage::from_raw(fw as u32, fh as u32, full) else {
        return Vec::new();
    };
    let small = shell_icon_only(path, 32).unwrap_or_else(|| resize_tier(&src, 32));
    if compact {
        return vec![small, resize_tier(&src, 64)];
    }
    vec![
        small,
        resize_tier(&src, 64),
        resize_tier(&src, 128),
        (src.into_raw(), fw, fh),
    ]
}


/// Resolve Seafile's icon on the same worker as ordinary sidebar Shell icons.
pub(crate) fn seafile_sidebar_icon(folder: &Path, edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY};

    for directory in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(icon) = std::env::var_os(directory).and_then(|root| {
            seafile_client_icon(&PathBuf::from(root).join("Seafile").join("seafile-applet.exe"), edge)
        }) {
            return Some(icon);
        }
    }
    for view in [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY] {
        if let Some(icon) = registry_text(HKEY_CLASSES_ROOT, r"Applications\seafile-applet.exe\DefaultIcon", view)
            .and_then(|value| parse_icon_resource(&value, None))
            .and_then(|(path, index)| resource_icon(&path, index, edge))
        {
            return Some(icon);
        }
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            if let Some(icon) = registry_text(hive, r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\seafile-applet.exe", view)
                .and_then(|value| parse_icon_resource(&value, None))
                .and_then(|(path, _)| seafile_client_icon(&path, edge))
            {
                return Some(icon);
            }
        }
    }
    seafile_start_menu_icon(edge).or_else(|| {
        folder_icon_resource(folder).and_then(|(path, index)| {
            path.file_name()?.to_str()?.to_ascii_lowercase().contains("seafile")
                .then(|| resource_icon(&path, index, edge)).flatten()
        })
    })
}

fn registry_text(
    hive: windows::Win32::System::Registry::HKEY,
    key: &str,
    view: windows::Win32::System::Registry::REG_ROUTINE_FLAGS,
) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let key = HSTRING::from(key);
    let flags = view | RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut bytes = 0;
    unsafe { RegGetValueW(hive, &key, PCWSTR::null(), flags, None, None, Some(&mut bytes)) }.ok().ok()?;
    if bytes == 0 || bytes > 65536 { return None; }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    unsafe {
        RegGetValueW(hive, &key, PCWSTR::null(), flags, None, Some(buffer.as_mut_ptr().cast()), Some(&mut bytes))
    }.ok().ok()?;
    String::from_utf16(&buffer[..buffer.iter().position(|&c| c == 0)?]).ok()
}

fn parse_icon_resource(value: &str, folder: Option<&Path>) -> Option<(PathBuf, i32)> {
    let value = value.trim();
    let (name, index) = value.rsplit_once(',')
        .and_then(|(name, index)| Some((name, index.trim().parse::<i32>().ok()?)))
        .unwrap_or((value, 0));
    let name = name.trim().trim_matches('"');
    if name.is_empty() { return None; }
    let mut expanded = std::ffi::OsString::new();
    let mut parts = name.split('%');
    expanded.push(parts.next()?);
    while let Some(variable) = parts.next() {
        expanded.push(std::env::var_os(variable)?);
        expanded.push(parts.next()?);
    }
    let path = Path::new(&expanded);
    if path.is_absolute() { Some((path.to_path_buf(), index)) }
    else { Some((folder?.join(path), index)) }
}

/// Reject mapped drives and reparse points before traversing an icon path.
#[allow(clippy::disallowed_methods)] // Blocking worker only.
fn is_local_icon_path(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return false };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else { return false };
    if parts.next() != Some(Component::RootDir) { return false; }
    let mut checked = PathBuf::from(format!("{}:\\", char::from(drive)));
    if unsafe { GetDriveTypeW(&HSTRING::from(checked.as_os_str())) } != 3 { return false; }
    parts.all(|part| {
        let Component::Normal(name) = part else { return false; };
        checked.push(name);
        std::fs::symlink_metadata(&checked).is_ok_and(|meta|
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
    })
}

#[allow(clippy::disallowed_methods)] // Blocking worker only.
fn folder_icon_resource(folder: &Path) -> Option<(PathBuf, i32)> {
    use std::io::Read;
    let ini = folder.join("desktop.ini");
    if !is_local_icon_path(&ini) { return None; }
    let mut bytes = Vec::new();
    std::fs::File::open(ini).ok()?.take(32 * 1024).read_to_end(&mut bytes).ok()?;
    let text = if let Some(utf16) = bytes.strip_prefix(&[0xff, 0xfe]) {
        String::from_utf16_lossy(&utf16.chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes)).into_owned()
    };
    let mut shell_class = false;
    let (mut resource, mut file, mut index) = (None, None, 0);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            shell_class = line.eq_ignore_ascii_case("[.ShellClassInfo]");
        } else if shell_class {
            let Some((key, value)) = line.split_once('=') else { continue; };
            match key.trim().to_ascii_lowercase().as_str() {
                "iconresource" => resource = parse_icon_resource(value, Some(folder)),
                "iconfile" => file = parse_icon_resource(value, Some(folder)).map(|(path, _)| path),
                "iconindex" => index = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    resource.or_else(|| file.map(|path| (path, index)))
}

fn seafile_client_icon(path: &Path, edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    if !path.file_name()?.to_str()?.eq_ignore_ascii_case("seafile-applet.exe") || !is_local_icon_path(path) {
        return None;
    }
    shell_icon_only(path, edge)
}

#[allow(clippy::disallowed_methods)] // Blocking worker only.
fn seafile_start_menu_icon(edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_CommonPrograms, FOLDERID_Programs,
        SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY};
    for id in [FOLDERID_Programs, FOLDERID_CommonPrograms] {
        let Ok(raw) = (unsafe { SHGetKnownFolderPath(&id, KF_FLAG_DONT_VERIFY, None) }) else { continue; };
        let root = unsafe {
            let path = raw.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(raw.0.cast()));
            path
        };
        let Some(root) = root else { continue; };
        // Look in the MSI's program group and in Programs itself.
        for directory in [root.join("Seafile"), root] {
            if !is_local_icon_path(&directory) { continue; }
            let Ok(entries) = std::fs::read_dir(directory) else { continue; };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                    || !path.file_stem().and_then(|name| name.to_str()).is_some_and(|name| name.to_ascii_lowercase().contains("seafile"))
                    || !is_local_icon_path(&path)
                {
                    continue;
                }
                if let Some(icon) = fldr_win_space::metadata::shortcut_target(&path)
                    .and_then(|target| seafile_client_icon(Path::new(&target), edge))
                {
                    return Some(icon);
                }
            }
        }
    }
    None
}

fn resource_icon(path: &Path, index: i32, edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::SHDefExtractIconW;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
    if !is_local_icon_path(path) { return None; }
    unsafe {
        let mut icon = HICON::default();
        let status = SHDefExtractIconW(&HSTRING::from(path.as_os_str()), index, 0, Some(&mut icon), None, edge);
        if status.is_err() || icon.0.is_null() { return None; }
        let mut info = ICONINFO::default();
        let result = GetIconInfo(icon, &mut info);
        let _ = DestroyIcon(icon);
        result.ok()?;
        let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        bitmap_pixels(info.hbmColor)
    }
}

fn resize_tier(src: &image::RgbaImage, edge: u32) -> (Vec<u8>, usize, usize) {
    // Premultiply before filtering so transparent edges don't halo.
    let mut pm = src.clone();
    for px in pm.pixels_mut() {
        let a = px[3] as u32;
        for c in 0..3 { px[c] = ((px[c] as u32 * a + 127) / 255) as u8; }
    }
    let mut out = image::imageops::resize(&pm, edge, edge, image::imageops::FilterType::Lanczos3);
    for px in out.pixels_mut() {
        let a = px[3] as u32;
        if a > 0 { for c in 0..3 { px[c] = ((px[c] as u32 * 255 + a / 2) / a).min(255) as u8; } }
    }
    let (w, h) = (out.width() as usize, out.height() as usize);
    (out.into_raw(), w, h)
}

/// Extract the Shell icon for a virtual shell object such as Recycle Bin.
#[cfg(target_os = "windows")]
pub fn shell_virtual_icon(parsing_name: &str, max_edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    if parsing_name == "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}" {
        // Request the native computer icon before trying the generic image.
        for flags in [0x04, 0] {
            if let Some((pixels, w, h)) =
                shell_image_from_parsing_name(parsing_name, max_edge, flags)
            {
                let result = clean_shell_image(pixels, w, h, parsing_name);
                if result.0.chunks_exact(4).any(|pixel| pixel[3] != 0) {
                    return Some(result);
                }
            }
        }
        return None;
    }

    let (pixels, w, h) = shell_image_from_parsing_name(parsing_name, max_edge, 0)?;
    Some(clean_shell_image(pixels, w, h, parsing_name))
}

fn trim_black_bars(pixels: Vec<u8>, w: usize, h: usize, label: &str) -> (Vec<u8>, usize, usize) {
    let Some(matte) = corner_matte(&pixels, w, h) else {
        return (pixels, w, h);
    };
    let Some((x, y, visible_w, visible_h)) = non_matte_bbox(&pixels, w, h, matte) else {
        return (pixels, w, h);
    };
    let cropped_w = visible_w * 100 <= w * 96;
    let cropped_h = visible_h * 100 <= h * 96;
    if !cropped_w && !cropped_h {
        return (pixels, w, h);
    }
    tracing::debug!(
        path = %label,
        width = w,
        height = h,
        visible_w,
        visible_h,
        "shell thumbnail had matte bars; cropped them"
    );
    (
        crop_rgba(&pixels, w, x, y, visible_w, visible_h),
        visible_w,
        visible_h,
    )
}

fn clean_shell_image(
    mut pixels: Vec<u8>,
    w: usize,
    h: usize,
    label: &str,
) -> (Vec<u8>, usize, usize) {
    if strip_black_shell_matte(&mut pixels, w, h) {
        tracing::debug!(
            path = %label,
            width = w,
            height = h,
            "shell thumbnail had opaque black matte; stripped it"
        );
    }
    if let Some((x, y, visible_w, visible_h)) = visible_bbox(&pixels, w, h) {
        let tiny_w = visible_w * 3 < w;
        let tiny_h = visible_h * 3 < h;
        if tiny_w && tiny_h {
            tracing::debug!(
                path = %label,
                width = w,
                height = h,
                visible_w,
                visible_h,
                "shell thumbnail visible content is tiny"
            );
        }
        if (x > 0 || y > 0 || visible_w < w || visible_h < h) && visible_w * visible_h > 0 {
            pixels = crop_rgba(&pixels, w, x, y, visible_w, visible_h);
            return (pixels, visible_w, visible_h);
        }
    }
    (pixels, w, h)
}

fn corner_matte(pixels: &[u8], w: usize, h: usize) -> Option<[u8; 3]> {
    if w == 0 || h == 0 || pixels.len() != w * h * 4 {
        return None;
    }
    let samples = [
        &pixels[0..4],
        &pixels[(w - 1) * 4..(w - 1) * 4 + 4],
        &pixels[(h - 1) * w * 4..(h - 1) * w * 4 + 4],
        &pixels[((h - 1) * w + w - 1) * 4..((h - 1) * w + w - 1) * 4 + 4],
    ];
    let mut r = 0usize;
    let mut g = 0usize;
    let mut b = 0usize;
    for px in samples {
        if px[3] < 240 {
            return None;
        }
        r += px[0] as usize;
        g += px[1] as usize;
        b += px[2] as usize;
    }
    Some([(r / 4) as u8, (g / 4) as u8, (b / 4) as u8])
}

fn non_matte_bbox(
    pixels: &[u8],
    w: usize,
    h: usize,
    matte: [u8; 3],
) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            if !is_matte_pixel(&pixels[idx..idx + 4], matte) {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    found.then_some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

fn strip_black_shell_matte(pixels: &mut [u8], w: usize, h: usize) -> bool {
    if w == 0 || h == 0 || pixels.len() != w * h * 4 {
        return false;
    }
    let corner = w.min(h).min(12);
    if corner == 0 {
        return false;
    }
    let mut total = 0usize;
    let mut black = 0usize;
    for y in 0..corner {
        for x in 0..corner {
            total += sample_corner_pixel(pixels, w, x, y, &mut black);
            total += sample_corner_pixel(pixels, w, w - 1 - x, y, &mut black);
            total += sample_corner_pixel(pixels, w, x, h - 1 - y, &mut black);
            total += sample_corner_pixel(pixels, w, w - 1 - x, h - 1 - y, &mut black);
        }
    }
    if total == 0 || black * 100 / total < 75 {
        return false;
    }
    let mut changed = false;
    for px in pixels.chunks_exact_mut(4) {
        if is_opaque_black(px) {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 0;
            changed = true;
        }
    }
    changed
}

fn sample_corner_pixel(pixels: &[u8], w: usize, x: usize, y: usize, black: &mut usize) -> usize {
    let idx = (y * w + x) * 4;
    if is_opaque_black(&pixels[idx..idx + 4]) {
        *black += 1;
    }
    1
}

fn is_opaque_black(px: &[u8]) -> bool {
    px[3] >= 240 && px[0] <= 8 && px[1] <= 8 && px[2] <= 8
}

fn is_matte_pixel(px: &[u8], matte: [u8; 3]) -> bool {
    px[3] >= 240
        && px[0].abs_diff(matte[0]) <= 24
        && px[1].abs_diff(matte[1]) <= 24
        && px[2].abs_diff(matte[2]) <= 24
}

fn visible_bbox(pixels: &[u8], w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) * 4;
            if pixels[idx + 3] > 16 {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    found.then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

fn crop_rgba(pixels: &[u8], w: usize, x: usize, y: usize, crop_w: usize, crop_h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(crop_w * crop_h * 4);
    for row in y..y + crop_h {
        let start = (row * w + x) * 4;
        let end = start + crop_w * 4;
        out.extend_from_slice(&pixels[start..end]);
    }
    out
}

fn shell_image(path: &Path, max_edge: u32, flags: i32) -> Option<(Vec<u8>, usize, usize)> {
    if fldr_core::fs::preview::is_cloud_placeholder(path) { return None; }
    shell_image_from_parsing_name(&path.to_string_lossy(), max_edge, flags)
}

fn shell_image_from_parsing_name(
    parsing_name: &str,
    max_edge: u32,
    flags: i32,
) -> Option<(Vec<u8>, usize, usize)> {
    ensure_com_init();

    // Encode path as null-terminated UTF-16 for the Shell API.
    let normalized = if parsing_name.starts_with("::") || parsing_name.starts_with("shell:") {
        parsing_name.to_owned()
    } else {
        parsing_name.replace('/', "\\")
    };
    let wide: Vec<u16> = normalized
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        // Create an IShellItem for the path, then QI for IShellItemImageFactory.
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let factory: IShellItemImageFactory = item.cast().ok()?;

        // SIIGBF_THUMBNAILONLY: fail (→ None) rather than returning a generic icon.
        // Windows scales the result to fit within `max_edge × max_edge`.
        let size = SIZE {
            cx: max_edge as i32,
            cy: max_edge as i32,
        };
        let flags = windows::Win32::UI::Shell::SIIGBF(flags);
        let hbitmap = factory.GetImage(size, flags).ok()?;

        bitmap_pixels(hbitmap)
    }
}

fn bitmap_pixels(hbitmap: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<(Vec<u8>, usize, usize)> {
    unsafe {
        // Obtain the actual pixel dimensions (may differ from the requested size).
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbitmap.0),
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        );
        if got == 0 {
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            return None;
        }
        let w = bm.bmWidth as usize;
        let h = bm.bmHeight.unsigned_abs() as usize;
        if w == 0 || h == 0 {
            let _ = DeleteObject(HGDIOBJ(hbitmap.0));
            return None;
        }

        // GetDIBits needs any valid HDC (used only for palette operations with
        // DIB_PAL_COLORS; harmless for our 32bpp BI_RGB request).
        let hdc = CreateCompatibleDC(None);

        // Request 32bpp top-down DIB (negative biHeight = top-down scanlines).
        let mut bi_header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            ..Default::default()
        };
        let mut pixels = vec![0u8; w * h * 4];
        // BITMAPINFO = BITMAPINFOHEADER + RGBQUAD[1]; no RGBQUAD needed for 32bpp BI_RGB.
        let bi_ptr = &mut bi_header as *mut BITMAPINFOHEADER as *mut BITMAPINFO;
        let rows = GetDIBits(
            hdc,
            hbitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            bi_ptr,
            DIB_RGB_COLORS,
        );

        let _ = DeleteDC(hdc);
        let _ = DeleteObject(HGDIOBJ(hbitmap.0));

        if rows == 0 {
            return None;
        }

        // Windows DIBs with BI_RGB store pixels as BGRA. Shell icons often arrive
        // premultiplied; return straight RGBA because the UI upload path handles
        // the final GPUI channel swap.
        let has_alpha = pixels.chunks_exact(4).any(|chunk| chunk[3] != 0);
        for chunk in pixels.chunks_exact_mut(4) {
            let b = chunk[0];
            let g = chunk[1];
            let r = chunk[2];
            let a = if has_alpha { chunk[3] } else { 255 };
            let (r, g, b) = if has_alpha && a != 0 {
                let un = |c: u8| ((c as u32 * 255) / a as u32).min(255) as u8;
                (un(r), un(g), un(b))
            } else {
                (r, g, b)
            };
            chunk[0] = r;
            chunk[1] = g;
            chunk[2] = b;
            chunk[3] = a;
        }

        Some((pixels, w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_shell_associations_return_visible_windows_artwork() {
        for extension in [None, Some("txt"), Some("jpg")] {
            let tiers = shell_association_icon_tiers(extension);
            assert!(tiers.iter().any(|(pixels, w, h)| {
                *w > 0 && *h > 0 && pixels.len() == w * h * 4
                    && pixels.chunks_exact(4).any(|pixel| pixel[3] != 0)
            }), "Missing Shell artwork for {extension:?}");
        }
    }

    #[test]
    fn test_shell_thumbnail_video() {
        let video = Path::new(r"C:\Users\example\Videos\2025-06-30 11-20-28.mp4");
        if !video.exists() {
            return;
        }
        let t0 = std::time::Instant::now();
        let thumb = shell_thumbnail(video, 256);
        let elapsed = t0.elapsed();
        println!("shell_thumbnail took: {:?}", elapsed);
        assert!(thumb.is_some(), "Expected thumbnail from Windows Shell for video");
        let (rgba, w, h) = thumb.unwrap();
        println!("Thumb dims: {}x{}, bytes: {}", w, h, rgba.len());
        assert!(w > 0 && h > 0);
        assert_eq!(rgba.len(), w * h * 4);
    }
}

/// Query the Shell and resolve the standard shortcut slot independently of installed providers.
/// Run on a blocking thread. A successful zero slot clears a previously shown overlay.
pub(crate) fn shell_overlay(
    path: &Path,
    known_artwork: &[u8],
) -> Option<(u8, bool, Option<(Vec<u8>, usize, usize)>)> {
    // Cloud Files metadata does not require reading file contents.
    if fldr_core::vault::live::is_private(path) {
        return None;
    }
    if let Some(index) = cloud_overlay_index(path) {
        let artwork = if !known_artwork.contains(&index) {
            cloud_overlay_artwork(index)
        } else {
            None
        };
        return Some((index, false, artwork));
    }

    use windows::Win32::System::Com::CoUninitialize;
    use windows::Win32::UI::Shell::{SHGetIconOverlayIndexW, IDO_SHGIOI_LINK};

    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().ok()? };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _apartment = Apartment;
    let index = shell_overlay_index(path)?;
    let shortcut = index != 0 && i32::from(index) == unsafe {
        SHGetIconOverlayIndexW(PCWSTR::null(), IDO_SHGIOI_LINK as i32)
    };
    let artwork = if index != 0 && !known_artwork.contains(&index) {
        shell_overlay_artwork(index)
    } else {
        None
    };
    Some((index, shortcut, artwork))
}

// Classic Shell overlay slots occupy 1..=15.
// Reserve a separate key range for FLDR Cloud Files artwork.
const CLOUD_LOCAL: u8 = 128;
const CLOUD_PINNED: u8 = 129;
const CLOUD_REMOTE: u8 = 130;
const CLOUD_PENDING: u8 = 131;

fn cloud_overlay_index(path: &Path) -> Option<u8> {

    // Expose Cloud Files metadata only for this thread and query.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlSetThreadPlaceholderCompatibilityMode(mode: i8) -> i8;
    }

    struct PlaceholderMode(i8);

    impl Drop for PlaceholderMode {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    RtlSetThreadPlaceholderCompatibilityMode(self.0);
                }
            }
        }
    }

    const PHCM_EXPOSE_PLACEHOLDERS: i8 = 2;

    let _placeholder_mode = PlaceholderMode(unsafe {
        RtlSetThreadPlaceholderCompatibilityMode(
            PHCM_EXPOSE_PLACEHOLDERS
        )
    });


    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        FindFirstFileW, FindClose, WIN32_FIND_DATAW,
    };
    use windows::Win32::Storage::CloudFilters::
        CfGetPlaceholderStateFromAttributeTag;

    let wide: Vec<u16> = path.as_os_str()
        .encode_wide()
        .map(|c| if c == 47 { 92 } else { c })
        .chain(std::iter::once(0))
        .collect();

    let mut data = WIN32_FIND_DATAW::default();

    unsafe {
        let handle = FindFirstFileW(
            PCWSTR(wide.as_ptr()), &mut data
        ).ok()?;
        let _ = FindClose(handle);
    }

    let attributes = data.dwFileAttributes;

    let state = unsafe {
        CfGetPlaceholderStateFromAttributeTag(
            attributes, data.dwReserved0
        )
    }.0 as u32;

    // CF_PLACEHOLDER_STATE_INVALID or not a placeholder.
    if state == u32::MAX || state & 0x01 == 0 {
        return None;
    }

    const IN_SYNC: u32 = 0x08;
    const PARTIAL: u32 = 0x10;
    const PARTIALLY_ON_DISK: u32 = 0x20;

    const OFFLINE: u32 = 0x00001000;
    const RECALL_ON_OPEN: u32 = 0x00040000;
    const PINNED: u32 = 0x00080000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x00400000;

    if state & IN_SYNC == 0 {
        return Some(CLOUD_PENDING);
    }

    if state & PARTIALLY_ON_DISK != 0
        || attributes & (
            OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS
        ) != 0
    {
        return Some(CLOUD_REMOTE);
    }

    if state & PARTIAL != 0 {
        return Some(CLOUD_PENDING);
    }

    if attributes & PINNED != 0 {
        Some(CLOUD_PINNED)
    } else {
        Some(CLOUD_LOCAL)
    }
}

fn cloud_overlay_artwork(
    index: u8
) -> Option<(Vec<u8>, usize, usize)> {
    let body = match index {
        CLOUD_PINNED => r##"
            <circle cx="12" cy="12" r="10" fill="#269b48"/>
            <path d="M7 12 L10.5 15.5 L17 9"
                fill="none" stroke="#ffffff" stroke-width="2.3"
                stroke-linecap="round" stroke-linejoin="round"/>
        "##,
        CLOUD_LOCAL => r##"
            <circle cx="12" cy="12" r="9" fill="none"
                stroke="#269b48" stroke-width="2"/>
            <path d="M7 12 L10.5 15.5 L17 9"
                fill="none" stroke="#269b48" stroke-width="2.3"
                stroke-linecap="round" stroke-linejoin="round"/>
        "##,
        CLOUD_REMOTE => r##"
            <path d="M6 18 H18 A4 4 0 0 0 18 10
                A6 6 0 0 0 6 9 A4.5 4.5 0 0 0 6 18Z"
                fill="none" stroke="#459df4" stroke-width="2"
                stroke-linejoin="round"/>
        "##,
        CLOUD_PENDING => r##"
            <circle cx="12" cy="12" r="9" fill="none"
                stroke="#a0a8b2" stroke-width="2"/>
            <path d="M12 6 V12 L16 14" fill="none"
                stroke="#a0a8b2" stroke-width="2"
                stroke-linecap="round"/>
        "##,
        _ => return None,
    };

    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg"
            width="52" height="52" viewBox="0 0 24 24">
            {body}</svg>"#
    );

    let tree = resvg::usvg::Tree::from_str(
        &svg, &resvg::usvg::Options::default()
    ).ok()?;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(52, 52)?;

    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );

    // Convert premultiplied pixels to straight RGBA.
    let mut rgba = pixmap.take();

    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha > 0 {
            for channel in &mut pixel[..3] {
                *channel = (
                    (u32::from(*channel) * 255 + alpha / 2)
                    / alpha
                ).min(255) as u8;
            }
        }
    }

    Some((rgba, 52, 52))
}

/// Grid-only native file icons: keep the visible artwork at its source resolution.
/// The three tiers correspond to the Windows 32, 48 and jumbo image lists.
pub(crate) fn shell_grid_icon_tiers(path: &Path) -> Vec<(Vec<u8>, usize, usize)> {
    if fldr_core::vault::live::is_private(path) || fldr_core::fs::preview::is_cloud_placeholder(path) {
        return Vec::new();
    }
    image_list_tiers(path.as_os_str(), None)
}

/// Ask for the registered file type or a generic folder. No device object
/// names, paths or parsing names go to the Shell.
pub(crate) fn shell_association_icon_tiers(extension: Option<&str>) -> Vec<(Vec<u8>, usize, usize)> {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    let (name, attributes) = match extension {
        None => ("folder".to_owned(), FILE_ATTRIBUTE_DIRECTORY),
        Some("") => ("file".to_owned(), FILE_ATTRIBUTE_NORMAL),
        Some(ext) => (format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL),
    };
    image_list_tiers(std::ffi::OsStr::new(&name), Some(attributes))
}

fn image_list_tiers(
    name: &std::ffi::OsStr,
    attributes: Option<windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES>,
) -> Vec<(Vec<u8>, usize, usize)> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::MAX_PATH;
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{SHGetFileInfoW, SHParseDisplayName, SHFILEINFOW,
        SHGFI_SYSICONINDEX, SHGFI_PIDL, SHGetImageList, SHIL_LARGE, SHIL_EXTRALARGE, SHIL_JUMBO};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

    let extract = || -> Option<Vec<(Vec<u8>, usize, usize)>> {
        ensure_com_init();
        let wide: Vec<u16> = name.encode_wide()
            .map(|c| if c == 47 { 92 } else { c }).chain(std::iter::once(0)).collect();
        unsafe {
            let mut info = SHFILEINFOW::default();
            let mut flags = SHGFI_SYSICONINDEX;
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            let mut argument = PCWSTR(wide.as_ptr());
            if attributes.is_some() {
                flags |= windows::Win32::UI::Shell::SHGFI_USEFILEATTRIBUTES;
            } else if wide.len() > MAX_PATH as usize {
                SHParseDisplayName(argument, None, &mut pidl, 0, None).ok()?;
                if pidl.is_null() { return None; }
                argument = PCWSTR(pidl.cast());
                flags |= SHGFI_PIDL;
            }
            let result = SHGetFileInfoW(argument, attributes.unwrap_or(FILE_FLAGS_AND_ATTRIBUTES(0)),
                Some(&mut info), size_of::<SHFILEINFOW>() as u32, flags);
            if !pidl.is_null() { CoTaskMemFree(Some(pidl.cast())); }
            if !info.hIcon.0.is_null() { let _ = DestroyIcon(info.hIcon); }
            if result == 0 || info.iIcon < 0 { return None; }

            let mut tiers = Vec::with_capacity(3);
            for list_id in [SHIL_LARGE, SHIL_EXTRALARGE, SHIL_JUMBO] {
                let list: IImageList = SHGetImageList(list_id as i32).ok()?;
                let icon = list.GetIcon(info.iIcon, ILD_TRANSPARENT.0).ok()?;
                let mut ii = ICONINFO::default();
                let got = GetIconInfo(icon, &mut ii);
                let _ = DestroyIcon(icon);
                if got.is_err() { return None; }

                // bitmap_pixels takes ownership of its HBITMAP.
                let color = if ii.hbmColor.0.is_null() { None } else { bitmap_pixels(ii.hbmColor) };
                let mask = if ii.hbmMask.0.is_null() {
                    None
                } else if color.as_ref().is_some_and(|(rgba, _, _)| rgba.chunks_exact(4).all(|p| p[3] == 255)) {
                    bitmap_pixels(ii.hbmMask)
                } else {
                    let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
                    None
                };
                let (mut rgba, w, h) = color?;
                if let Some((mask, _, _)) = mask.filter(|(_, mw, mh)| *mw == w && *mh == h) {
                    for (pixel, mp) in rgba.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                        if mp[0] > 127 { pixel[3] = 0; }
                    }
                }
                // Crop transparent padding and center in the smallest square.
                // Copy pixels without resampling: a 42px icon remains 42px.
                let (x, y, aw, ah) = visible_bbox(&rgba, w, h)?;
                let edge = aw.max(ah);
                let dx = (edge - aw) / 2;
                let dy = (edge - ah) / 2;
                let mut square = vec![0u8; edge * edge * 4];
                for row in 0..ah {
                    let from = ((y + row) * w + x) * 4;
                    let to = ((dy + row) * edge + dx) * 4;
                    square[to..to + aw * 4].copy_from_slice(&rgba[from..from + aw * 4]);
                }
                tiers.push((square, edge, edge));
            }
            Some(tiers)
        }
    };
    extract().unwrap_or_default()
}

fn shell_overlay_index(path: &Path) -> Option<u8> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::MAX_PATH;
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{
        SHGetFileInfoW, SHParseDisplayName, SHFILEINFOW, SHGFI_ADDOVERLAYS, SHGFI_ICON,
        SHGFI_OVERLAYINDEX, SHGFI_PIDL, SHGFI_SMALLICON,
    };
    use windows::Win32::UI::WindowsAndMessaging::DestroyIcon;

    if fldr_core::vault::live::is_private(path) {
        return None;
    }

    let wide: Vec<u16> = path.as_os_str()
        .encode_wide()
        .map(|c| if c == 47 { 92 } else { c })
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut info = SHFILEINFOW::default();
        let mut flags = SHGFI_ICON | SHGFI_SMALLICON | SHGFI_ADDOVERLAYS | SHGFI_OVERLAYINDEX;
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let mut argument = PCWSTR(wide.as_ptr());
        // Unlike the string form, SHGFI_PIDL has no MAX_PATH argument limit.
        if wide.len() > MAX_PATH as usize {
            SHParseDisplayName(argument, None, &mut pidl, 0, None).ok()?;
            if pidl.is_null() { return None; }
            argument = PCWSTR(pidl.cast());
            flags |= SHGFI_PIDL;
        }

        let result = SHGetFileInfoW(
            argument,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        if !pidl.is_null() {
            CoTaskMemFree(Some(pidl.cast()));
        }

        if !info.hIcon.0.is_null() {
            let _ = DestroyIcon(info.hIcon);
        }

        if result == 0 {
            return None;
        }

        Some(((info.iIcon as u32) >> 24) as u8)
    }
}

// Extract transparent artwork from the Windows system image list.
// The caller shares the resulting texture across matching files.
fn shell_overlay_artwork(overlay: u8) -> Option<(Vec<u8>, usize, usize)> {
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::{SHGetImageList, SHIL_SMALL};
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, GetIconInfo, ICONINFO,
    };

    unsafe {
        let list: IImageList = SHGetImageList(SHIL_SMALL as i32).ok()?;
        let index = list.GetOverlayImage(i32::from(overlay)).ok()?;
        if index < 0 {
            return None;
        }
        let icon = list.GetIcon(index, ILD_TRANSPARENT.0).ok()?;

        let mut info = ICONINFO::default();
        let result = GetIconInfo(icon, &mut info);
        let _ = DestroyIcon(icon);

        if result.is_err() {
            return None;
        }

        let color = if info.hbmColor.0.is_null() {
            None
        } else {
            bitmap_pixels(info.hbmColor)
        };

        // Older color icons may use an AND mask instead of an alpha channel.
        let mask = if info.hbmMask.0.is_null() {
            None
        } else if color.as_ref().is_some_and(|(rgba, _, _)| {
            rgba.chunks_exact(4).all(|pixel| pixel[3] == 255)
        }) {
            bitmap_pixels(info.hbmMask)
        } else {
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
            None
        };

        let (mut rgba, w, h) = color?;
        if let Some((mask, _, _)) = mask.filter(|(_, mw, mh)| *mw == w && *mh == h) {
            for (pixel, mask_pixel) in rgba.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                if mask_pixel[0] > 127 {
                    pixel[3] = 0;
                }
            }
        }

        let (x, y, width, height) = visible_bbox(&rgba, w, h)?;
        Some((crop_rgba(&rgba, w, x, y, width, height), width, height))
    }
}
