use super::App;
use crate::dnd::windows::ole_clipboard as clip;
use fldr_model::app_state::BgResult;
use std::{io::{self, Write}, path::{Path, PathBuf}};

pub(crate) fn public_path(path: &Path) -> bool {
    path.is_absolute() && !fldr_model::location::is_network_root(path)
        && !fldr_core::vault::is_private_path(path)
        && !fldr_core::vault::live::is_private(path)
}

impl App {
    pub(super) fn local_clipboard_paths(&self, sequence: u32) -> Option<&[PathBuf]> {
        let c = self.state.ops.clipboard.as_ref()?;
        (sequence != 0 && c.system_sequence == Some(sequence) && c.archive_source.is_none()
            && c.remote_id.is_none()).then_some(c.paths.as_slice())
    }

    pub(crate) fn can_paste_shortcuts(&self) -> bool {
        if !self.state.active_tab_data().and_then(|t| t.location.fs_dir()).is_some_and(public_path) {
            return false;
        }
        let seq = clip::sequence();
        if seq == 0 || self.has_portable_clip() || self.net.has_clip_at(seq) {
            return false;
        }
        if let Some(paths) = self.local_clipboard_paths(seq) {
            return !paths.is_empty() && paths.iter().all(|p| public_path(p));
        }
        !self.state.ops.clipboard.as_ref().is_some_and(|c| c.remote_id.is_some()
            || (c.archive_source.is_some() && c.system_sequence == Some(seq)))
            && clip::has_file_format()
    }

    pub(super) fn paste_virtual_files(&mut self, dest: PathBuf, sequence: u32) {
        if !public_path(&dest) || sequence == 0 {
            self.toast_error(rust_i18n::t!("clipboard_unavailable").into_owned());
            return;
        }
        let tx = self.tx.clone();
        // A fresh STA keeps Shell dialogs and remote stream reads off the UI thread.
        if let Err(e) = std::thread::Builder::new().spawn(move || {
            let result = clip::paste_virtual_files(&dest, sequence).map_err(|e| e.to_string());
            let _ = tx.send(BgResult::VirtualPaste { dest, result });
        }) {
            self.toast_error(e.to_string());
        }
    }

    pub(super) fn paste_content(&mut self, dest: PathBuf, sequence: u32) {
        let tab = self.state.focused_tile;
        let unsupported = rust_i18n::t!("clipboard_unavailable").into_owned();
        if !public_path(&dest) || self.tab_data_for(tab).and_then(|t| t.location.fs_dir()) != Some(&dest)
            || sequence == 0 || clip::offers_files() || !clip::offers_content()
        {
            self.toast_error(unsupported);
            return;
        }
        let tx = self.tx.clone();
        self.rt.spawn_blocking(move || {
            let result = read_content(sequence).ok_or(unsupported)
                .and_then(|(ext, bytes)| save(&dest, ext, &bytes).map_err(|e| e.to_string()));
            let _ = tx.send(BgResult::ClipboardFile { tab, result });
        });
    }
}

fn read_content(sequence: u32) -> Option<(&'static str, Vec<u8>)> {
    if sequence != clip::sequence() || clip::offers_files() { return None; }
    let mut clipboard = arboard::Clipboard::new().ok()?;
    let content = if clip::offers_image() {
        let image = clipboard.get_image().ok()?;
        ("png", png(image.width, image.height, image.bytes.as_ref())?)
    } else {
        let text = clipboard.get_text().ok()?;
        if text.is_empty() { return None; }
        ("txt", text.into_bytes())
    };
    (sequence == clip::sequence()).then_some(content)
}

fn png(width: usize, height: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    if width.checked_mul(height)?.checked_mul(4)? != rgba.len() { return None; }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes).write_image(
        rgba, width.try_into().ok()?, height.try_into().ok()?, image::ExtendedColorType::Rgba8,
    ).ok()?;
    Some(bytes)
}

fn save(dest: &Path, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    if !public_path(dest) { return Err(io::ErrorKind::PermissionDenied.into()); }
    let stem = if ext == "png" { "Clipboard Image" } else { "Clipboard Text" };
    for n in 1..=u32::MAX {
        let name = if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") };
        let path = dest.join(name);
        let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        if let Err(e) = file.write_all(bytes).and_then(|_| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        return Ok(path);
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

#[test]
fn stage3_clipboard_content() {
    let dir = std::env::temp_dir().join(format!("fldr-clipboard-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let text = "雪 🦀 ñ\r\n";
    let one = save(&dir, "txt", text.as_bytes()).unwrap();
    let two = save(&dir, "txt", b"second").unwrap();
    assert_ne!(one, two);
    assert_eq!(std::fs::read_to_string(&one).unwrap(), text);
    let pixels = [8, 16, 32, 0, 255, 23, 0, 127];
    let image = save(&dir, "png", &png(2, 1, &pixels).unwrap()).unwrap();
    assert_eq!(image::open(&image).unwrap().to_rgba8().as_raw(), &pixels);
    assert!(save(&one, "txt", b"x").is_err());
    assert!(!public_path(&dir.join(".atlas-vault-secret")));
    assert!(!public_path(&dir.join("atlas-private-mounts")));
    for file in [one, two, image] { std::fs::remove_file(file).unwrap(); }
    std::fs::remove_dir(dir).unwrap();
}
