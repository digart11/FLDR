use atlas_core::fs::preview::quick::{load, version, Reading};
use std::fs;

#[test]
fn syntax_markdown_encoding_and_binary_fallback() {
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in [
        ("sample.rs", "// café\r\n\tfn main() {}".as_bytes()),
        ("sample.md", b"# Heading\n"),
        ("sample.txt", b"\xff\xfeA\0B\0"),
        ("binary.txt", b"\0\xff\0"),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, data).unwrap();
        let file = version(&path).unwrap();
        assert!(load(&file, 800, 0, || true).is_err());
        let content = load(&file, 800, 0, || false).unwrap();
        match name {
            "sample.rs" => assert!(matches!(content.reading, Some(Reading::Code(ref source)) if source == "// café\r\n\tfn main() {}")),
            "sample.md" => assert!(matches!(content.reading, Some(Reading::Markdown(_)))),
            "sample.txt" => assert!(matches!(content.reading, Some(Reading::Plain(ref s)) if s == "AB")),
            _ => assert!(content.reading.is_none()),
        }
    }
}

#[test]
fn psd_embedded_preview_and_layer_count_without_loading_layers() {
    let dir = tempfile::tempdir().unwrap();
    let jpg = dir.path().join("thumb.jpg");
    image::RgbImage::new(32, 16).save(&jpg).unwrap();
    let jpeg = fs::read(jpg).unwrap();
    let mut bytes = b"8BPS\0\x01".to_vec();
    bytes.extend([0; 6]);
    bytes.extend(3u16.to_be_bytes());
    bytes.extend(480u32.to_be_bytes());
    bytes.extend(640u32.to_be_bytes());
    bytes.extend(8u16.to_be_bytes());
    bytes.extend(3u16.to_be_bytes());
    bytes.extend(0u32.to_be_bytes());
    let length = 28 + jpeg.len() as u32;
    bytes.extend((12 + length.next_multiple_of(2)).to_be_bytes());
    bytes.extend(b"8BIM");
    bytes.extend(1036u16.to_be_bytes());
    bytes.extend([0; 2]);
    bytes.extend(length.to_be_bytes());
    bytes.extend(1u32.to_be_bytes());
    bytes.extend([0; 24]);
    bytes.extend(jpeg);
    if length % 2 != 0 { bytes.push(0); }
    bytes.extend(6u32.to_be_bytes());
    bytes.extend(2u32.to_be_bytes());
    bytes.extend((-4i16).to_be_bytes());
    let path = dir.path().join("photo.psd");
    fs::write(&path, &bytes).unwrap();
    let content = load(&version(&path).unwrap(), 512, 0, || false).unwrap();
    assert_eq!(content.picture.unwrap().size, (32, 16));
    assert!(content.details.iter().any(|s| s == "Embedded preview 32 × 16"));
    assert!(content.details.iter().any(|s| s.contains("640 × 480")));
    assert!(content.details.iter().any(|s| s == "4 layers"));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn photoshop_merged_planes_and_reduction() {
    let dir = tempfile::tempdir().unwrap();
    for psb in [false, true] {
        let path = dir.path().join(if psb { "sample.psb" } else { "sample.psd" });
        let mut data = b"8BPS\0".to_vec();
        data.push(if psb { 2 } else { 1 });
        data.extend([0; 6]);
        data.extend(4u16.to_be_bytes());
        data.extend(1u32.to_be_bytes());
        data.extend(2u32.to_be_bytes());
        data.extend(8u16.to_be_bytes());
        data.extend(3u16.to_be_bytes());
        data.extend([0; 8]);
        if psb {
            data.extend(10u64.to_be_bytes());
            data.extend(2u64.to_be_bytes());
        } else {
            data.extend(6u32.to_be_bytes());
            data.extend(2u32.to_be_bytes());
        }
        data.extend((-1i16).to_be_bytes());
        data.extend(u16::from(psb).to_be_bytes());
        if psb {
            for _ in 0..4 { data.extend(3u32.to_be_bytes()); }
        }
        for plane in [[255,255], [0,255], [0,255], [255,0]] {
            if psb { data.push(1); }
            data.extend(plane);
        }
        fs::write(&path, data).unwrap();
        let v = version(&path).unwrap();
        let full = load(&v, 2048, 0, || false).unwrap();
        assert!(full.photo);
        assert_eq!(full.picture.unwrap().rgba, [255,0,0,255, 0,0,0,0]);
        let small = load(&v, 1, 0, || false).unwrap().picture.unwrap();
        assert_eq!(small.original, (2,1));
        assert_eq!(small.size, (1,1));
    }
}

#[test]
fn delimited_preview_uses_existing_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    fs::write(&path, "name,city\nAda,London\n").unwrap();
    let preview = load(&version(&path).unwrap(), 512, 0, || false).unwrap();
    assert!(matches!(preview.reading, Some(Reading::Plain(s)) if s.contains("London")));
}
