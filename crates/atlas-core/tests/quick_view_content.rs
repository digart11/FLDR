use atlas_core::fs::preview::quick::{load, version, Reading};
use std::fs;

#[test]
fn syntax_markdown_encoding_and_binary_fallback() {
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in [
        ("sample.rs", b"fn main() {}\n".as_slice()),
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
            "sample.rs" => assert!(matches!(content.reading, Some(Reading::Code(ref tokens)) if !tokens.is_empty())),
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
    assert!(content.details.iter().any(|s| s.contains("640 × 480")));
    assert!(content.details.iter().any(|s| s == "4 layers"));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn delimited_preview_uses_existing_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    fs::write(&path, "name,city\nAda,London\n").unwrap();
    let preview = load(&version(&path).unwrap(), 512, 0, || false).unwrap();
    assert!(matches!(preview.reading, Some(Reading::Plain(s)) if s.contains("London")));
}
