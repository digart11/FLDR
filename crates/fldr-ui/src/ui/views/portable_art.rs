//! Device labels never enter filesystem icon or preview requests.
use super::grid_dg;
use crate::{
    app::App,
    ui::{file_icons::IconTexture, icons, thumbs},
};
use fldr_model::{file_entry::FileKind, pane::TabId, preview_cache};
use fldr_win_space::portable::Object;
use gpui::{canvas, div, img, prelude::*, px, AnyElement, Entity, Hsla, ObjectFit, RenderImage};
use gpui_component::{ElementExt, Theme};
use std::{path::PathBuf, sync::Arc};

pub(super) fn selection(app: &App, pane: TabId, theme: &Theme) -> (Hsla, Hsla) {
    let (accent, preferred) = app.selection_colors(
        pane,
        theme.accent,
        theme.accent_foreground,
        theme.foreground,
        theme.muted_foreground,
    );
    let fill = app.file_selection_background(accent);
    (
        fill,
        app.selection_surface(pane, theme)
            .foreground(fill, preferred),
    )
}

/// Only a short type suffix can become an association query. A dotfile,
/// malformed suffix or missing extension gets the generic file artwork.
fn extension(name: &str) -> &str {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return "";
    };
    if stem.is_empty()
        || ext.len() > 32
        || !ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'_'))
    {
        return "";
    }
    ext
}

fn preview_type(name: &str) -> bool {
    let ext = extension(name).to_ascii_lowercase();
    preview_cache::is_image_ext(&ext)
        || preview_cache::is_audio_ext(&ext)
        || matches!(ext.as_str(), "heic" | "heif")
        || grid_dg::is_windows_shell_thumbnail_ext(&ext)
}

/// Like local Grid, request media previews only in the thumbnail view.
/// Compact rows always show type icons. WPD supplies the bytes separately.
pub(super) fn wants_thumbnail(object: &Object, grid: bool) -> bool {
    grid && !object.folder && !object.storage && preview_type(&object.name)
}

/// The slot is in zoomed logical pixels. Keep the label stationary when the
/// icon or preview arrives, and use the same frame and sizing as local Grid.
pub(super) fn artwork(
    app: &App,
    view: &Entity<App>,
    object: &Object,
    grid: bool,
    tile: f32,
    thumbnail: Option<&Arc<RenderImage>>,
) -> AnyElement {
    let zoom = app.state.settings.global_zoom;
    let slot = if grid {
        tile * grid_dg::GRID_ICON_AREA
    } else {
        17. * zoom
    };
    let folder = object.folder || object.storage;
    if let Some(texture) = thumbnail.filter(|_| grid && !folder) {
        let texture = texture.clone();
        return canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let hovered = bounds.contains(&window.mouse_position());
                thumbs::paint_thumbnail_state(
                    window,
                    cx,
                    &texture,
                    bounds.center(),
                    slot,
                    slot,
                    hovered,
                );
            },
        )
        .size(px(slot))
        .flex_none()
        .into_any_element();
    }

    let kind = if folder {
        FileKind::Dir
    } else {
        FileKind::File
    };
    let ext = (!folder).then(|| extension(&object.name).to_ascii_lowercase());
    let native = app.native_file_icons();
    let mut area = div()
        .size(px(slot))
        .flex_none()
        .flex()
        .items_center()
        .justify_center();
    let texture = if native {
        // Separate bounded keys prevent a generic EXE icon from replacing
        // local artwork extracted from an actual executable.
        let key = PathBuf::from(match &ext {
            None => "__fldr_grid__wpd_folder".to_owned(),
            Some(ext) => format!("__fldr_grid__wpd_file.{ext}"),
        });
        if !app.shell_icons.contains_key(&key) {
            let view = view.clone();
            let ext = ext.clone();
            let request = key.clone();
            area = area.on_prepaint_child(move |_, _, cx| {
                view.update(cx, |app, _| app.request_shell_association(request, ext));
            });
        }
        app.shell_icons.get(&key).cloned().flatten()
    } else {
        let mut key = crate::icon_theme::icon_key(&kind, ext.as_deref());
        if let Some(theme) = &app.icon_theme {
            if !folder && theme.svg_for_ext(&key).is_none() {
                key.clear();
            }
            if !app.icon_cache.contains_key(&key) {
                let view = view.clone();
                let request = key.clone();
                area = area.on_prepaint_child(move |_, _, cx| {
                    view.update(cx, |app, _| app.request_icon(request));
                });
            }
        }
        app.multi_res_icon(&key)
    };
    if let Some(texture) = texture {
        let side = if grid {
            tile * grid_dg::GRID_TEXTURE_ICON_MAX
        } else {
            slot
        };
        let texture = if native && grid {
            IconTexture::NativeGrid(texture).for_size(side)
        } else {
            texture.for_size(side)
        };
        let fit = if native && grid {
            ObjectFit::ScaleDown
        } else {
            ObjectFit::Contain
        };
        area.child(img(texture).size(px(side)).object_fit(fit))
            .into_any_element()
    } else {
        // file_type_icon takes unscaled rem units.
        let side = if grid {
            tile * grid_dg::GRID_BUILTIN_ICON / zoom
        } else {
            17.
        };
        area.child(icons::file_type_icon(&kind, ext.as_deref(), side))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_artwork_uses_only_type_suffixes() {
        assert_eq!(extension("東京 1.JPEG"), "JPEG");
        assert_eq!(extension("archive.tar.gz"), "gz");
        for name in [
            ".profile",
            "a.",
            "file.jpg:stream",
            r"name.x\y",
            "name.a/b",
            "a.\0",
        ] {
            assert_eq!(extension(name), "");
        }
    }

    #[test]
    fn portable_artwork_recognizes_camera_and_media_formats() {
        for name in ["IMG.HEIC", "DSC.dng", "Photo.JpG", "VID.MP4", "song.flac"] {
            assert!(preview_type(name));
        }
        for name in ["DCIM", "photo.jpg.lnk", ".mp4", "program.exe"] {
            assert!(!preview_type(name));
        }
    }
}
