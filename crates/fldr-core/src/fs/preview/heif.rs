//! Shared HEVC still-image path. The export API cannot return a preview.
use anyhow::{ensure, Context, Result};
use exif::{In, Tag};
use image::{metadata::Orientation, DynamicImage, RgbaImage};
use std::{
    io::{Cursor, Read},
    path::Path,
};

use super::quick::Picture;


const MAX_FILE: u64 = 128 * 1024 * 1024;
const MAX_PIXELS: u64 = 80_000_000;
const TAGS: [Tag; 8] = [
    Tag::Make,
    Tag::Model,
    Tag::LensModel,
    Tag::PhotographicSensitivity,
    Tag::FNumber,
    Tag::ExposureTime,
    Tag::FocalLength,
    Tag::DateTimeOriginal,
];

pub fn supported(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"))
}

include!("heif_wic.rs");

impl Photo {
    // Rebuild a small TIFF. Never copy stale dimensions, rotation, an embedded
    // thumbnail, private maker notes or location data to a converted image.
    pub(crate) fn capture_exif(&self) -> Option<Vec<u8>> {
        let tags = self.tags.as_ref()?;
        let mut writer = exif::experimental::Writer::new();
        let mut any = false;
        for field in TAGS
            .iter()
            .filter_map(|&tag| tags.get_field(tag, In::PRIMARY))
        {
            match &field.value {
                exif::Value::Ascii(s) if s.len() == 1 && s[0].len() <= 256 => (),
                exif::Value::Rational(v) if v.len() == 1 => (),
                exif::Value::Short(v) if v.len() == 1 => (),
                _ => continue,
            }
            writer.push_field(field);
            any = true;
        }
        if !any {
            return None;
        }
        let mut out = Cursor::new(Vec::new());
        writer.write(&mut out, true).ok()?;
        Some(out.into_inner())
    }

    fn picture(&self, img: DynamicImage) -> Picture {
        let size = (img.width() as usize, img.height() as usize);
        let mut exif = vec![(
            "Depth".into(),
            self.depth(),
        )];
        if let Some(tags) = &self.tags {
            for tag in TAGS {
                if let Some(f) = tags.get_field(tag, In::PRIMARY) {
                    exif.push((
                        tag.to_string(),
                        f.display_value()
                            .with_unit(tags)
                            .to_string()
                            .chars()
                            .take(90)
                            .collect(),
                    ));
                }
            }
        }
        Picture {
            original: self.size(),
            size,
            rgba: img.into_rgba8().into_raw(),
            exif,
        }
    }

}

pub fn thumbnail(path: &Path, edge: u32) -> Option<(Vec<u8>, usize, usize)> {
    let photo = Photo::open(path).ok()?;
    let pic = photo
        .embedded()
        .or_else(|| photo.render(edge, &DecodeControl::new()).ok())?;
    let (w, h) = pic.size;
    if w.max(h) <= edge as usize {
        return Some((pic.rgba, w, h));
    }
    let buf = RgbaImage::from_raw(w as u32, h as u32, pic.rgba)?;
    let resized = DynamicImage::ImageRgba8(buf)
        .thumbnail(edge, edge)
        .into_rgba8();
    let (w, h) = resized.dimensions();
    Some((resized.into_raw(), w as usize, h as usize))
}
