use std::path::PathBuf;

use fldr_model::app_state::BgResult;
use fldr_model::pane::TabId;
use fldr_model::preview_cache::{
    is_audio_ext, is_image_ext, DirPreviewEntry, PreviewResult, DIR_PREVIEW_LIMIT,
};

use super::markdown::{is_markdown_ext, parse_markdown};
use super::text::highlight_text;
use super::MAX_TEXT_BYTES;

pub async fn load_archive_preview(
    tab: TabId,
    archive: PathBuf,
    inner: PathBuf,
    tx: flume::Sender<BgResult>,
) {
    let ext = inner
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let result = {
        let inner2 = inner.clone();
        tokio::task::spawn_blocking(move || -> PreviewResult {
            if super::is_cloud_placeholder(&archive) {
                return super::offline_preview();
            }
            let provider = match crate::fs::archive::open_with(&archive, None) {
                Some(p) => p,
                None => return PreviewResult::Error("Formato de archivo no soportado".into()),
            };
            let reader = match provider.read_bytes(&inner2) {
                Ok(r) => r,
                Err(e) => return PreviewResult::Error(e.to_string()),
            };
            let cap = if matches!(ext.as_str(), "csv" | "tsv") {
                2 * 1024 * 1024
            } else if ext == "docx" {
                32 * 1024 * 1024
            } else if is_image_ext(&ext) {
                16 * 1024 * 1024
            } else {
                MAX_TEXT_BYTES
            };
            use std::io::Read as _;
            let mut buf = Vec::with_capacity(cap.min(1024 * 1024));
            if let Err(e) = reader.take(cap as u64 + 1).read_to_end(&mut buf) {
                return PreviewResult::Error(e.to_string());
            }
            let clipped = buf.len() > cap;
            if clipped && !matches!(ext.as_str(), "csv" | "tsv") {
                return PreviewResult::Error("Archive member exceeds preview limit".into());
            }
            buf.truncate(cap);
            bytes_to_preview(buf, &ext, clipped)
        })
        .await
        .unwrap_or_else(|e| PreviewResult::Error(e.to_string()))
    };

    let _ = tx.send(BgResult::PreviewReady {
        tab,
        path: inner,
        result,
    });
}

fn bytes_to_preview(bytes: Vec<u8>, ext: &str, clipped: bool) -> PreviewResult {
    if ext == "docx" {
        super::document::preview_docx_reader(std::io::Cursor::new(bytes), "")
    } else if matches!(ext, "csv" | "tsv") {
        crate::ext::runner::delimited_bytes(&bytes, if ext == "tsv" { b'\t' } else { b',' }, clipped)
    } else if is_image_ext(ext) {
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes));
        match reader.with_guessed_format().map_err(image::ImageError::from)
            .and_then(|reader| super::thumbnail::decode_raster(reader, true)) {
            Ok(img) => {
                let original_width = img.width() as usize;
                let original_height = img.height() as usize;
                let img =
                    img.thumbnail(super::MAX_IMAGE_PREVIEW_EDGE, super::MAX_IMAGE_PREVIEW_EDGE);
                let rgba = img.into_rgba8();
                let (width, height) = rgba.dimensions();
                PreviewResult::Image {
                    rgba: rgba.into_raw(),
                    width: width as usize,
                    height: height as usize,
                    original_width,
                    original_height,
                    exif: Vec::new(),
                }
            }
            Err(e) => PreviewResult::Error(e.to_string()),
        }
    } else if is_markdown_ext(ext) {
        if bytes.len() > MAX_TEXT_BYTES {
            return PreviewResult::Binary {
                size: bytes.len() as u64,
            };
        }
        match super::encoding::decode_text(&bytes, false) {
            Some((source, _)) => {
                let blocks = parse_markdown(&source);
                PreviewResult::Markdown {
                    blocks,
                    source,
                    base_uri: String::new(),
                }
            }
            None => PreviewResult::Binary {
                size: bytes.len() as u64,
            },
        }
    } else if ext == "pdf" || is_audio_ext(ext) {
        PreviewResult::Binary {
            size: bytes.len() as u64,
        }
    } else {
        if bytes.len() > MAX_TEXT_BYTES {
            return PreviewResult::Binary {
                size: bytes.len() as u64,
            };
        }
        match super::encoding::decode_text(&bytes, false) {
            Some((text, encoding)) => {
                let lines = highlight_text(&text, ext);
                PreviewResult::Text { lines, text, encoding }
            }
            None => PreviewResult::Binary {
                size: bytes.len() as u64,
            },
        }
    }
}

/// Listing preview for an archive file: root entries (dirs first) plus totals
/// over the whole tree, walked breadth-first with an entry budget.
pub(crate) fn preview_archive_listing(archive: &std::path::Path) -> PreviewResult {
    const WALK_BUDGET: usize = 20_000;
    if super::is_cloud_placeholder(archive) {
        return super::offline_preview();
    }
    let Some(provider) = crate::fs::archive::open(archive) else {
        return PreviewResult::Error("Unsupported archive format".into());
    };
    let root = match provider.list(std::path::Path::new("")) {
        Ok(entries) => entries,
        Err(e) => return PreviewResult::Error(e.to_string()),
    };
    let (mut total_count, mut total_size) = (0usize, 0u64);
    let mut queue: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
    for entry in &root {
        total_count += 1;
        total_size += entry.size().unwrap_or(0);
        if entry.kind() == fldr_model::file_entry::FileKind::Dir {
            queue.push_back(entry.path());
        }
    }
    while let Some(dir) = queue.pop_front() {
        if total_count >= WALK_BUDGET {
            break;
        }
        for entry in provider.list(&dir).unwrap_or_default() {
            total_count += 1;
            total_size += entry.size().unwrap_or(0);
            if entry.kind() == fldr_model::file_entry::FileKind::Dir {
                queue.push_back(entry.path());
            }
        }
    }
    let mut entries: Vec<DirPreviewEntry> = root
        .iter()
        .map(|entry| DirPreviewEntry {
            name: entry.name.to_string(),
            path: archive.join(entry.path()),
            is_dir: entry.kind() == fldr_model::file_entry::FileKind::Dir,
            size: entry.size(),
            extension: entry.extension().map(|e| e.to_lowercase().to_string()),
        })
        .collect();
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    entries.truncate(DIR_PREVIEW_LIMIT);
    PreviewResult::Dir {
        entries,
        total_count,
        total_size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_preview_uses_bounded_text_adapters() {
        let bytes: Vec<_> = "\u{feff}# Café".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert!(matches!(bytes_to_preview(bytes.clone(), "md", false),
            PreviewResult::Markdown { source, .. } if source == "# Café"));
        assert!(matches!(bytes_to_preview(bytes, "txt", false),
            PreviewResult::Text { text, encoding, .. } if text == "# Café" && encoding == "UTF-16 LE"));
        assert!(matches!(bytes_to_preview(b"abc\0".to_vec(), "txt", false), PreviewResult::Binary { .. }));
        assert!(matches!(bytes_to_preview(b"a,b\nx,caf\xc3".to_vec(), "csv", true),
            PreviewResult::Table { truncated: true, rows, .. } if rows[0][1] == "caf"));
    }
}
