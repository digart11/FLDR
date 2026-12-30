#![allow(clippy::disallowed_methods)]
// reason: preview functions run on blocking workers and must touch files.

use std::path::Path;

use fldr_model::preview_cache::PreviewResult;

pub(crate) fn image_file_to_preview(path: &Path) -> PreviewResult {
    match crate::fs::preview::helper_image(path) {
        Ok(img) => {
            let original_width = img.width() as usize;
            let original_height = img.height() as usize;
            let img = if img.width() > 1600 || img.height() > 1600 {
                img.thumbnail(1600, 1600)
            } else {
                img
            }.into_rgba8();
            let (width, height) = img.dimensions();
            PreviewResult::Image {
                rgba: img.into_raw(),
                width: width as usize,
                height: height as usize,
                original_width,
                original_height,
                exif: Vec::new(),
            }
        }
        Err(e) => PreviewResult::Error(e.to_string()),
    }
}

pub(crate) fn run_magick_preview(path: &Path, magick: &Path) -> PreviewResult {
    if !crate::fs::preview::helper_input(path) {
        return PreviewResult::Error("Image helper unavailable for this location".into());
    }
    let output =
        std::env::temp_dir().join(format!("fldr-magick-preview-{}.png", uuid::Uuid::new_v4()));
    let input = format!("{}[0]", path.to_string_lossy());
    let mut cmd = std::process::Command::new(magick);
    cmd.args([
        input.as_str(),
        "-flatten",
        "-resize",
        "1600x1600>",
        output.to_string_lossy().as_ref(),
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let ran = crate::fs::preview::run_file_helper(&mut cmd);
    let result = match ran {
        Ok(out) if out.success() => image_file_to_preview(&output),
        Ok(out) => PreviewResult::Error(format!("Image preview failed ({out})")),
        Err(e) => PreviewResult::Error(e.to_string()),
    };
    let _ = std::fs::remove_file(output);
    result
}
