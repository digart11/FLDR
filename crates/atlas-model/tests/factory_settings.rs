use atlas_model::{
    places::{SidebarFeature, SidebarPreferences},
    profiles::Profile,
    settings::{PlacesLayout, Settings, Workspace},
};
use std::path::PathBuf;

#[test]
fn factory_defaults_and_reset_preserve_saved_user_data() {
    let factory = Settings::default();
    assert_eq!(factory.workspace(), Workspace::default());
    assert_eq!(Profile::new("Fixture").workspace, factory.workspace());
    assert_eq!(factory.file_selection_alpha(), 0.12);
    assert_eq!(factory.glass_opacity, 0.20);
    assert!(factory.comfortable_details_rows && factory.dim_inactive_panes);
    assert!(!factory.getting_started_seen);

    let mut saved: Settings = serde_json::from_str(
        r#"{
            "font_size": 17.0, "recent_folders": ["fixture"],
            "getting_started_seen": true,
            "window_geometry": {"x":0.0,"y":0.0,"width":640.0,"height":480.0,"maximized":false}
        }"#,
    )
    .unwrap();
    assert_eq!(saved.font_size, 17.0);
    assert!(!saved.comfortable_details_rows && !saved.dim_inactive_panes);
    assert_eq!(saved.glass_opacity, 0.80);

    let placement = saved.window_geometry.clone();
    saved.reset_preferences();
    assert_eq!(saved.workspace(), factory.workspace());
    assert_eq!(saved.glass_opacity, factory.glass_opacity);
    assert_eq!(saved.recent_folders, vec![PathBuf::from("fixture")]);
    assert_eq!(saved.window_geometry, placement);
    assert!(saved.getting_started_seen);
}

#[test]
fn existing_profiles_keep_defaults_for_omitted_workspace_fields() {
    let saved = r#"{"name":"Fixture","bookmarks":[],"tags":[]}"#;
    let profile: Profile = serde_json::from_str(saved).unwrap();
    assert_eq!(profile.workspace.font_size, 13.0);
    assert_eq!(profile.workspace.file_selection_opacity, 0.30);

    let saved = r#"{
        "name":"Fixture","bookmarks":[],"tags":[],
        "workspace":{"font_size":17.0}
    }"#;
    let profile: Profile = serde_json::from_str(saved).unwrap();
    assert_eq!(profile.workspace.font_size, 17.0);
    assert_eq!(profile.workspace.file_selection_opacity, 0.30);
}

#[test]
fn places_layout_and_cloud_aliases_round_trip_as_local_preferences() {
    let mut settings: Settings = serde_json::from_str("{}").unwrap();
    assert_eq!(settings.places_layout, PlacesLayout::List);
    settings.places_layout = PlacesLayout::Icons;
    let mut settings: Settings = serde_json::from_value(serde_json::to_value(settings).unwrap()).unwrap();
    assert_eq!(settings.places_layout, PlacesLayout::Icons);
    settings.reset_preferences();
    assert_eq!(settings.places_layout, PlacesLayout::List);

    let mut profile = Profile::new("Fixture");
    let mut sidebar = SidebarPreferences::default();
    sidebar.cloud_display_names.insert("remote:example".into(), "Cloud alias".into());
    profile.set_scoped::<SidebarFeature>(&sidebar);
    let profile: Profile = serde_json::from_value(serde_json::to_value(profile).unwrap()).unwrap();
    assert_eq!(profile.scoped::<SidebarFeature>().cloud_display_names, sidebar.cloud_display_names);
}
