//! Read-only Quick View decoding. Call on a bounded blocking worker.
use image::ImageDecoder as _;
use std::{
    io::{Cursor, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};

const MIB: u64 = 1024 * 1024;
pub const MAX_EDGE: u32 = 4096;
const LIMIT: &str = "Image exceeds Quick View limits";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub file: bool,
}

pub fn version(path: &Path) -> Result<Version, String> {
    if crate::vault::is_private_path(path)
        || crate::vault::live::is_private(path)
        || super::is_cloud_placeholder(path)
    {
        return Err("Protected or offline item".into());
    }
    let m = std::fs::metadata(path).map_err(|e| e.to_string())?;
    Ok(Version {
        path: path.into(),
        bytes: m.len(),
        modified: m.modified().ok(),
        created: m.created().ok(),
        file: m.is_file(),
    })
}

pub struct Picture {
    pub rgba: Vec<u8>,
    pub size: (usize, usize),
    pub original: (usize, usize),
    pub exif: Vec<(String, String)>,
}

pub fn decode(
    v: &Version,
    edge: u32,
    cancelled: impl Fn() -> bool,
) -> Result<Option<Picture>, String> {
    let path = &v.path;
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if !v.file || !atlas_model::preview_cache::is_image_ext(&ext) {
        return Ok(None);
    }
    let edge = edge.clamp(1, MAX_EDGE);
    let limit = if ext == "svg" { 2 * MIB } else { 64 * MIB };
    if v.bytes > limit {
        return Err(LIMIT.into());
    }
    if cancelled() {
        return Err("Cancelled".into());
    }
    let mut data = Vec::with_capacity(v.bytes as usize + 1);
    std::fs::File::open(path)
        .and_then(|mut f| {
            let mut chunk = [0; 64 * 1024];
            while data.len() as u64 <= v.bytes && !cancelled() {
                let n = f.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                if data.len() + n > v.bytes as usize {
                    return Err(std::io::Error::other("File changed"));
                }
                data.extend_from_slice(&chunk[..n]);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    if data.len() as u64 != v.bytes || cancelled() {
        return Err("File changed".into());
    }
    if ext == "svg" {
        use resvg::{tiny_skia, usvg};
        let mut opts = usvg::Options::default();
        opts.image_href_resolver.resolve_data = Box::new(|_, _, _| None);
        opts.image_href_resolver.resolve_string = Box::new(|_, _| None);
        let tree = usvg::Tree::from_str(
            std::str::from_utf8(&data).map_err(|e| e.to_string())?,
            &opts,
        )
        .map_err(|e| e.to_string())?;
        let size = tree.size();
        let factor = edge as f32 / size.width().max(size.height());
        if !factor.is_finite() || cancelled() {
            return Err(LIMIT.into());
        }
        let w = ((size.width() * factor).round() as u32).clamp(1, edge);
        let h = ((size.height() * factor).round() as u32).clamp(1, edge);
        let mut buf = tiny_skia::Pixmap::new(w, h).ok_or(LIMIT)?;
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(factor, factor),
            &mut buf.as_mut(),
        );
        let mut rgba = buf.take();
        for pixel in rgba.chunks_exact_mut(4) {
            let a = u32::from(pixel[3]);
            if a > 0 && a < 255 {
                for c in &mut pixel[..3] {
                    *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        return Ok(Some(Picture {
            rgba,
            size: (w as usize, h as usize),
            original: (
                size.width().round().max(1.) as usize,
                size.height().round().max(1.) as usize,
            ),
            exif: vec![],
        }));
    }
    let mut reader = image::ImageReader::new(Cursor::new(&data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(192 * MIB);
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    reader.limits(limits);
    // Cargo feature unification may enable more codecs than this viewer supports.
    use image::ImageFormat::{Bmp, Gif, Ico, Jpeg, Png, Tiff, WebP};
    if !matches!(
        reader.format(),
        Some(Bmp | Gif | Ico | Jpeg | Png | Tiff | WebP)
    ) {
        return Err("Unsupported image encoding".into());
    }
    let jpeg = reader.format() == Some(Jpeg);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > 48_000_000
        || decoder.total_bytes() > 192 * MIB
    {
        return Err(LIMIT.into());
    }
    use image::metadata::Orientation::*;
    let orient = decoder.orientation().unwrap_or(NoTransforms);
    let original = if matches!(
        orient,
        Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH
    ) {
        (h as usize, w as usize)
    } else {
        (w as usize, h as usize)
    };
    if cancelled() {
        return Err("Cancelled".into());
    }
    let exif = if jpeg {
        super::image::extract_exif(Cursor::new(&data))
    } else {
        vec![]
    };
    #[cfg(windows)]
    if jpeg {
        if let Ok(Some((rgba, width, height))) =
            super::thumbnail::reduced_thumbnail(&data, edge, true)
        {
            return Ok(Some(Picture {
                rgba,
                size: (width, height),
                original,
                exif,
            }));
        }
    }
    let mut img = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    if cancelled() {
        return Err("Cancelled".into());
    }
    img.apply_orientation(orient);
    if w.max(h) > edge {
        img = img.resize(edge, edge, image::imageops::FilterType::Triangle);
    }
    let size = (img.width() as usize, img.height() as usize);
    Ok(Some(Picture {
        rgba: img.into_rgba8().into_raw(),
        size,
        original,
        exif,
    }))
}
