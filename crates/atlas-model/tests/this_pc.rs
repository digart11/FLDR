#![cfg(windows)]

use atlas_model::location::Location;
#[test]
fn pc_startup_and_history_survive_session_roundtrip() {
    let settings = atlas_model::settings::Settings {
        start_this_pc: true,
        ..Default::default()
    };
    let (state, _) = atlas_model::app_state::AppState::new(settings);
    let mut tab = state.active_tab_data().unwrap().clone();
    assert_eq!(tab.location, Location::ThisPc);
    tab.history.push(Location::Directory(r"C:\".into()));
    tab.history_forward.push(Location::ThisPc);
    let saved = serde_json::to_string(&tab).unwrap();
    let restored: atlas_model::pane::TabData = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored.location, Location::ThisPc);
    assert_eq!(restored.history, tab.history);
    assert_eq!(restored.history_forward, tab.history_forward);
}

#[test]
fn drive_roots_ascend_to_virtual_pc_and_shares_to_server() {
    for path in [r"C:\", r"Z:\", r"\\?\D:\"] {
        assert_eq!(
            Location::Directory(path.into()).ascend(),
            Some(Location::ThisPc)
        );
    }
    assert_eq!(
        Location::Directory(r"\\server\share\".into()).ascend(),
        Some(Location::NetworkServer("server".into()))
    );
    assert!(Location::ThisPc.fs_dir().is_none());
    assert!(Location::ThisPc.ascend().is_none());
}
