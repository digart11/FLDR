//! Combined asset source: our embedded Phosphor icons (served under `icons/ph/…`)
//! plus everything `gpui-component` bundles (its own `IconName` SVGs, fonts, …).
//!
//! gpui renders `svg()` as an alpha mask tinted by the current `text_color`, and the
//! Phosphor SVGs use `fill="currentColor"`, so a single `svg().path("icons/ph/…")`
//! picks up whatever color we set on it.

use gpui::{AssetSource, Result, SharedString};
use std::borrow::Cow;

/// App asset source. Phosphor icons are embedded here; anything else delegates to the
/// `gpui-component` asset bundle so its built-in `IconName` set keeps working.
pub struct FldrAssets;

pub(crate) const VAULT_FOLDER_ART: &str = "illustrations/vault-folder-lock.png";

pub fn bundled_fonts() -> Vec<Cow<'static, [u8]>> {
    vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/geist/Geist-Variable.ttf")),
        Cow::Borrowed(include_bytes!(
            "../assets/fonts/geist/GeistMono-Variable.ttf"
        )),
    ]
}

macro_rules! phosphor_icons {
    ($($name:literal),* $(,)?) => {
        const PHOSPHOR_PATHS: &[&str] = &[$(concat!("icons/ph/", $name, ".svg")),*];
        /// Resolve an `icons/ph/<name>.svg` path to its embedded bytes.
        fn phosphor(path: &str) -> Option<&'static [u8]> {
            match path {
                $(
                    concat!("icons/ph/", $name, ".svg") => Some(include_bytes!(
                        concat!("../assets/icons/ph/", $name, ".svg")
                    )),
                )*
                _ => None,
            }
        }
    };
}


const QUICK_VIEW_ICONS: &[(&str, &[u8])] = &[
    ("icons/SMB.svg", include_bytes!("../assets/icons/SMB.svg")),
    ("icons/FTP.svg", include_bytes!("../assets/icons/FTP.svg")),
    ("icons/FTPS.svg", include_bytes!("../assets/icons/FTPS.svg")),
    ("icons/SFTP.svg", include_bytes!("../assets/icons/SFTP.svg")),
    ("icons/back-ten.svg", include_bytes!("../assets/icons/back-ten.svg")),
    ("icons/forward-ten.svg", include_bytes!("../assets/icons/forward-ten.svg")),
    ("icons/speaker.svg", include_bytes!("../assets/icons/speaker.svg")),
    ("icons/muted.svg", include_bytes!("../assets/icons/muted.svg")),
    ("icons/autoplay-on.svg", include_bytes!("../assets/icons/autoplay-on.svg")),
    ("icons/autoplay-off.svg", include_bytes!("../assets/icons/autoplay-off.svg")),
    ("icons/checkerboard.svg", include_bytes!("../assets/icons/checkerboard.svg")),
];

fn app_icon(path: &str) -> Option<&'static [u8]> {
    if let Some((_, bytes)) = QUICK_VIEW_ICONS.iter().find(|(name, _)| *name == path) {
        return Some(bytes);
    }
    match path {
        "icons/phone.svg" => Some(include_bytes!("../assets/icons/phone.svg")),
        "icons/folder-compare.svg" => Some(include_bytes!("../assets/icons/folder-compare.svg")),
        "icons/providers/dropbox.svg" => Some(include_bytes!("../assets/icons/providers/dropbox.svg")),
        "icons/providers/seafile.svg" => Some(include_bytes!("../assets/icons/providers/seafile.svg")),
        "icons/providers/google-drive.svg" => Some(include_bytes!("../assets/icons/providers/google-drive.svg")),
        "icons/providers/onedrive.svg" => Some(include_bytes!("../assets/icons/providers/onedrive.svg")),
        "icons/fileop-folder-size.svg" => Some(include_bytes!("../assets/icons/fileop-folder-size.svg")),
        VAULT_FOLDER_ART => Some(include_bytes!("../assets/illustrations/vault-folder-lock.png")),
        "icons/fldr-logo.png" => Some(include_bytes!("../../../FLDR-logo.png")),
        _ => None,
    }
}

phosphor_icons!(
    "check",
    "arrow-up-right",
    "info",
    "keyboard",
    "text-aa",
    "text-t",
    "gauge",
    "cursor-click",
    "drop",
    "magnifying-glass-plus",
    "sparkle",
    "app-window",
    "sliders-horizontal",
    "leaf",
    "arrows-vertical",
    "translate",
    "folder-open",
    "funnel",
    "house",
    "monitor",
    "file",
    "file-text",
    "download-simple",
    "image",
    "music-notes",
    "film-strip",
    "folder",
    "lock-simple",
    "cloud",
    "tag",
    "clock-counter-clockwise",
    "hard-drives",
    "hard-drive",
    "hard-drive-system",
    "usb",
    "bookmark-simple",
    "caret-down",
    "caret-right",
    "magnifying-glass",
    "trash",
    "globe-simple",
    "discord-logo",
    "lifebuoy",
    "terminal-window",
    "grid-four",
    "list-bullets",
    "list-dashes",
    "columns",
    "copy-simple",
    "scissors",
    "clipboard",
    // Palette engine: section/command icons + per-item buttons.
    "star",
    "star-fill",
    "plus",
    "lightning",
    "command",
    "gear",
    "palette",
    "user-switch",
    "puzzle-piece",
    "arrows-left-right",
    "split-horizontal",
    "split-vertical",
    "sidebar-simple",
    "eye",
    "pencil-simple",
    "arrow-counter-clockwise",
    "arrow-clockwise",
    "selection-all",
    "selection-inverse",
    "sort-ascending",
    "tree-structure",
    "git-branch",
    "x",
    "minus",
    "square",
    "arrow-left",
    "arrow-right",
    "arrow-up",
    "arrow-down",
    "tray-arrow-down",
);


impl AssetSource for FldrAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = phosphor(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        if let Some(bytes) = app_icon(path) {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        // CE constructs its on-demand registry from list(""). Every FLDR
        // asset must be enumerated as well as resolvable through load().
        let mut paths = gpui_component_assets::Assets.list(path)?;
        paths.extend(
            PHOSPHOR_PATHS
                .iter()
                .chain(QUICK_VIEW_ICONS.iter().map(|(name, _)| name))
                .chain(["icons/fldr-logo.png", "icons/fileop-folder-size.svg", "icons/folder-compare.svg", "icons/phone.svg", "icons/providers/dropbox.svg", "icons/providers/seafile.svg", "icons/providers/google-drive.svg", "icons/providers/onedrive.svg", VAULT_FOLDER_ART].iter())
                .filter(|name| name.starts_with(path))
                .map(|name| SharedString::from(*name)),
        );
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ce_registry_includes_every_embedded_fldr_resource() {
        let registry = gpui::AssetRegistry::from(FldrAssets);
        for path in PHOSPHOR_PATHS
            .iter()
            .chain(QUICK_VIEW_ICONS.iter().map(|(name, _)| name))
            .chain(["icons/fldr-logo.png", "icons/fileop-folder-size.svg", "icons/folder-compare.svg", "icons/phone.svg", "icons/providers/dropbox.svg", "icons/providers/seafile.svg", "icons/providers/google-drive.svg", "icons/providers/onedrive.svg", VAULT_FOLDER_ART].iter())
        {
            let bytes = registry
                .load(path)
                .unwrap_or_else(|| panic!("missing CE asset {path}"));
            assert!(!bytes.is_empty(), "empty asset {path}");
        }
        let listed = FldrAssets.list("icons/ph/").unwrap();
        assert_eq!(listed.len(), PHOSPHOR_PATHS.len());
        assert!(listed.iter().all(|name| name.starts_with("icons/ph/")));
    }
}
