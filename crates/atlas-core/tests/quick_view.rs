use atlas_core::fs::preview::quick::{decode, version, MAX_EDGE};
use image::{Rgba, RgbaImage};
use std::{fs, time::Instant};

#[test]
fn transparent_replacement_deletion_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.png");
    RgbaImage::from_pixel(17, 9, Rgba([1, 2, 3, 37]))
        .save(&p)
        .unwrap();
    let first = version(&p).unwrap();
    assert!(decode(&first, 512, || true).is_err());
    let pic = decode(&first, 512, || false).unwrap().unwrap();
    assert_eq!(pic.size, (17, 9));
    assert_eq!(&pic.rgba[..4], &[1, 2, 3, 37]);
    fs::write(&p, b"invalid").unwrap();
    let second = version(&p).unwrap();
    assert_ne!(first, second);
    assert!(decode(&second, 512, || false).is_err());
    fs::remove_file(p).unwrap();
    assert!(version(&first.path).is_err());
}

#[test]
fn jpeg_orientation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("rotate.jpg");
    image::RgbImage::new(32, 16).save(&p).unwrap();
    let mut bytes = fs::read(&p).unwrap();
    // APP1, little-endian TIFF with orientation 6.
    let app1 = [
        255, 225, 0, 34, 69, 120, 105, 102, 0, 0, 73, 73, 42, 0, 8, 0, 0, 0, 1, 0, 18, 1, 3, 0, 1,
        0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
    ];
    bytes.splice(2..2, app1);
    fs::write(&p, bytes).unwrap();
    let pic = decode(&version(&p).unwrap(), 512, || false)
        .unwrap()
        .unwrap();
    assert_eq!(pic.original, (16, 32));
    assert_eq!(pic.size, pic.original);
}

#[test]
fn bounded_vector_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.svg");
    fs::write(&p,r#"<svg xmlns="http://www.w3.org/2000/svg" width="1000000" height="1000"><rect width="100%" height="100%" fill="red"/></svg>"#).unwrap();
    let pic = decode(&version(&p).unwrap(), u32::MAX, || false)
        .unwrap()
        .unwrap();
    assert_eq!(pic.size.0, MAX_EDGE as usize);
    assert!(pic.rgba.len() <= 64 * 1024 * 1024);
    let other = dir.path().join("a.xyz");
    fs::write(&other, b"test").unwrap();
    assert!(decode(&version(&other).unwrap(), 512, || false)
        .unwrap()
        .is_none());
    let oversize = dir.path().join("large.png");
    fs::File::create(&oversize)
        .unwrap()
        .set_len(65 * 1024 * 1024)
        .unwrap();
    assert!(decode(&version(&oversize).unwrap(), 512, || false).is_err());
}

#[test]
fn large_jpeg_and_static_raster_formats() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["bmp", "webp", "gif", "tiff", "ico"] {
        let p = dir.path().join(format!("a.{ext}"));
        RgbaImage::from_pixel(32, 32, Rgba([2, 9, 4, 255]))
            .save(&p)
            .unwrap();
        assert_eq!(
            decode(&version(&p).unwrap(), 512, || false)
                .unwrap()
                .unwrap()
                .size,
            (32, 32)
        );
    }
    let p = dir.path().join("large.jpg");
    image::RgbImage::from_fn(6000, 4000, |x, y| {
        image::Rgb([x as u8, y as u8, (x + y) as u8])
    })
    .save(&p)
    .unwrap();
    for edge in [1024, 2048, 4096] {
        let start = Instant::now();
        let pic = decode(&version(&p).unwrap(), edge, || false)
            .unwrap()
            .unwrap();
        eprintln!(
            "24MP JPEG -> {:?}, {} bytes, {:?}",
            pic.size,
            pic.rgba.len(),
            start.elapsed()
        );
        assert_eq!(pic.original, (6000, 4000));
        assert_eq!(pic.size.0, edge as usize);
    }
}
