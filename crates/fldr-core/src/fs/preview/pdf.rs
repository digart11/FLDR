#![allow(clippy::disallowed_methods)]
// reason: pdftoppm invocation + temp file cleanup run on blocking workers.

use std::path::Path;
use std::process::Command;

use fldr_model::preview_cache::PreviewResult;

use super::MAX_PDF_PREVIEW_EDGE;

pub fn preview_pdf_public(path: &Path) -> PreviewResult {
    // Windows ships a PDF renderer (Windows.Data.Pdf); use it so PDF preview
    // works out of the box. pdftoppm on PATH is only the fallback.
    #[cfg(windows)]
    {
        if super::is_cloud_placeholder(path) {
            return super::offline_preview();
        }
        let edge = MAX_PDF_PREVIEW_EDGE.parse().unwrap_or(1024);
        if let Ok(png) = fldr_win_space::pdf::render_first_page_png(path, edge) {
            let mut reader = image::ImageReader::new(std::io::Cursor::new(png));
            reader.set_format(image::ImageFormat::Png);
            if let Ok(img) = super::thumbnail::decode_raster(reader, false) {
                let rgba = img.into_rgba8();
                let (width, height) = rgba.dimensions();
                return PreviewResult::Pdf {
                    rgba: rgba.into_raw(),
                    width: width as usize,
                    height: height as usize,
                };
            }
        }
    }
    match crate::ext::registry::binary_path("pdftoppm") {
        Some(tool) => preview_pdf(path, &tool),
        None => PreviewResult::Error("PDF preview unavailable: pdftoppm not found".into()),
    }
}

pub fn preview_pdf_with_pdftoppm(path: &Path, pdftoppm: &Path) -> PreviewResult {
    preview_pdf(path, pdftoppm)
}

fn preview_pdf(path: &Path, pdftoppm: &Path) -> PreviewResult {
    if !pdftoppm.is_absolute() || !super::helper_input(path) {
        return PreviewResult::Error("PDF helper unavailable for this location".into());
    }
    let output_prefix =
        std::env::temp_dir().join(format!("fldr-pdf-preview-{}", uuid::Uuid::new_v4()));
    let png_path = output_prefix.with_extension("png");
    let mut cmd = Command::new(pdftoppm);
    cmd.args([
        "-f",
        "1",
        "-l",
        "1",
        "-scale-to",
        MAX_PDF_PREVIEW_EDGE,
        "-png",
        "-singlefile",
    ])
    .arg(path)
    .arg(&output_prefix);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = match super::run_file_helper(&mut cmd) {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return PreviewResult::Error("PDF preview unavailable: pdftoppm not found".to_string());
        }
        Err(e) => return PreviewResult::Error(format!("Could not start pdftoppm: {e}")),
    };
    if !output.success() {
        let _ = std::fs::remove_file(&png_path);
        return PreviewResult::Error(format!("Could not render PDF ({output})"));
    }
    let img = match super::helper_image(&png_path) {
        Ok(img) => img,
        Err(e) => {
            let _ = std::fs::remove_file(&png_path);
            return PreviewResult::Error(format!("Could not decode PDF preview: {e}"));
        }
    };
    let _ = std::fs::remove_file(&png_path);
    let rgba = img.into_rgba8();
    let (width, height) = rgba.dimensions();
    PreviewResult::Pdf {
        rgba: rgba.into_raw(),
        width: width as usize,
        height: height as usize,
    }
}
