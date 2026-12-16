//! Bounded, in-memory Word text preview, also available without extensions.
use std::io::{Read, Seek};
use std::path::Path;

use atlas_model::preview_cache::PreviewResult;

const MAX_DOCUMENT_XML: u64 = 8 * 1024 * 1024;
const MAX_BLOCKS: usize = 200;

pub(crate) fn preview_docx(path: &Path) -> PreviewResult {
    match std::fs::File::open(path) {
        Ok(file) => preview_docx_reader(
            file,
            &path.file_stem().unwrap_or_default().to_string_lossy(),
        ),
        Err(error) => PreviewResult::Error(error.to_string()),
    }
}

pub(super) fn preview_docx_reader(reader: impl Read + Seek, title: &str) -> PreviewResult {
    match read_blocks(reader) {
        Ok(mut blocks) => {
            let truncated = blocks.len() > MAX_BLOCKS;
            blocks.truncate(MAX_BLOCKS);
            PreviewResult::Document {
                title: title.to_owned(),
                blocks,
                truncated,
            }
        }
        Err(error) => PreviewResult::Error(format!("DOCX: {error}")),
    }
}

fn read_xml(reader: impl Read + Seek) -> anyhow::Result<String> {
    let mut archive = zip::ZipArchive::new(reader)?;
    let entry = archive.by_name("word/document.xml")?;
    anyhow::ensure!(
        entry.size() <= MAX_DOCUMENT_XML,
        "document XML exceeds 8 MiB"
    );
    let mut bytes = Vec::new();
    entry.take(MAX_DOCUMENT_XML + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_DOCUMENT_XML,
        "document XML exceeds 8 MiB"
    );
    let xml = if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        anyhow::ensure!(bytes.len() % 2 == 0, "invalid UTF-16 XML");
        let little = bytes[0] == 0xff;
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| {
                if little {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        String::from_utf16(&units)?
    } else {
        String::from_utf8(bytes)?
    };
    Ok(xml)
}

/// Keep the inspector's short plain-text summary separate from Quick View.
/// Walk the main story once, including paragraphs inside content controls.
pub(super) fn quick_document(path: &Path) -> anyhow::Result<(String, bool)> {
    const LIMIT: usize = 512 * 1024;
    let xml = read_xml(std::fs::File::open(path)?)?;
    let doc = roxmltree::Document::parse_with_options(
        xml.trim_start_matches('\u{feff}'),
        roxmltree::ParsingOptions {
            nodes_limit: 250_000,
            ..Default::default()
        },
    )?;
    let mut output = String::new();
    let mut blocks = 0;
    let mut table_depth = 0;
    let mut header = false;
    let mut columns = 0;
    let mut paragraph = false;
    // Walk opening and closing tags without recursion on untrusted XML.
    let mut cursor = Some((doc.root_element(), true));
    while let Some((node, entering)) = cursor {
        cursor = if entering {
            Some(node.first_child().map_or((node, false), |child| (child, true)))
        } else if let Some(next) = node.next_sibling() {
            Some((next, true))
        } else {
            node.parent_element().map(|parent| (parent, false))
        };
        if !node.is_element() {
            continue;
        }
        if output.len() >= LIMIT || blocks >= 4000 {
            return Ok((output, true));
        }
        match (entering, node.tag_name().name()) {
            (true, "tbl") => {
                table_depth += 1;
                if table_depth == 1 {
                    // A merged first row can have fewer cells. Markdown drops
                    // surplus cells unless the header spans the widest row.
                    columns = node
                        .descendants()
                        .filter(|r| r.tag_name().name() == "tr")
                        .map(|r| r.children().filter(|c| c.tag_name().name() == "tc").count())
                        .max()
                        .unwrap_or(1)
                        .clamp(1, 256);
                    header = true;
                    output.push_str("\n\n");
                }
            }
            (false, "tbl") => {
                table_depth -= 1;
                if table_depth == 0 {
                    output.push('\n');
                }
            }
            (true, "tr") if table_depth == 1 => {
                output.push('|');
            }
            (true, "tc") if table_depth == 1 => {
                paragraph = false;
            }
            (false, "tc") if table_depth == 1 => output.push('|'),
            (false, "tr") if table_depth == 1 => {
                if header {
                    let filled = node
                        .children()
                        .filter(|c| c.tag_name().name() == "tc")
                        .count();
                    for _ in filled..columns {
                        output.push_str(" |");
                    }
                }
                output.push('\n');
                if header {
                    for _ in 0..columns {
                        output.push_str("|---");
                    }
                    output.push_str("|\n");
                    header = false;
                }
            }
            (true, "p") => {
                blocks += 1;
                if table_depth > 0 {
                    if paragraph {
                        output.push_str(" · ");
                    }
                    paragraph = true;
                    continue;
                }
                let Some(props) = node.children().find(|c| c.tag_name().name() == "pPr") else {
                    continue;
                };
                let style = props
                    .children()
                    .find(|c| c.tag_name().name() == "pStyle")
                    .and_then(|s| s.attributes().find(|a| a.name() == "val"))
                    .map(|a| a.value().to_ascii_lowercase())
                    .unwrap_or_default();
                if style == "title" || style.starts_with("heading") {
                    let level = style
                        .trim_start_matches("heading")
                        .trim()
                        .parse::<usize>()
                        .unwrap_or(1)
                        .clamp(1, 6);
                    output.push_str(&"#".repeat(level));
                    output.push(' ');
                } else if style.starts_with("list")
                    || props.children().any(|c| c.tag_name().name() == "numPr")
                {
                    output.push_str("- ");
                }
            }
            (false, "p") if table_depth == 0 => output.push_str("\n\n"),
            (true, "t") => {
                // Treat Word runs as literal text, never as Markdown links or HTML.
                for ch in node.text().unwrap_or_default().chars() {
                    if output.len() >= LIMIT {
                        return Ok((output, true));
                    }
                    if ch.is_ascii_punctuation() {
                        output.push('\\');
                    }
                    output.push(ch);
                }
            }
            (true, "tab") => output.push('\t'),
            (true, "br" | "cr") => output.push_str(if table_depth == 0 { "  \n" } else { " " }),
            (true, "noBreakHyphen") => output.push('‑'),
            _ => {}
        }
    }
    Ok((output, false))
}

fn read_blocks(reader: impl Read + Seek) -> anyhow::Result<Vec<String>> {
    let xml = read_xml(reader)?;
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}'))?;
    let mut blocks = Vec::new();
    for paragraph in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "p")
    {
        let mut text = String::new();
        for node in paragraph.descendants().filter(roxmltree::Node::is_element) {
            match node.tag_name().name() {
                "t" => text.push_str(node.text().unwrap_or_default()),
                "tab" => text.push('\t'),
                "br" | "cr" => text.push('\n'),
                _ => {}
            }
        }
        if !text.trim().is_empty() {
            blocks.push(text);
            if blocks.len() > MAX_BLOCKS {
                break;
            }
        }
    }
    Ok(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn docx(xml: &[u8]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(xml).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn quick_word_structure_and_long_body() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let body = format!(
            r#"<document><body>
            <p><pPr><pStyle val="Heading2"/></pPr><r><t>Section</t></r></p>
            <p><pPr><numPr/></pPr><hyperlink><r><t>Item</t></r></hyperlink></p>
            <tbl><tr><tc><p><t>A</t></p></tc><tc><p><t>B</t></p></tc></tr>
            <tr><tc><p><t>C</t></p></tc><tc><p><t>D</t></p></tc></tr></tbl>
            {}<p><t>End</t></p></body></document>"#,
            "<p><t>Body</t></p>".repeat(201)
        );
        std::fs::write(file.path(), docx(body.as_bytes())).unwrap();
        let (text, clipped) = quick_document(file.path()).unwrap();
        assert!(!clipped);
        assert!(text.starts_with("## Section\n\n- Item"));
        assert!(text.contains("|A|B|\n|---|---|\n|C|D|"));
        assert!(text.ends_with("End\n\n"));
    }

    #[tokio::test]
    async fn docx_loads_without_extension_registry() {
        let file = tempfile::Builder::new().suffix(".DOCX").tempfile().unwrap();
        let xml = br#"<w:document xmlns:w="urn:word"><w:body><w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>world &amp; &#xE9;</w:t><w:tab/><w:t>next</w:t></w:r></w:p></w:body></w:document>"#;
        std::fs::write(file.path(), docx(xml)).unwrap();
        let (tx, rx) = flume::unbounded();
        super::super::load_preview(
            atlas_model::layout_tree::TileId(1),
            file.path().to_path_buf(),
            tx,
        )
        .await;
        let atlas_model::app_state::BgResult::PreviewReady { result, .. } = rx.recv().unwrap()
        else {
            panic!("missing preview")
        };
        assert!(
            matches!(result, PreviewResult::Document { blocks, .. } if blocks == ["Hello world & é\tnext"])
        );
    }

    #[test]
    fn rejects_corrupt_and_oversized_documents() {
        assert!(matches!(
            preview_docx_reader(Cursor::new(b"invalid"), "bad"),
            PreviewResult::Error(_)
        ));
        let xml = vec![b' '; MAX_DOCUMENT_XML as usize + 1];
        assert!(matches!(
            preview_docx_reader(Cursor::new(docx(&xml)), "big"),
            PreviewResult::Error(_)
        ));
    }

    #[test]
    fn handles_utf16_and_limits_paragraphs() {
        let xml = format!("<document>{}</document>", "<p><t>Test</t></p>".repeat(201));
        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
        assert!(
            matches!(preview_docx_reader(Cursor::new(docx(&bytes)), "test"), PreviewResult::Document { blocks, truncated: true, .. } if blocks.len() == 200)
        );
    }

    #[tokio::test]
    async fn docx_inside_zip_uses_document_preview() {
        let inner = docx(br#"<document><p><t>Inside ZIP</t></p></document>"#);
        let file = tempfile::Builder::new().suffix(".zip").tempfile().unwrap();
        let mut writer = zip::ZipWriter::new(std::fs::File::create(file.path()).unwrap());
        writer
            .start_file("docs/sample.docx", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&inner).unwrap();
        writer.finish().unwrap();
        let (tx, rx) = flume::unbounded();
        super::super::load_archive_preview(
            atlas_model::layout_tree::TileId(2),
            file.path().to_path_buf(),
            "docs/sample.docx".into(),
            tx,
        )
        .await;
        let atlas_model::app_state::BgResult::PreviewReady { result, .. } = rx.recv().unwrap()
        else {
            panic!("missing preview")
        };
        assert!(
            matches!(result, PreviewResult::Document { blocks, .. } if blocks == ["Inside ZIP"])
        );
    }
}
