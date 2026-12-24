//! PLACES edits only profile references, never filesystem objects.
use crate::app::App;
use fldr_model::places::{Place, PlaceEdit, PlaceTarget, Places, PlacesFeature};
use gpui::{Context, Entity, Window};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use std::path::PathBuf;

pub(crate) fn defaults() -> Vec<Place> {
    let mut entries: Vec<_> = [
        #[cfg(not(windows))]
        ("house", "sidebar_home", dirs::home_dir()),
        ("monitor", "sidebar_desktop", dirs::desktop_dir()),
        ("file-text", "sidebar_documents", dirs::document_dir()),
        ("download-simple", "sidebar_downloads", dirs::download_dir()),
        ("image", "sidebar_pictures", dirs::picture_dir()),
        ("music-notes", "sidebar_music", dirs::audio_dir()),
        ("film-strip", "sidebar_videos", dirs::video_dir()),
    ]
    .into_iter()
    .filter_map(|(icon, label, path)| {
        path.map(|path| Place {
            label: rust_i18n::t!(label).to_string(),
            target: PlaceTarget::Folder(path),
            icon: icon.into(),
            hidden: false,
        })
    })
    .collect();
    #[cfg(windows)]
    entries.insert(0, this_pc());
    entries.push(Place {
        label: rust_i18n::t!("sidebar_recycle_bin").to_string(),
        target: PlaceTarget::RecycleBin,
        icon: "trash".into(),
        hidden: false,
    });
    entries
}

#[cfg(windows)]
fn this_pc() -> Place {
    Place {
        label: rust_i18n::t!("this_pc").to_string(),
        target: PlaceTarget::ThisPc,
        icon: "monitor".into(),
        hidden: false,
    }
}

pub(crate) fn entries(app: &App) -> Vec<Place> {
    let mut entries = app.state.profiles.active().scoped::<PlacesFeature>().resolved(defaults());
    #[cfg(windows)]
    for entry in &mut entries {
        let legacy_home = entry.icon == "house" && matches!(&entry.target,
            PlaceTarget::Folder(path) if Some(path) == dirs::home_dir().as_ref());
        if legacy_home || entry.target == PlaceTarget::ThisPc {
            *entry = Place { hidden: entry.hidden, ..this_pc() };
        }
    }
    entries
}

pub(crate) fn rows(app: &App) -> Vec<(Place, bool)> {
    let saved = entries(app);
    #[cfg(windows)]
    let discovered = {
        let preferences = app.state.profiles.active().scoped::<fldr_model::places::SidebarFeature>();
        provider_rows(&saved, &app.discovered_places, &preferences.hidden_provider_folders)
    };
    #[cfg(not(windows))]
    let discovered = Vec::new();
    saved.into_iter().map(|entry| (entry, false)).chain(discovered).collect()
}

#[cfg(windows)]
fn provider_rows(
    saved: &[Place],
    discovered: &[Place],
    hidden: &std::collections::BTreeSet<String>,
) -> Vec<(Place, bool)> {
    // Include hidden manual entries in the duplicate check. A late discovery
    // must never make a reference visible again after the user hid it.
    let mut seen: std::collections::HashSet<_> = saved.iter().filter_map(Place::key).collect();
    discovered.iter()
        .filter(|entry| entry.icon != "globe-simple" && entry.key().is_some_and(|key| {
            !hidden.contains(&key) && seen.insert(key)
        }))
        .cloned()
        .map(|entry| (entry, true))
        .collect()
}

#[cfg(windows)]
#[test]
fn provider_rows_respect_current_profile_after_a_late_refresh() {
    let dropbox = Place {
        target: PlaceTarget::Folder(r"D:\Dropbox".into()),
        label: "Dropbox".into(),
        icon: "dropbox".into(),
        hidden: false,
    };
    let seafile = Place {
        target: PlaceTarget::Folder(r"D:\Library".into()),
        label: "Library".into(),
        icon: "seafile".into(),
        hidden: false,
    };
    let discovered = [dropbox.clone(), seafile.clone()];
    let hidden = [dropbox.key().unwrap()].into_iter().collect();
    assert_eq!(provider_rows(&[], &discovered, &hidden), [(seafile.clone(), true)]);
    let manual = Place { target: PlaceTarget::Folder("d:/dropbox/".into()), hidden: true, ..dropbox };
    assert_eq!(provider_rows(&[manual], &discovered, &Default::default()), [(seafile, true)]);
    assert_eq!(provider_rows(&[], &discovered, &Default::default()).len(), 2);
}

pub(crate) fn icon(entry: &Place) -> &'static str {
    match entry.icon.as_str() {
        "house" => "house",
        "monitor" => "monitor",
        "file-text" => "file-text",
        "download-simple" => "download-simple",
        "image" => "image",
        "music-notes" => "music-notes",
        "film-strip" => "film-strip",
        "trash" => "trash",
        "cloud" => "cloud",
        "dropbox" => "dropbox",
        "seafile" => "seafile",
        "onedrive" => "onedrive",
        "google-drive" => "google-drive",
        "globe-simple" => "globe-simple",
        _ => "folder",
    }
}

pub(crate) fn cloud_label(entry: &Place, app: &App) -> Option<super::sidebar_network::CloudLabel> {
    let provider = entry.cloud_provider()?;
    let key = format!("sync:{}:{}", entry.icon, entry.key()?);
    Some(super::sidebar_network::CloudLabel::new(app, key, &entry.label, provider))
}

impl App {
    #[cfg(windows)]
    pub(crate) fn refresh_discovered_places(&mut self, cx: &mut Context<Self>) {
        if self.places_refresh_pending || !std::mem::take(&mut self.places_refresh_requested) {
            return;
        }
        self.places_refresh_pending = true;
        let discovery = self.rt.spawn_blocking(fldr_core::fs::windows_places::discover);
        cx.spawn(async move |this, cx| {
            let result = discovery.await;
            let _ = this.update(cx, |this, cx| {
                this.places_refresh_pending = false;
                // Publish usable additions before starting the coalesced follow-up.
                // That worker may fail even when this scan found a valid root.
                let queued = this.places_refresh_requested;
                match result {
                    Ok(snapshot) => {
                        if snapshot.apply(&mut this.discovered_places, queued) {
                            cx.notify();
                        }
                    }
                    Err(error) => tracing::warn!(%error, "Places discovery worker failed"),
                }
                if queued {
                    this.refresh_discovered_places(cx);
                }
            });
        }).detach();
    }

    pub(crate) fn add_place(&mut self, path: PathBuf) {
        let label = path.file_name().map_or_else(
            || path.to_string_lossy().into_owned(),
            |s| s.to_string_lossy().into_owned(),
        );
        let mut places = Places { entries: Some(entries(self)) };
        if places.add(
            defaults(),
            Place {
                label,
                target: PlaceTarget::Folder(path),
                icon: "folder".into(),
                hidden: false,
            },
        ) {
            self.state
                .profiles
                .active_mut()
                .set_scoped::<PlacesFeature>(&places);
            self.save();
        }
    }

    fn edit_place(&mut self, key: &str, edit: PlaceEdit) {
        self.delete_owner = fldr_model::places::DeleteOwner::SidebarReference;
        let mut places = Places { entries: Some(entries(self)) };
        places.edit(defaults(), key, edit);
        self.state
            .profiles
            .active_mut()
            .set_scoped::<PlacesFeature>(&places);
        self.save();
    }
}

pub(crate) fn menu_for_entry(
    mut menu: PopupMenu,
    app: &Entity<App>,
    key: String,
    hidden: bool,
) -> PopupMenu {
    for (label, edit) in [
        ("Remove from Places", PlaceEdit::Remove),
        (
            if hidden {
                "Show in Places"
            } else {
                "Hide from Places"
            },
            PlaceEdit::ToggleHidden,
        ),
        ("Move Up", PlaceEdit::MoveUp),
        ("Move Down", PlaceEdit::MoveDown),
    ] {
        let app = app.clone();
        let key = key.clone();
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
            app.update(cx, |app, cx| {
                app.edit_place(&key, edit);
                cx.notify();
            });
        }));
    }
    menu
}

pub(crate) fn customize_menu(
    mut menu: PopupMenu,
    app: &Entity<App>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    use fldr_model::settings::PlacesLayout;

    for (label, layout) in [
        ("View as List", PlacesLayout::List),
        ("View as Icons", PlacesLayout::Icons),
    ] {
        let app = app.clone();
        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
            app.update(cx, |app, cx| {
                app.state.settings.places_layout = layout;
                app.save();
                cx.notify();
            });
        }));
    }
    menu = menu.separator();

    if let Some(path) = app
        .read(cx)
        .state
        .active_tab_data()
        .and_then(|tab| tab.location.fs_dir())
        .map(std::path::Path::to_path_buf)
    {
        let app = app.clone();
        menu = menu.item(PopupMenuItem::new("Add Current Folder to Places").on_click(
            move |_, _, cx| {
                app.update(cx, |app, cx| {
                    app.add_place(path.clone());
                    cx.notify();
                });
            },
        ));
    }
    for entry in entries(app.read(cx)) {
        let Some(key) = entry.key() else {
            continue;
        };
        let app = app.clone();
        let label = format!(
            "{}{}",
            entry.label,
            if entry.hidden { " (hidden)" } else { "" }
        );
        menu = menu.submenu(label, window, cx, move |menu, _, _| {
            menu_for_entry(menu, &app, key.clone(), entry.hidden)
        });
    }
    let app = app.clone();
    menu.separator().submenu(
        "Restore Default Places...",
        window,
        cx,
        move |menu, _, _| {
            let app = app.clone();
            menu.item(
                PopupMenuItem::new("Confirm: replace customized Places").on_click(
                    move |_, _, cx| {
                        app.update(cx, |app, cx| {
                            app.delete_owner = fldr_model::places::DeleteOwner::SidebarReference;
                            let mut places = Places::default();
                            places.restore(true);
                            app.state
                                .profiles
                                .active_mut()
                                .set_scoped::<PlacesFeature>(&places);
                            app.save();
                            cx.notify();
                        });
                    },
                ),
            )
        },
    )
}
