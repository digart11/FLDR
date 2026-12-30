use std::path::Path;

use fldr_model::preview_cache::{MarkdownBlock, MdSpan, PreviewResult};

use super::text::highlight_code;

/// Only explicit user clicks on ordinary web links may leave a preview.
/// Validate the original spelling too, since URL parsers may repair input
/// which a platform launcher would interpret differently.
pub fn web_link(raw: &str) -> bool {
    if raw.contains('\\') || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once("://") else { return false };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !host.is_empty() && !host.contains('@') && url::Url::parse(raw).is_ok_and(|u| u.has_host())
}

pub(super) fn is_markdown_ext(ext: &str) -> bool {
    matches!(ext, "md" | "markdown" | "mdown" | "mkd")
}

pub(super) async fn preview_markdown(path: &Path) -> PreviewResult {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let ft = meta.file_type();
        if ft.is_fifo() || ft.is_socket() || ft.is_char_device() || ft.is_block_device() {
            return PreviewResult::Error(
                "Archivos especiales (FIFO, socket, dispositivo) no están soportados para previsualización"
                    .to_string(),
            );
        }
    }

    if !meta.is_file() {
        return PreviewResult::Error("Not a regular file".to_string());
    }

    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };

    let mut bytes = Vec::new();
    use tokio::io::AsyncReadExt;
    if let Err(e) = file
        .take(super::MAX_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
    {
        return PreviewResult::Error(e.to_string());
    }

    if bytes.len() > super::MAX_TEXT_BYTES {
        return PreviewResult::Binary { size: meta.len() };
    }
    match super::encoding::decode_text(&bytes, false) {
        Some((source, _)) => {
            let base_uri = path.parent().map_or_else(
                || "file://".to_string(),
                |parent| format!("file://{}/", parent.display()),
            );
            let blocks = parse_markdown(&source);
            PreviewResult::Markdown {
                blocks,
                source,
                base_uri,
            }
        }
        None => PreviewResult::Binary { size: meta.len() },
    }
}

pub(crate) fn parse_markdown(source: &str) -> Vec<MarkdownBlock> {
    use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

    #[allow(dead_code)]
    enum Ctx {
        None,
        Heading(u8),
        Para,
        Quote,
        Item { ordered: bool, depth: u8 },
        Code { lang: String, text: String },
    }

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TABLES);
    let parser = Parser::new_ext(source, opts);

    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut spans: Vec<MdSpan> = Vec::new();
    let mut strong = false;
    let mut emph = false;
    let mut link_url: Option<String> = None;
    let mut link_text = String::new();
    let mut ctx = Ctx::None;
    let mut list_stack: Vec<bool> = Vec::new();

    for ev in parser {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    ctx = Ctx::Heading(level as u8);
                    spans.clear();
                }
                Tag::Paragraph => {
                    ctx = Ctx::Para;
                    spans.clear();
                }
                Tag::BlockQuote(_) => {
                    ctx = Ctx::Quote;
                    spans.clear();
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(s) => s.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    ctx = Ctx::Code {
                        lang,
                        text: String::new(),
                    };
                }
                Tag::List(start) => list_stack.push(start.is_some()),
                Tag::Item => {
                    let ordered = list_stack.last().copied().unwrap_or(false);
                    let depth = list_stack.len().saturating_sub(1) as u8;
                    ctx = Ctx::Item { ordered, depth };
                    spans.clear();
                }
                Tag::Emphasis => emph = true,
                Tag::Strong => strong = true,
                Tag::Link { dest_url, .. } => {
                    link_url = Some(dest_url.to_string());
                    link_text.clear();
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Heading(_) => {
                    if let Ctx::Heading(level) = &ctx {
                        blocks.push(MarkdownBlock::Heading {
                            level: *level,
                            spans: std::mem::take(&mut spans),
                        });
                    }
                    ctx = Ctx::None;
                }
                TagEnd::Paragraph => {
                    blocks.push(MarkdownBlock::Paragraph {
                        spans: std::mem::take(&mut spans),
                    });
                    ctx = Ctx::None;
                }
                TagEnd::BlockQuote(_) => {
                    blocks.push(MarkdownBlock::Quote {
                        spans: std::mem::take(&mut spans),
                    });
                    ctx = Ctx::None;
                }
                TagEnd::CodeBlock => {
                    if let Ctx::Code { lang, text } = std::mem::replace(&mut ctx, Ctx::None) {
                        let lines = highlight_code(&text, &lang);
                        blocks.push(MarkdownBlock::Code { lang, lines });
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                }
                TagEnd::Item => {
                    if let Ctx::Item { ordered, depth } = &ctx {
                        blocks.push(MarkdownBlock::ListItem {
                            ordered: *ordered,
                            depth: *depth,
                            spans: std::mem::take(&mut spans),
                        });
                    }
                    ctx = Ctx::None;
                }
                TagEnd::Emphasis => emph = false,
                TagEnd::Strong => strong = false,
                TagEnd::Link => {
                    if let Some(url) = link_url.take() {
                        spans.push(MdSpan::Link {
                            text: std::mem::take(&mut link_text),
                            url,
                        });
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                if link_url.is_some() {
                    link_text.push_str(&t);
                } else if let Ctx::Code { text, .. } = &mut ctx {
                    text.push_str(&t);
                } else if strong {
                    spans.push(MdSpan::Strong(t.to_string()));
                } else if emph {
                    spans.push(MdSpan::Emphasis(t.to_string()));
                } else {
                    spans.push(MdSpan::Text(t.to_string()));
                }
            }
            Event::Code(t) => {
                if link_url.is_some() {
                    link_text.push_str(&t);
                } else {
                    spans.push(MdSpan::Code(t.to_string()));
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if link_url.is_some() {
                    link_text.push(' ');
                } else if let Ctx::Code { text, .. } = &mut ctx {
                    text.push('\n');
                } else {
                    spans.push(MdSpan::Text(" ".to_string()));
                }
            }
            Event::Rule => blocks.push(MarkdownBlock::Rule),
            _ => {}
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_links_require_an_explicit_web_origin() {
        assert!(web_link("https://example.org/docs?q=a%20b"));
        assert!(web_link("HTTP://localhost:8080/"));
        for blocked in ["", "file:///sample", "data:text/plain,x", "custom:open",
            "https:///path", "https://", "https://a@b/", "https://a\\b", "http://a\n",
            "https://a b/", "/docs", "//example.org"] {
            assert!(!web_link(blocked), "{blocked:?}");
        }
    }

    #[tokio::test]
    async fn test_preview_markdown_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("readme.md");
        tokio::fs::write(&path, b"# Hello World\n\nThis is markdown.")
            .await
            .unwrap();

        let res = preview_markdown(&path).await;
        match res {
            PreviewResult::Markdown { source, blocks, .. } => {
                assert!(source.contains("Hello World"));
                assert!(!blocks.is_empty());
            }
            other => panic!("Expected markdown preview, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_preview_markdown_fifo_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo_path = tmp.path().join("test_fifo.md");

        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status();
        if let Ok(st) = status {
            if st.success() {
                let preview_result = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    preview_markdown(&fifo_path),
                )
                .await;

                assert!(
                    preview_result.is_ok(),
                    "preview_markdown se bloqueó indefinidamente al leer un FIFO"
                );
                assert!(
                    matches!(preview_result.unwrap(), PreviewResult::Error(_)),
                    "preview_markdown no debe aceptar FIFOs"
                );
            }
        }
    }
}
