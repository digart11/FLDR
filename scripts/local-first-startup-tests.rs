//! Startup wiring guards. Run with rustc --test (no GPUI link required).
//! These complement the behavioral profile/path tests and runtime benchmark.
const STARTUP: &str = include_str!("../crates/fldr-ui/src/app/startup.rs");
const SIDEBAR: &str = include_str!("../crates/fldr-ui/src/ui/sidebar.rs");
const PATHS: &str = include_str!("../crates/fldr-core/src/fs/paths.rs");
const LIST: &str = include_str!("../crates/fldr-core/src/fs/list.rs");
const INDEX: &str = include_str!("../crates/fldr-core/src/fs/index.rs");

#[test]
fn no_automatic_wsl_discovery_or_process_launch() {
    for source in [STARTUP, SIDEBAR, PATHS, LIST, INDEX] {
        for forbidden in [
            "list_wsl_roots",
            "ensure_wsl_ready",
            "wsl.exe",
            "read_dir(WSL_LOCALHOST)",
        ] {
            assert!(
                !source.contains(forbidden),
                "automatic WSL path returned: {}",
                forbidden
            );
        }
    }
    assert!(!STARTUP.contains("ensure_linux_section"));
    assert!(SIDEBAR.contains("if section.kind == SectionKind::Linux {"));
    assert_eq!(SIDEBAR.matches("SectionKind::Linux => {}").count(), 2);
}

#[test]
fn startup_does_not_check_updates_or_launch_search_service() {
    for forbidden in [
        "check_for_update",
        "ensure_service_started",
        "find_search_service_exe",
        "Command::new",
    ] {
        assert!(
            !STARTUP.contains(forbidden),
            "startup action returned: {}",
            forbidden
        );
    }
    assert!(STARTUP.contains("goto_index: None"));
    for forbidden in ["NucleoPool::new", "build_index(", "build_goto_index("] {
        assert!(!STARTUP.contains(forbidden));
    }
    let actions = include_str!("../crates/fldr-ui/src/app/actions.rs");
    assert!(actions.contains("ensure_goto_index(self.goto_default_root(), false)"));
    let palette = include_str!("../crates/fldr-ui/src/ui/palette/specs.rs");
    assert!(palette.contains("build_goto_index("));
    assert!(palette.contains("build_index_scoped("));
    assert!(!STARTUP.contains("build_warm_navigation_index"));
}

#[test]
fn profile_search_is_retired_only_after_the_switch_is_accepted() {
    let profiles = include_str!("../crates/fldr-ui/src/app/profiles.rs");
    let switch = profiles.split_once("fn switch_profile(").unwrap().1
        .split_once("fn create_profile(").unwrap().0;
    let reset = switch.find("self.invalidate_search_context()").unwrap();
    assert!(switch.find("self.close_native_vault(false)").unwrap() < reset);
    assert!(reset < switch.find("self.state.profiles.active_idx = idx").unwrap());
    let invalidate = profiles.split_once("fn invalidate_search_context(").unwrap().1
        .split_once("fn switch_profile(").unwrap().0;
    for field in ["goto_index", "goto_service_cache", "goto_service_inflight", "goto_service_failed"] {
        assert!(invalidate.contains(&format!("self.{} = None", field)), "stale {}", field);
    }
    assert!(invalidate.contains("self.goto_snapshot.invalidate("));
    assert!(invalidate.contains("self.content_cancel.take()"));
    assert!(invalidate.contains("self.content_results.clear()"));
}

#[test]
fn pending_closes_and_filter_inputs_cannot_cross_profile_trees() {
    let profiles = include_str!("../crates/fldr-ui/src/app/profiles.rs");
    let switch = profiles.split_once("fn switch_profile(").unwrap().1
        .split_once("fn create_profile(").unwrap().0;
    let finish = switch.find("self.finish_pending_pane_closes()").unwrap();
    assert!(switch.find("self.close_native_vault(false)").unwrap() < finish);
    assert!(finish < switch.find("leaving.tree =").unwrap());
    let swap = switch.find("self.state.pane_tree = new_tree").unwrap();
    for field in ["search_inputs", "type_filters", "size_filters", "tree_loading",
        "view_selection_pending", "view_scroll_pending"] {
        assert!(switch.find(&format!("self.{}.clear()", field)).unwrap() < swap);
    }
}

#[test]
fn no_entitlement_or_usage_refresh() {
    assert!(!STARTUP.contains("fldr_core::usage::preload"));
    assert!(!STARTUP.contains("fldr_core::license::refresh"));
}

#[test]
fn remote_connections_are_not_initialized_at_startup() {
    assert!(!STARTUP.contains("load_cloud_remotes()"));
    assert!(!STARTUP.contains("fldr_core::cloud::spawn"));
    for command in [
        "CloudCmd::Mount",
        "CloudCmd::Warmup",
        "spawn_list_remote",
        "navigate_remote",
    ] {
        assert!(!STARTUP.contains(command));
    }
    let cloud = include_str!("../crates/fldr-ui/src/app/cloud.rs");
    assert!(cloud.contains("CloudCmd::Mount { id }"));
    assert!(cloud.contains("fn navigate_remote"));
}

#[test]
fn startup_keeps_extension_archive_theme_and_shell_setup() {
    let sync = include_str!("../crates/fldr-ui/src/app/fs_sync.rs");
    assert!(sync.contains("fs::archive::open"));
    assert!(sync.contains("watch_pane_path"));
    assert!(STARTUP.contains("load_visible_restored_tabs"));
    let ext = include_str!("../crates/fldr-ui/src/app/ext.rs");
    assert!(ext.contains("Registry::load"));
    for required in [
        "ensure_bundled",
        "IconThemeIndex",
        "shell_menu::spawn",
        "setup_dnd",
        "load_profiles",
    ] {
        assert!(
            STARTUP.contains(required),
            "unrelated startup setup removed: {}",
            required
        );
    }
}
