//! Per-palette `PaletteSpec` builders.

use super::{
    FooterHint, FooterSpec, ItemButton, PaletteItem, PaletteKind, PaletteSection, PaletteSpec,
    ShortcutHint,
};
use crate::app::App;
use crate::input::action::Action;
use crate::ui::icons::FldrIcon;
use fldr_core::search::navigation::{filename_match_quality, match_path_tokens, path_noise};
use fldr_model::pane::PaneId;
use fldr_model::settings::ViewMode;
use gpui::prelude::*;
use gpui::{div, px, AnyElement, Context, MouseButton};
use gpui_component::ActiveTheme;
use std::path::PathBuf;

/// How many local matches to include in each query's snapshot.
const GOTO_LIMIT: usize = 100;
/// Rank the full candidate window but construct widgets for one page only.
const GOTO_PAGE: usize = 40;
#[cfg(not(windows))]
const GOTO_SECTION_LIMIT: usize = 25;
/// Per-category cap for the goto's empty-query home sections.
const GOTO_HOME_LIMIT: usize = 8;

/// Results are published together once matching sources have answered. Keeping
/// the ranked entries also freezes category order and keyboard row positions.
#[derive(Default)]
pub(crate) struct GotoSnapshot {
    key: Option<(String, PathBuf, bool, bool)>,
    catalog_revision: u64,
    here: bool,
    page: usize,
    // Larger candidate windows may reorder ties. Remember which identities
    // actually appeared on earlier pages, not just a numerical offset.
    seen: Vec<Vec<PathBuf>>,
    more: bool,
    refreshing: bool,
    pub(super) anchor: Option<PathBuf>,
    pub(super) restore_anchor: bool,
    #[cfg(windows)]
    refresh_after: Option<std::time::Instant>,
    #[cfg(windows)]
    requested_revision: Option<u64>,
    results: Option<(Vec<fldr_core::search::nucleo_pool::IndexEntry>, bool)>,
}

impl GotoSnapshot {
    fn prepare(&mut self, query: &str, root: &std::path::Path, scoped: bool, show_hidden: bool) {
        let key = (query.to_owned(), root.to_path_buf(), scoped, show_hidden);
        if self.key.as_ref() != Some(&key) {
            let here = self.here;
            *self = Self { key: Some(key), here, ..Default::default() };
        }
    }

    /// Retire the published page and its asynchronous service producer
    /// together, even if the next query and root are identical.
    pub(crate) fn invalidate(&mut self, generation: &std::sync::atomic::AtomicU64) {
        generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self = Self::default();
    }

    // A notify wakes the maintenance task itself. Request one frame per
    // new revision, then let rendering retire the old query and its worker.
    #[cfg(windows)]
    pub(crate) fn request_catalog_frame(&mut self, revision: u64) -> bool {
        if self.key.is_none() || self.catalog_revision == revision
            || self.requested_revision == Some(revision)
        {
            return false;
        }
        self.requested_revision = Some(revision);
        true
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.results.is_none() || self.refreshing
    }

    fn window_limit(&self) -> usize {
        (self.page + 1).saturating_mul(GOTO_PAGE).saturating_add(1)
    }

    fn move_page(&mut self, next: bool) -> bool {
        if next {
            if !self.more { return false; }
            let Some((entries, _)) = self.results.as_ref() else { return false };
            self.seen.push(entries.iter().map(|e| e.path.clone()).collect());
        } else if self.seen.pop().is_none() {
            return false;
        }
        self.page = self.seen.len();
        self.anchor = None;
        self.restore_anchor = false;
        self.results = None;
        self.refreshing = false;
        self.more = false;
        true
    }

    fn publish_page(&mut self, entries: &[fldr_core::search::nucleo_pool::IndexEntry], order: Vec<usize>) {
        let seen: std::collections::HashSet<_> = self.seen.iter().flatten().collect();
        let mut unseen = order.into_iter().filter(|&idx| !seen.contains(&entries[idx].path));
        let page = unseen.by_ref().take(GOTO_PAGE).map(|idx| entries[idx].clone()).collect();
        self.more = unseen.next().is_some();
        self.publish(page, false);
    }

    #[cfg(windows)]
    pub(crate) fn refresh_delay(&self, revision: u64) -> Option<std::time::Duration> {
        if self.key.is_none() || self.catalog_revision == revision
            || self.requested_revision == Some(revision) || self.is_pending() {
            return None;
        }
        self.refresh_after.map(|due| due.saturating_duration_since(std::time::Instant::now()))
    }

    #[cfg(windows)]
    fn consume_revision(&mut self, revision: u64) {
        self.catalog_revision = revision;
        self.requested_revision = None;
        // Collapse a burst into the last committed generation. A sufficiently
        // quiet palette has no timer, and never interrupts an in-flight query.
        self.refresh_after = Some(std::time::Instant::now() + std::time::Duration::from_millis(240));
    }

    fn publish(
        &mut self,
        entries: Vec<fldr_core::search::nucleo_pool::IndexEntry>,
        files_first: bool,
    ) {
        if self.is_pending() {
            self.restore_anchor = self.results.is_some() && self.anchor.is_some();
            self.results = Some((entries, files_first));
            self.refreshing = false;
        }
    }
}

/// One command-palette entry: a stable id (for pinning), display strings, and
/// both the runtime `Action` to run and the gpui action whose live keybinding
/// is shown as the shortcut badge.
struct CommandDef {
    id: String,
    title: String,
    description: std::borrow::Cow<'static, str>,
    icon: FldrIcon,
    action: Action,
    aliases: Vec<String>,
}

impl CommandDef {
    fn new(
        id: &str,
        title: impl Into<String>,
        description: impl Into<std::borrow::Cow<'static, str>>,
        icon: FldrIcon,
        action: Action,
    ) -> Self {
        let raw_title = title.into();
        let (title, keywords) = raw_title.split_once('^').unwrap_or((&raw_title, ""));
        Self {
            id: id.to_string(),
            title: title.trim().to_owned(),
            description: description.into(),
            icon,
            action,
            aliases: keywords.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
        }
    }

    fn with_aliases(mut self, aliases: &[&'static str]) -> Self {
        self.aliases.extend(aliases.iter().map(|alias| (*alias).to_owned()));
        self
    }

    /// Convert into a palette row: star button pins/unpins, badge shows the
    /// live keybinding for the associated gpui action.
    fn item(
        &self,
        pinned: bool,
        shortcut: Option<gpui::Keystroke>,
        recording: bool,
    ) -> PaletteItem {
        let mut item = PaletteItem::new(self.title.clone(), self.action.clone());
        item.icon = Some(self.icon);
        if !self.description.is_empty() {
            item.description = Some(self.description.clone().into());
        }
        if crate::input::commands::command_remappable(&self.id) {
            item.shortcuts.push(ShortcutHint::CommandShortcut {
                command_id: self.id.clone(),
                key: shortcut,
                recording,
            });
        }
        item.buttons.push(ItemButton {
            id: "pin",
            icon: if pinned {
                FldrIcon::StarFill
            } else {
                FldrIcon::Star
            },
            tooltip: if pinned {
                rust_i18n::t!("palette_unpin_quick").into()
            } else {
                rust_i18n::t!("palette_pin_quick").into()
            },
            active: pinned,
            action: Action::ToggleCommandPin(self.id.clone()),
            closes_palette: false,
        });
        item
    }
}

impl App {
    pub(crate) fn pinned_header_commands(&self, cx: &gpui::App) -> Vec<(String, String, FldrIcon)> {
        if self.state.profiles.active().pinned_commands.is_empty() { return Vec::new(); }
        let groups = self.command_groups(cx);
        self.state.profiles.active().pinned_commands.iter().filter_map(|id| {
            groups.iter().flat_map(|(_, _, _, defs)| defs).find(|def| &def.id == id)
                .map(|def| (def.id.clone(), def.title.clone(), def.icon))
        }).collect()
    }

    pub(crate) fn run_pinned_header_command(&mut self, pane: fldr_model::pane::TabId, id: &str, cx: &gpui::App) {
        self.activate_tab(pane);
        // Resolve after focus changes so pane IDs, selections and paths belong
        // to the clicked panel, including context-sensitive shell operations.
        let action = self.command_groups(cx).into_iter().flat_map(|(_, _, _, defs)| defs)
            .find(|def| def.id == id).map(|def| def.action);
        if let Some(action) = action { self.process_actions(vec![action]); }
    }
}

#[cfg(test)]
mod inline_keyword_tests {
    use super::*;

    #[test]
    fn inline_keywords_are_searchable_but_never_displayed() {
        let command = CommandDef::new("create", "Crear Carpeta^nueva, directorio,,mkdir", "", FldrIcon::Plus, Action::CreateFolderFocused)
            .with_aliases(&["folder"]);
        assert_eq!(command.title, "Crear Carpeta");
        assert_eq!(command.aliases, ["nueva", "directorio", "mkdir", "folder"]);
        assert_eq!(command.item(false, None, false).title.as_ref(), "Crear Carpeta");
    }
}

/// A goto row for `path`: navigate on Enter, bookmark/new-tab side buttons,
/// description = parent location. Directories (`expandable`) drill in with Tab: the
/// query becomes "<path><sep>" and the fuzzy scope moves into that folder.
fn goto_entry(
    title: String,
    path: PathBuf,
    icon: FldrIcon,
    expandable: bool,
    tab: fldr_model::pane::TabId,
    pane: PaneId,
) -> PaletteItem {
    let action = if expandable {
        Action::Navigate {
            tab,
            path: path.clone(),
        }
    } else {
        Action::Open(vec![path.clone()])
    };
    let mut item = PaletteItem::new(title.clone(), action);
    item.icon = Some(icon);
    item.description = Some(goto_location_label(&path, dirs::home_dir().as_deref()).into());
    item.inline_description = true;
    if expandable {
        item.expand = Some(format!("{}{}", path.display(), std::path::MAIN_SEPARATOR).into());
    }
    item.file_icon = Some(App::file_icon_ref_for_path(path.clone(), expandable));
    item.buttons.push(ItemButton {
        id: "bookmark",
        icon: FldrIcon::Star,
        tooltip: rust_i18n::t!("palette_add_bookmark").into(),
        active: false,
        action: Action::AddBookmark {
            name: title,
            path: path.clone(),
        },
        closes_palette: false,
    });
    if expandable {
        item.buttons.push(ItemButton {
            id: "new-tab",
            icon: FldrIcon::Plus,
            tooltip: rust_i18n::t!("palette_open_new_tab").into(),
            active: false,
            action: Action::NewTabWithPath {
                pane,
                path: path.clone(),
            },
            closes_palette: true,
        });
        item.buttons.push(ItemButton {
            id: "split-right",
            icon: FldrIcon::SplitHorizontal,
            tooltip: rust_i18n::t!("palette_open_right_split").into(),
            active: false,
            action: Action::OpenDirInRightSplit {
                pane,
                path: path.clone(),
            },
            closes_palette: true,
        });
        item.buttons.push(ItemButton {
            id: "split-bottom",
            icon: FldrIcon::SplitVertical,
            tooltip: rust_i18n::t!("palette_open_bottom_split").into(),
            active: false,
            action: Action::OpenDirInBottomSplit {
                pane,
                path: path.clone(),
            },
            closes_palette: true,
        });
    }
    item.buttons.push(ItemButton {
        id: "new-window",
        icon: FldrIcon::Folder,
        tooltip: rust_i18n::t!("palette_open_new_window").into(),
        active: false,
        action: Action::OpenPathInNewWindow(path),
        closes_palette: true,
    });
    item
}

/// `goto_entry` with the file name as the title and a heuristic icon (an
/// extension usually means a file; no fs metadata on the render path).
fn goto_item(path: PathBuf, tab: fldr_model::pane::TabId, pane: PaneId) -> PaletteItem {
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let is_dir_guess = path.extension().is_none();
    let icon = if is_dir_guess {
        FldrIcon::Folder
    } else {
        FldrIcon::File
    };
    goto_entry(name, path, icon, is_dir_guess, tab, pane)
}

/// `goto_entry` for an indexed result, where `is_dir` is known from the walk.
fn goto_index_item(
    entry: fldr_core::search::nucleo_pool::IndexEntry,
    tab: fldr_model::pane::TabId,
    pane: PaneId,
) -> PaletteItem {
    let name = entry.path.file_name().map_or_else(
        || entry.path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let icon = if entry.is_dir {
        FldrIcon::Folder
    } else {
        FldrIcon::File
    };
    goto_entry(name, entry.path, icon, entry.is_dir, tab, pane)
}

/// The folder pill shown left of the input while the search is scoped to a
/// drilled-into folder.
fn goto_scope_pill(base: &std::path::Path, cx: &Context<App>) -> gpui::AnyElement {
    let name = base.file_name().map_or_else(
        || base.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let (muted, border) = {
        let t = cx.theme();
        (t.muted_foreground, t.border)
    };
    gpui::prelude::IntoElement::into_any_element(
        gpui_component::h_flex()
            .flex_shrink_0()
            .gap_1()
            .px_2()
            .py(px(2.))
            .rounded_md()
            .border_1()
            .border_color(border)
            .text_xs()
            .text_color(muted)
            .child(crate::ui::icons::icon(FldrIcon::Folder, 12.0, muted))
            .child(name),
    )
}

/// If the query starts with an absolute path, split it at the last separator
/// into (base dir, needle): "C:\dev\atl" → ("C:\dev\", "atl"). The fuzzy
/// index is then scoped to the base dir.
fn split_query_base(query: &str) -> Option<(PathBuf, String)> {
    let q = query.trim_start();
    let expanded = dirs::home_dir().and_then(|home| expand_home_query(q, &home));
    let q = expanded.as_deref().unwrap_or(q);
    let bytes = q.as_bytes();
    let absolute = q.starts_with('/')
        || q.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'));
    if !absolute {
        return None;
    }
    let pos = q.rfind(['/', '\\'])?;
    let (base, rest) = q.split_at(pos + 1);
    let base_trimmed = if !(base.len()==3 && bytes[1]==b':') && base.len() > 1 && (base.ends_with('/') || base.ends_with('\\')) && !base.ends_with("://") && base != "/" {
        base.trim_end_matches(['/', '\\'])
    } else {
        base
    };
    Some((PathBuf::from(base_trimmed), rest.to_string()))
}

pub(crate) fn expand_home_query(query: &str, home: &std::path::Path) -> Option<String> {
    let rest = if query == "~" {
        ""
    } else {
        query.strip_prefix("~/").or_else(|| query.strip_prefix("~\\"))?
    };
    let rest = if !cfg!(windows) && rest.contains('\\') {
        rest.replace('\\', "/")
    } else {
        rest.to_string()
    };
    Some(format!("{}{}{}", home.display(), std::path::MAIN_SEPARATOR, rest))
}

fn merge_goto_entries(
    mut local: Vec<fldr_core::search::nucleo_pool::IndexEntry>,
    service: Vec<fldr_core::search::nucleo_pool::IndexEntry>,
) -> Vec<fldr_core::search::nucleo_pool::IndexEntry> {
    let mut paths = std::collections::HashSet::new();
    local.extend(service);
    local.retain(|entry| paths.insert(entry.path.clone()));
    local
}

fn goto_location_label(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    let path_str = path.to_string_lossy();
    if !cfg!(windows) && path_str.contains('\\') && !path_str.contains('/') {
        if let Some(pos) = path_str.rfind('\\') {
            let parent_str = &path_str[..pos];
            if let Some(home_str) = home.map(|h| h.to_string_lossy()) {
                if parent_str.starts_with(home_str.as_ref()) {
                    let rel = &parent_str[home_str.len()..].trim_start_matches('\\');
                    if rel.is_empty() {
                        return "~".to_owned();
                    }
                    return format!("~\\{rel}");
                }
            }
            return parent_str.to_string();
        }
    }
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(path);
    if let Some(relative) = home.and_then(|home| parent.strip_prefix(home).ok()) {
        if relative.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~{}{}", std::path::MAIN_SEPARATOR, relative.display());
    }
    parent.to_string_lossy().into_owned()
}

/// Familiar locations break ties between equally relevant user folders. Exact
/// names still win over a recently visited but only approximate match.
fn goto_familiarity(
    path: &std::path::Path,
    current: &std::path::Path,
    bookmarks: &[PathBuf],
    recent: &[PathBuf],
) -> usize {
    if path == current {
        0
    } else if bookmarks.iter().any(|bookmark| bookmark == path) {
        1
    } else if let Some(index) = recent.iter().rev().position(|folder| folder == path) {
        2 + index
    } else if path.starts_with(current) {
        2 + recent.len()
    } else {
        3 + recent.len()
    }
}

#[cfg(test)]
mod goto_query_tests {
    use super::{
        expand_home_query, filename_match_quality, goto_familiarity, goto_location_label,
        merge_goto_entries, split_query_base, GotoSnapshot,
    };
    use std::path::Path;

    #[test]
    fn location_labels_keep_real_separators_and_omit_the_repeated_filename() {
        let home = Path::new("C:\\Users\\finder-test");
        let path = home.join("developer").join("git").join("OS Vida");
        assert_eq!(goto_location_label(&path, Some(home)), format!("~{0}developer{0}git", std::path::MAIN_SEPARATOR));
        assert_eq!(goto_location_label(&home.join("pexer"), Some(home)), "~");
        assert_eq!(goto_location_label(Path::new("D:\\Projects\\egui-app"), Some(home)), "D:\\Projects");
    }

    #[cfg(windows)]
    #[test]
    fn catalog_wake_cannot_starve_the_frame_that_consumes_it() {
        let mut snapshot = GotoSnapshot::default();
        assert!(!snapshot.request_catalog_frame(1));
        snapshot.prepare("needle", std::path::Path::new(r"D:\test"), true, false);
        assert!(snapshot.request_catalog_frame(1));
        // The self-observer wakes us again before paint.
        assert!(!snapshot.request_catalog_frame(1));
        assert!(snapshot.request_catalog_frame(2));
        assert!(!snapshot.request_catalog_frame(2));
        snapshot.invalidate(&std::sync::atomic::AtomicU64::new(0));
        snapshot.prepare("needle", std::path::Path::new(r"D:\test"), true, false);
        // Rendering prepares a fresh key before recording the revision.
        snapshot.consume_revision(2);
        assert_eq!(snapshot.refresh_delay(3), None); // in flight
        snapshot.publish(Vec::new(), false);
        assert_eq!(snapshot.refresh_delay(2), None);
        assert!(snapshot.refresh_delay(3).is_some());
        assert!(!snapshot.request_catalog_frame(2));
        assert!(snapshot.request_catalog_frame(3));
    }

    #[test]
    fn goto_pages_retain_selection_only_on_same_query_and_scope() {
        use super::GOTO_PAGE;
        let mut snap = GotoSnapshot::default();
        snap.here = true;
        let root = Path::new("folder");
        snap.prepare("report", root, true, false);
        assert!(snap.here);
        assert_eq!(snap.window_limit(), GOTO_PAGE+1);
        snap.publish(Vec::new(), false);
        snap.anchor = Some(root.join("report.txt"));
        snap.page = 1;
        snap.refreshing = true;
        snap.publish(Vec::new(), false);
        assert!(snap.restore_anchor);
        assert!(!snap.is_pending());
        assert_eq!(snap.window_limit(), 2*GOTO_PAGE+1);
        snap.prepare("new", root, true, false);
        assert_eq!(snap.page, 0);
        assert!(snap.anchor.is_none() && snap.here);
    }

    #[test]
    fn goto_growth_and_reranking_do_not_duplicate_or_skip_a_page() {
        use fldr_core::search::nucleo_pool::IndexEntry;
        use super::GOTO_PAGE;
        let mut snap = GotoSnapshot::default();
        let entries: Vec<_> = (0..GOTO_PAGE * 2 + 1).map(|i| IndexEntry {
            path: format!("folder/project_{i}.txt").into(), is_dir: false
        }).collect();
        snap.publish_page(&entries, (0..GOTO_PAGE+1).collect());
        assert!(snap.more && snap.move_page(true));
        snap.publish_page(&entries, (0..entries.len()).rev().collect());
        assert!(snap.more && snap.move_page(true));
        snap.publish_page(&entries, (0..entries.len()).collect());
        assert!(!snap.more);
        let tail = &snap.results.as_ref().unwrap().0;
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].path, entries[GOTO_PAGE].path);
        assert!(snap.move_page(false));
        assert_eq!(snap.page, 1);
    }

    #[test]
    fn drive_search_preserves_the_root_separator() {
        let (root, q) = split_query_base(r"D:\photos").unwrap();
        assert_eq!(root, Path::new(r"D:\"));
        assert_eq!(q, "photos");
    }

    #[test]
    fn home_paths_scope_partial_folder_names() {
        let home = Path::new("C:\\Users\\finder-test");
        for query in ["~\\developer\\git\\pexer", "~/developer/git/pexer"] {
            let expanded = expand_home_query(query, home).unwrap();
            let (base, needle) = split_query_base(&expanded).unwrap();
            assert_eq!(base, home.join("developer").join("git"));
            assert_eq!(needle, "pexer");
        }
    }

    #[test]
    fn home_root_and_trailing_separator_have_empty_needles() {
        let home = Path::new("C:\\Users\\finder-test");
        for query in ["~", "~/", "~\\"] {
            let expanded = expand_home_query(query, home).unwrap();
            let (base, needle) = split_query_base(&expanded).unwrap();
            assert_eq!(base, home);
            assert!(needle.is_empty());
        }
    }

    #[test]
    fn filename_queries_and_named_users_are_not_home_paths() {
        let home = Path::new("C:\\Users\\finder-test");
        for query in ["egui", "~someone/developer", "file~name"] {
            assert!(expand_home_query(query, home).is_none());
            assert!(split_query_base(query).is_none());
        }
    }

    #[test]
    fn published_results_and_category_order_stay_frozen_until_the_query_changes() {
        use fldr_core::search::nucleo_pool::IndexEntry;
        let entry = |path: &str| IndexEntry {
            path: path.into(),
            is_dir: true,
        };
        let root = Path::new("home");
        let mut snapshot = GotoSnapshot::default();
        snapshot.prepare("downloads", root, false, false);
        snapshot.publish(
            vec![entry("home/Downloads"), entry("other/Downloads")],
            false,
        );
        for _ in 0..10 {
            snapshot.prepare("downloads", root, false, false);
            // Simulate a late source with different counts and a better score.
            snapshot.publish(vec![entry("new/Downloads")], true);
            let (entries, files_first) = snapshot.results.as_ref().unwrap();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].path, Path::new("home/Downloads"));
            assert_eq!(entries[1].path, Path::new("other/Downloads"));
            assert!(!files_first);
            assert!(!snapshot.is_pending());
        }
        snapshot.prepare("download", root, false, false);
        assert!(snapshot.is_pending());
        snapshot.publish(vec![entry("new/Downloads")], true);
        assert_eq!(
            snapshot.results.as_ref().unwrap().0[0].path,
            Path::new("new/Downloads")
        );
        assert!(snapshot.results.as_ref().unwrap().1);
    }

    #[test]
    fn profile_change_rejects_old_goto_page_and_late_service_results_at_same_root() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let generation = AtomicU64::new(42);
        let pending_request = generation.load(Ordering::SeqCst);
        let root = Path::new("home");
        let mut snapshot = GotoSnapshot::default();
        snapshot.prepare("project", root, false, false);
        snapshot.publish(vec![fldr_core::search::nucleo_pool::IndexEntry {
            path: "previous-profile/project".into(),
            is_dir: true,
        }], false);
        assert!(!snapshot.is_pending());

        snapshot.invalidate(&generation);
        snapshot.prepare("project", root, false, false);
        assert!(snapshot.is_pending());
        assert_ne!(pending_request, generation.load(Ordering::SeqCst));
        snapshot.publish(Vec::new(), false);
        assert!(snapshot.results.as_ref().unwrap().0.is_empty());
    }

    #[test]
    fn empty_results_are_final_and_scope_or_filter_changes_start_a_new_snapshot() {
        let root = Path::new("home");
        let mut snapshot = GotoSnapshot::default();
        snapshot.prepare("missing", root, false, false);
        snapshot.publish(Vec::new(), false);
        snapshot.prepare("missing", root, false, false);
        assert!(!snapshot.is_pending());
        snapshot.prepare("missing", Path::new("other"), false, false);
        assert!(snapshot.is_pending());
        snapshot.publish(Vec::new(), false);
        snapshot.prepare("missing", Path::new("other"), true, false);
        assert!(snapshot.is_pending());
        snapshot.publish(Vec::new(), false);
        snapshot.prepare("missing", Path::new("other"), true, true);
        assert!(snapshot.is_pending());
    }

    #[test]
    fn service_matches_never_hide_a_fresh_local_folder() {
        use fldr_core::search::nucleo_pool::IndexEntry;
        let entry = |path: &str| IndexEntry {
            path: path.into(),
            is_dir: true,
        };
        let entries = merge_goto_entries(
            vec![entry("developer/git/pexer"), entry("developer/git/pexer")],
            vec![entry("node_modules/duplexer"), entry("developer/git/pexer")],
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, Path::new("developer/git/pexer"));
    }

    #[test]
    fn literal_names_lead_weak_fuzzy_matches() {
        assert!(filename_match_quality("pexer", "pexer") > filename_match_quality("duplexer", "pexer"));
        assert!(filename_match_quality("egui-app", "egui") > filename_match_quality("bevy_egui", "egui"));
        assert!(filename_match_quality("bevy_egui", "egui") > filename_match_quality("registry_utils", "egui"));
        assert_eq!(filename_match_quality("Egui", "egui"), 4);
        assert_eq!(filename_match_quality("egui", "Egui"), 1);
    }

    #[test]
    fn familiar_projects_precede_other_copies_of_the_same_folder_name() {
        let current = Path::new("home/developer");
        let bookmarks = vec!["home/projects/OS Vida".into()];
        let recent = vec!["home/old/OS Vida".into(), "home/work/OS Vida".into()];
        let mut paths = vec![
            Path::new("other/OS Vida"),
            Path::new("home/old/OS Vida"),
            Path::new("home/work/OS Vida"),
            Path::new("home/projects/OS Vida"),
            current,
        ];
        paths.sort_by_key(|path| goto_familiarity(path, current, &bookmarks, &recent));
        assert_eq!(
            paths,
            vec![
                current,
                Path::new("home/projects/OS Vida"),
                Path::new("home/work/OS Vida"),
                Path::new("home/old/OS Vida"),
                Path::new("other/OS Vida")
            ]
        );
    }
}

/// Wrap `items` in one titled section, or no sections when empty (so the panel
/// shows its empty placeholder instead of a lone header).
fn section_or_empty(
    id: &'static str,
    icon: FldrIcon,
    title: impl Into<gpui::SharedString>,
    items: Vec<PaletteItem>,
) -> Vec<PaletteSection> {
    if items.is_empty() {
        Vec::new()
    } else {
        vec![PaletteSection {
            id,
            icon: Some(icon),
            title: Some(title.into()),
            collapsible: true,
            items,
        }]
    }
}

/// One remappable command as listed by the settings shortcut editor.
pub(crate) struct ShortcutCommand {
    pub id: &'static str,
    pub title: gpui::SharedString,
    pub group: gpui::SharedString,
    pub icon: FldrIcon,
    pub keywords: String,
}

impl App {
    /// Every remappable command, titled like the palette shows it. Commands
    /// the palette doesn't list (cursor movement…) get a title from their id.
    pub(crate) fn shortcut_commands(&self, cx: &gpui::App) -> Vec<ShortcutCommand> {
        let mut titled: std::collections::HashMap<String, (gpui::SharedString, gpui::SharedString, FldrIcon, String)> =
            std::collections::HashMap::new();
        for (_, group, _, commands) in self.command_groups(cx) {
            for command in commands {
                titled.entry(command.id.clone()).or_insert_with(|| {
                    (command.title.clone().into(), group.clone(), command.icon, command.aliases.join(" "))
                });
            }
        }
        crate::input::commands::COMMANDS
            .iter()
            .filter(|meta| meta.remappable)
            .map(|meta| match titled.remove(meta.id) {
                Some((title, group, icon, keywords)) => ShortcutCommand { id: meta.id, title, group, icon, keywords },
                None => {
                    let (group, name) = meta.id.split_once('.').unwrap_or(("", meta.id));
                    let mut name = name.replace('-', " ");
                    if let Some(first) = name.get(..1) {
                        name = first.to_uppercase() + &name[1..];
                    }
                    let mut group = group.to_string();
                    if let Some(first) = group.get(..1) {
                        group = first.to_uppercase() + &group[1..];
                    }
                    ShortcutCommand { id: meta.id, title: name.into(), group: group.into(), icon: FldrIcon::Command, keywords: meta.id.to_string() }
                }
            })
            .collect()
    }

    pub(crate) fn shortcut_conflict_message(&self, cx: &gpui::App) -> Option<String> {
        let id = self.command_shortcut_conflict.as_ref()?;
        let title = self.command_groups(cx).into_iter().flat_map(|(_, _, _, commands)| commands)
            .find(|command| command.id == *id).map_or_else(|| id.clone(), |command| command.title);
        Some(rust_i18n::t!("shortcut_conflict", command = title).to_string())
    }

    /// Goto bar: fuzzy folder/file navigation. Empty query → sidebar-like home
    /// sections (Recientes/Almacenamiento/Marcadores/Lugares); content mode →
    /// files whose contents matched the background grep; otherwise the
    /// streaming nucleo index, optionally scoped to a folder when the query
    /// starts with an absolute path ("C:\dev\" + needle).
    pub(crate) fn goto_spec(&mut self, cx: &mut Context<Self>) -> PaletteSpec {
        let focused_tile = self.state.focused_tile;
        let pane = self
            .state
            .find_tabs_container(focused_tile)
            .or_else(|| self.state.find_any_tabs_container())
            .unwrap_or(focused_tile);
        let content_mode = self.state.profiles.active().search_in_content;
        let query = self.state.overlay.goto_state.query.clone();
        let trimmed = query.trim();
        if self
            .goto_service_inflight
            .as_deref()
            .is_some_and(|inflight| inflight != trimmed || content_mode)
        {
            self.goto_service_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.goto_service_inflight = None;
        }

        let mut search_prefix: Option<gpui::AnyElement> = None;
        let mut sections = if trimmed.is_empty() {
            self.goto_snapshot = GotoSnapshot { here: self.goto_snapshot.here, ..Default::default() };
            self.goto_home_sections(focused_tile, pane)
        } else if content_mode {
            self.goto_snapshot = Default::default();
            // Files whose *contents* matched the latest grep.
            let items: Vec<PaletteItem> = self
                .content_results
                .iter()
                .take(GOTO_LIMIT)
                .map(|p| {
                    let name = p.file_name().map_or_else(
                        || p.to_string_lossy().into_owned(),
                        |n| n.to_string_lossy().into_owned(),
                    );
                    goto_entry(
                        name,
                        p.clone(),
                        FldrIcon::TextFile,
                        false,
                        focused_tile,
                        pane,
                    )
                })
                .collect();
            section_or_empty(
                "content",
                FldrIcon::TextFile,
                rust_i18n::t!("palette_sec_content"),
                items,
            )
        } else {
            // Scoped fuzzy: an absolute-path prefix moves the index root into
            // that folder (relative-path haystacks, files included) and
            // matches the remainder inside it.
            let scoped = split_query_base(trimmed).or_else(|| self.goto_snapshot.here
                .then(|| (self.goto_default_root(), trimmed.to_owned())));
            let (root, needle) = scoped
                .clone()
                .unwrap_or_else(|| (self.goto_default_root(), trimmed.to_string()));
            let key_changed = self.goto_snapshot.key.as_ref().is_none_or(|k|
                k.0 != trimmed || k.1 != root || k.2 != scoped.is_some() || k.3 != self.state.settings.show_hidden);
            self.goto_snapshot.prepare(trimmed, &root, scoped.is_some(), self.state.settings.show_hidden);
            #[cfg(windows)]
            let refresh = self.goto_snapshot.requested_revision.is_some();
            #[cfg(not(windows))]
            let refresh = false;
            if key_changed || refresh {
                if refresh {
                    self.goto_snapshot.refreshing = true;
                }
                #[cfg(windows)]
                self.goto_snapshot.consume_revision(fldr_core::search::native::revision());
                self.retire_goto_request();
            }
            let window_limit = self.goto_snapshot.window_limit();
            let current_root = self.goto_default_root();
            let recent = self.recent_folders();
            let bookmarks: Vec<_> = self
                .state
                .profiles
                .active()
                .bookmarks
                .iter()
                .map(|bookmark| bookmark.path.clone())
                .collect();
            if let Some((base, _)) = &scoped {
                search_prefix = Some(goto_scope_pill(base, cx));
            }

            #[cfg(windows)]
            let native = fldr_core::search::native::enabled() &&
                (scoped.is_none() || fldr_core::search::native::has_hints(&root));
            #[cfg(not(windows))]
            let native = false;
            let service_entries = self.goto_service_cache.as_ref()
                .filter(|(cached, _, _)| cached == trimmed && (native || (cfg!(not(windows)) && scoped.is_none())))
                .map(|(_, items, complete)| (items.clone(), *complete));

            if self.state.overlay.show_goto_bar
                && (native || (cfg!(not(windows)) && scoped.is_none()))
                && self.goto_snapshot.is_pending()
                && service_entries.is_none()
                && self.goto_service_inflight.as_deref() != Some(trimmed)
                && self.goto_service_failed.as_deref() != Some(trimmed)
            {
                let gen = self
                    .goto_service_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.goto_service_inflight = Some(trimmed.to_string());
                let query_str = trimmed.to_string();
                let tx = self.tx.clone();
                let gen_arc = self.goto_service_generation.clone();
                #[cfg(windows)]
                let search_base = scoped.as_ref().map(|(p,_)| p.clone());
                #[cfg(windows)]
                let search_text = needle.clone();
                #[cfg(windows)]
                let show_hidden = self.state.settings.show_hidden;
                self.rt.spawn(async move {
                    #[cfg(windows)]
                    let response = {
                        let current = gen_arc.clone();
                        tokio::task::spawn_blocking(move || {
                            fldr_core::search::native::search_checked(
                                search_base.as_deref(), &search_text, show_hidden, window_limit, false,
                                || current.load(std::sync::atomic::Ordering::Acquire) != gen,
                            ).ok_or(())
                        }).await
                    };
                    #[cfg(not(windows))]
                    let response = {
                    let mut req = fldr_core::search::SearchQuery::text(&query_str);
                    req.generation = gen;
                    req.limit = GOTO_SECTION_LIMIT;
                    req.interactive = true;
                    let request_generation = gen_arc.clone();
                    tokio::task::spawn_blocking(move || {
                        // Check again when the blocking worker starts so
                        // superseded keystrokes never queue service I/O.
                        if request_generation.load(std::sync::atomic::Ordering::SeqCst) != gen {
                            return Err(std::io::Error::other("superseded goto query"));
                        }
                        let backend = fldr_core::search::WindowsServiceBackend::new();
                        let mut request = req;
                        request.filters.categories =
                            vec![fldr_core::search::SearchCategory::Folder];
                        let folders = backend.request(
                            &fldr_core::search::ServiceRequest::Search(request.clone()),
                        )?;
                        if request_generation.load(std::sync::atomic::Ordering::SeqCst) != gen {
                            return Err(std::io::Error::other("superseded goto query"));
                        }
                        request.filters.categories = vec![fldr_core::search::SearchCategory::File];
                        let files = backend
                            .request(&fldr_core::search::ServiceRequest::Search(request))?;
                        let response = match (folders, files) {
                            (
                                fldr_core::search::ServiceResponse::Search(mut folders),
                                fldr_core::search::ServiceResponse::Search(files),
                            ) => {
                                folders.complete &= files.complete;
                                folders.results.extend(files.results);
                                fldr_core::search::ServiceResponse::Search(folders)
                            }
                            (fldr_core::search::ServiceResponse::Error(error), _)
                            | (_, fldr_core::search::ServiceResponse::Error(error)) => {
                                fldr_core::search::ServiceResponse::Error(error)
                            }
                            _ => return Err(std::io::Error::other("unexpected search response")),
                        };
                        match response {
                            fldr_core::search::ServiceResponse::Search(batch) => {
                                // Validate the small persisted page on the
                                // blocking worker, alongside the pipe I/O.
                                let results = batch
                                    .results
                                    .into_iter()
                                    .filter_map(|r| {
                                        let metadata = std::fs::metadata(&r.path).ok()?;
                                        Some((r.path, metadata.is_dir()))
                                    })
                                    .collect();
                                Ok((results, batch.complete))
                            }
                            _ => Err(std::io::Error::other("goto search failed")),
                        }
                    })
                    .await
                    };
                    if gen_arc.load(std::sync::atomic::Ordering::SeqCst) != gen {
                        return;
                    }
                    match response {
                        Ok(Ok((results, complete))) => {
                            let _ = tx.send(fldr_model::app_state::BgResult::GotoServiceResults {
                                gen,
                                query: query_str.clone(),
                                results,
                                complete,
                            });
                        }
                        _ => {
                            let _ = tx.send(fldr_model::app_state::BgResult::GotoServiceFailed {
                                gen,
                                query: query_str,
                            });
                        }
                    }
                });
            }

            // The native worker overlays rolled-back changes and rechecks
            // access. Do not recursively walk a drive for a partial branch.
            let pending = self.goto_snapshot.is_pending();
            let local = !native || self.goto_service_failed.is_some()
                || (scoped.is_none() && self.goto_extended_index());
            if pending && local {
                self.ensure_goto_index(root.clone(), scoped.is_some());
            }
            if pending && self.goto_service_inflight.is_none() {
                let mut streamed = false;
                let mut local_rows = Vec::new();
                if local {
                    if let Some(index) = &mut self.goto_index {
                        index.matcher.set_pattern(&fldr_core::search::navigation::normalized_name(
                            &needle, true,
                        ));
                        index.matcher.tick();
                        streamed = !index.matcher.is_complete();
                        local_rows = index.matcher.results(window_limit);
                        #[cfg(windows)]
                        if native && service_entries.is_some() {
                            local_rows.retain(|e| !fldr_core::search::native::has_hints(
                                e.path.parent().unwrap_or(&e.path)));
                        }
                    }
                }
                // Provisional suggestions only until the local matcher finishes.
                if !streamed || !local_rows.is_empty() || service_entries.is_some() {
                    let entries = merge_goto_entries(local_rows,
                        service_entries.map_or_else(Vec::new, |(items, _)| items.as_ref().clone()));
                    let preference_root = scoped.as_ref().map(|(base, _)| base.as_path());
                    let relative_path = |path: &PathBuf| {
                        preference_root
                            .and_then(|base| path.strip_prefix(base).ok())
                            .unwrap_or(path.as_path())
                            .to_path_buf()
                    };
                    // Noise changes the score, never the visibility of an
                    // authorized catalog match. Hidden entries were filtered
                    // by the source before building its candidate heap.
                    let noise: Vec<_> = entries
                        .iter()
                        .map(|entry| path_noise(&relative_path(&entry.path), &needle))
                        .collect();
                    let familiarity: Vec<_> = entries
                        .iter()
                        .map(|entry| {
                            goto_familiarity(&entry.path, &current_root, &bookmarks, &recent)
                        })
                        .collect();

                    // Name-first re-rank: nucleo scored the whole (relative) path, so
                    // a strong match buried in a parent segment can outrank a weak one
                    // in the file name. Entries whose *name* matches the needle come
                    // first (best name score wins); pure path matches keep their
                    // nucleo order after them.
                    let names: Vec<String> = entries
                        .iter()
                        .map(|e| {
                            e.path.file_name().map_or_else(
                                || e.path.to_string_lossy().into_owned(),
                                |n| n.to_string_lossy().into_owned(),
                            )
                        })
                        .collect();
                    let name_scores = self
                        .fuzzy_scorer
                        .scores(&needle, names.iter().map(String::as_str));
                    // Multi-word queries ("emi pers") match successive path
                    // segments; a complete in-order match outranks scattered ones.
                    let segment_scores: Vec<Option<u32>> = if needle.split_whitespace().nth(1).is_some() {
                        entries
                            .iter()
                            .map(|e| {
                                let m = match_path_tokens(&needle, &relative_path(&e.path).to_string_lossy());
                                m.complete.then_some(m.score)
                            })
                            .collect()
                    } else {
                        vec![None; entries.len()]
                    };
                    let quality: Vec<_> = names.iter().map(|n| filename_match_quality(n, &needle)).collect();
                    let mut order: Vec<usize> = (0..entries.len()).collect();
                    order.sort_by(|&a, &b| {
                        quality[b].cmp(&quality[a])
                            .then_with(|| segment_scores[b].cmp(&segment_scores[a]))
                            .then_with(|| noise[a].cmp(&noise[b]))
                            .then_with(|| familiarity[a].cmp(&familiarity[b]))
                            .then_with(|| name_scores[b].cmp(&name_scores[a]))
                            .then_with(|| entries[b].is_dir.cmp(&entries[a].is_dir))
                            .then_with(|| names[a].len().cmp(&names[b].len()))
                            .then_with(|| entries[a].path.cmp(&entries[b].path))
                    });
                    let snap = &mut self.goto_snapshot;
                    snap.publish_page(&entries, order);
                    snap.refreshing = streamed;
                }
            }
            let entries = self.goto_snapshot.results.as_ref()
                .map_or(&[][..], |(items, _)| items.as_slice());
            let mut matches = Vec::with_capacity(entries.len());
            for entry in entries {
                let mut item = goto_index_item(entry.clone(), focused_tile, pane);
                item.highlight = self.fuzzy_scorer.match_ranges(&needle, &item.title);
                if item.highlight.is_none() {
                    item.highlight = Some(match_path_tokens(&needle, &item.title).ranges);
                }
                if let Some(desc) = &item.description {
                    item.description_highlight = Some(match_path_tokens(&needle, desc).ranges);
                }
                matches.push(item);
            }
            let direct_path = dirs::home_dir()
                .and_then(|h| expand_home_query(trimmed, &h))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(trimmed));
            let direct_exists = direct_path.is_absolute()
                && !trimmed.starts_with(r"\\")
                && direct_path.exists();
            if self.goto_snapshot.page == 0 && direct_exists && !entries.iter().any(|e| e.path == direct_path) {
                let is_dir = direct_path.is_dir();
                matches.insert(0, goto_index_item(fldr_core::search::nucleo_pool::IndexEntry {
                    path: direct_path, is_dir,
                }, focused_tile, pane));
            }
            let mut sections = Vec::new();
            if !matches.is_empty() {
                sections.push(PaletteSection::flat(matches));
            }

            let clean_name = needle.trim();
            if !direct_exists && !clean_name.is_empty() && !clean_name.contains(['/', '\\'])
                && !self.goto_snapshot.is_pending() && !self.goto_snapshot.more
                && self.goto_snapshot.page == 0 {
                let mut create_folder_item = PaletteItem::new(
                    rust_i18n::t!("palette_create_folder", name = clean_name),
                    Action::CreateFolder {
                        parent: root.clone(),
                        name: clean_name.to_string(),
                    },
                );
                create_folder_item.icon = Some(FldrIcon::Folder);
                create_folder_item.description =
                    Some(goto_location_label(&root, dirs::home_dir().as_deref()).into());

                let mut create_file_item = PaletteItem::new(
                    rust_i18n::t!("palette_create_file", name = clean_name),
                    Action::CreateFile {
                        parent: root.clone(),
                        name: clean_name.to_string(),
                    },
                );
                create_file_item.icon = Some(FldrIcon::File);
                create_file_item.description =
                    Some(goto_location_label(&root, dirs::home_dir().as_deref()).into());

                sections.extend(section_or_empty(
                    "create",
                    FldrIcon::Plus,
                    rust_i18n::t!("palette_sec_create"),
                    vec![create_folder_item, create_file_item],
                ));
            }

            sections
        };

        if !content_mode && !trimmed.is_empty() && split_query_base(trimmed).is_none()
            && !self.goto_snapshot.here && self.goto_snapshot.page == 0
            && !self.goto_snapshot.more && !self.goto_snapshot.is_pending() {
            let mut semantic = Vec::new();
            for (icon, label, path, keywords) in [
                (FldrIcon::TextFile, rust_i18n::t!("palette_places_documents"), dirs::document_dir(), "pdf paper docs informe text"),
                (FldrIcon::Image, rust_i18n::t!("palette_places_pictures"), dirs::picture_dir(), "photos pics capturas wallpaper img"),
                (FldrIcon::Music, rust_i18n::t!("palette_places_music"), dirs::audio_dir(), "sound audio mp3 flac wav"),
                (FldrIcon::Download, rust_i18n::t!("palette_places_downloads"), dirs::download_dir(), "installer setup torrent pkg"),
            ] {
                if let Some(path) = path.filter(|_| self.fuzzy_scorer.scores(trimmed, keywords.split_whitespace()).iter().any(Option::is_some)) {
                    semantic.push(goto_entry(label.to_string(), path, icon, true, focused_tile, pane));
                }
            }
            if self.fuzzy_scorer.scores(trimmed, ["root", "pc", "disks", "discos", "volumes", "equipo"]).iter().any(Option::is_some) {
                semantic.extend(fldr_core::fs::mounts::list_drives().into_iter().map(|drive| {
                    let icon = crate::ui::sidebar::drive_icon(&drive);
                    goto_entry(drive.label, drive.mount_point, icon, true, focused_tile, pane)
                }));
            }
            let places = section_or_empty("semantic-places", FldrIcon::House, rust_i18n::t!("palette_sec_places"), semantic);
            let before_create = sections.iter().position(|s| s.id == "create").unwrap_or(sections.len());
            sections.splice(before_create..before_create, places);
        }

        PaletteSpec {
            id: "goto-bar",
            kind: PaletteKind::Goto,
            sections,
            search_prefix,
            search_buttons: self.goto_controls(content_mode, split_query_base(trimmed).is_some(), cx),
            footer: FooterSpec::Hints(vec![
                FooterHint {
                    keys: vec![ShortcutHint::Label("Enter".into())],
                    label: rust_i18n::t!("palette_footer_use").into(),
                },
                FooterHint {
                    keys: vec![ShortcutHint::Label(if cfg!(target_os = "macos") {
                        "⌘↵".into()
                    } else {
                        "Ctrl+↵".into()
                    })],
                    label: rust_i18n::t!("palette_footer_split").into(),
                },
                FooterHint {
                    keys: vec![ShortcutHint::Label("Ctrl+R".into())],
                    label: rust_i18n::t!("goto_reveal").into(),
                },
                FooterHint {
                    keys: vec![ShortcutHint::Label("Tab".into())],
                    label: rust_i18n::t!("palette_footer_expand").into(),
                },
                FooterHint {
                    keys: vec![ShortcutHint::Label("Esc".into())],
                    label: rust_i18n::t!("palette_footer_close").into(),
                },
            ]),
            empty_text: if !content_mode && !trimmed.is_empty() && self.goto_snapshot.is_pending() {
                rust_i18n::t!("palette_searching").into()
            } else {
                rust_i18n::t!("palette_no_results").into()
            },
        }
    }

    fn retire_goto_request(&mut self) {
        self.goto_service_generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.goto_service_cache = None;
        self.goto_service_inflight = None;
        self.goto_service_failed = None;
    }

    pub(super) fn switch_goto_scope(&mut self) {
        if self.state.profiles.active().search_in_content
            || split_query_base(&self.state.overlay.goto_state.query).is_some() {
            return;
        }
        self.retire_goto_request();
        self.goto_snapshot = GotoSnapshot { here: !self.goto_snapshot.here, ..Default::default() };
        self.state.overlay.goto_state.selected_idx = super::INITIAL_SELECTION;
    }

    pub(super) fn change_goto_page(&mut self, next: bool) {
        if !self.goto_snapshot.move_page(next) {
            return;
        }
        self.state.overlay.goto_state.selected_idx = super::INITIAL_SELECTION;
        self.retire_goto_request();
    }

    fn goto_controls(&mut self, content: bool, explicit: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut controls = Vec::new();
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let button = |id: &'static str, label: String, tip: String, run: fn(&mut App)| {
            let view = cx.entity();
            div().id(id).px_2().py(px(2.)).rounded_md().border_1().border_color(border)
                .text_xs().text_color(muted).cursor_pointer().child(label)
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    view.update(cx, |this, cx| { run(this); cx.notify(); });
                }).into_any_element()
        };
        if !content {
            if self.goto_snapshot.page > 0 {
                controls.push(button("goto-back", "‹".into(), "Ctrl+PageUp".into(), |this| this.change_goto_page(false)));
            }
            if self.goto_snapshot.more || self.goto_snapshot.page > 0 {
                controls.push(div().text_xs().text_color(muted).child((self.goto_snapshot.page + 1).to_string()).into_any_element());
            }
            if self.goto_snapshot.more {
                controls.push(button("goto-next", "›".into(), "Ctrl+PageDown".into(), |this| this.change_goto_page(true)));
            }
            if !explicit {
                #[cfg(windows)]
                let indexed = fldr_core::search::native::enabled();
                #[cfg(not(windows))]
                let indexed = false;
                let here = self.goto_snapshot.here;
                let label = if here { rust_i18n::t!("goto_here") }
                    else if indexed { rust_i18n::t!("goto_indexed") }
                    else { rust_i18n::t!("goto_quick") };
                let tip = if here { rust_i18n::t!("goto_here_tip") }
                    else if indexed { rust_i18n::t!("goto_indexed_tip") }
                    else { rust_i18n::t!("goto_quick_tip") };
                controls.push(button("goto-scope", label.to_string(), tip.to_string(), App::switch_goto_scope));
            }
        }
        controls.push(self.content_toggle_pill(content, cx));
        controls
    }

    /// The default fuzzy scope: the focused tab's directory (home as fallback).
    pub(crate) fn goto_default_root(&self) -> PathBuf {
        self.state
            .active_tab_data()
            .and_then(|td| td.location.fs_dir().map(std::path::Path::to_path_buf))
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Re-point the streaming nucleo index at `root` if it isn't there already
    /// (drill-in/out re-indexes; same-root keystrokes don't). A scoped index
    /// walks only that folder (files included, relative haystacks); the
    /// unscoped one is the global folder index.
    pub(crate) fn ensure_goto_index(&mut self, root: PathBuf, scoped: bool) {
        if self.goto_index.as_ref().is_some_and(|index| index.root == root && index.scoped == scoped) {
            return;
        }
        #[cfg(windows)]
        if !scoped && fldr_core::search::native::enabled()
            && !self.goto_extended_index() && self.goto_service_failed.is_none() {
            return;
        }
        let matcher = fldr_core::search::nucleo_pool::NucleoPool::new();
        let injector = matcher.injector();
        // These folders are already known to the profile. Make them searchable
        // immediately, even if a disk snapshot is stale or the walk is ongoing.
        let known_paths: Vec<_> = self
            .recent_folders()
            .into_iter()
            .chain(
                self.state
                    .profiles
                    .active()
                    .bookmarks
                    .iter()
                    .map(|bookmark| bookmark.path.clone()),
            )
            .collect();
        let known_root = root.clone();
        let known_injector = injector.clone();
        self.rt.spawn_blocking(move || {
            for path in known_paths {
                if (scoped && !path.starts_with(&known_root)) || !path.is_dir() {
                    continue;
                }
                let display = if scoped {
                    path.strip_prefix(&known_root).unwrap_or(&path)
                } else {
                    &path
                }
                .to_string_lossy()
                .into_owned();
                known_injector.push(
                    fldr_core::search::nucleo_pool::IndexEntry { path, is_dir: true },
                    move |_, cols| {
                        cols[0] = display.as_str().into();
                    },
                );
            }
        });
        if scoped {
            #[cfg(windows)]
            let covered = fldr_core::search::native::covers(&root);
            #[cfg(not(windows))]
            let covered = false;
            if !covered || self.goto_service_failed.is_some() {
                fldr_core::fs::index::build_index_scoped(root.clone(), injector);
            }
        } else {
            let extended = self.goto_extended_index();
            fldr_core::fs::index::build_goto_index(root.clone(), injector, extended);
        }
        self.goto_index = Some(crate::app::GotoIndex { root, scoped, matcher });
    }

    /// Empty-query home view, mirroring the sidebar: Recientes, Almacenamiento
    /// (drives), Marcadores (profile bookmarks) and Lugares (user dirs).
    fn goto_home_sections(
        &self,
        tab: fldr_model::pane::TabId,
        pane: PaneId,
    ) -> Vec<PaletteSection> {
        let mut sections: Vec<PaletteSection> = Vec::new();

        // Recientes (most-recent first, excluding the current dir).
        let cur = self
            .state
            .active_tab_data()
            .and_then(|td| td.location.fs_dir().map(std::path::Path::to_path_buf));
        let recent: Vec<PaletteItem> = self
            .recent_folders()
            .iter()
            .rev()
            .filter(|p| cur.as_deref() != Some(p.as_path()))
            .take(GOTO_HOME_LIMIT)
            .map(|p| goto_item(p.clone(), tab, pane))
            .collect();
        sections.extend(section_or_empty(
            "recent",
            FldrIcon::ClockCounterClockwise,
            rust_i18n::t!("palette_sec_recent"),
            recent,
        ));

        // Almacenamiento: mounted drives (cached; same source as the sidebar).
        let drives: Vec<PaletteItem> = fldr_core::fs::mounts::list_drives()
            .into_iter()
            .take(GOTO_HOME_LIMIT)
            .map(|d| {
                let icon = crate::ui::sidebar::drive_icon(&d);
                goto_entry(
                    d.label.clone(),
                    d.mount_point,
                    icon,
                    true,
                    tab,
                    pane,
                )
            })
            .collect();
        sections.extend(section_or_empty(
            "storage",
            FldrIcon::HardDrive,
            rust_i18n::t!("palette_sec_storage"),
            drives,
        ));

        // Marcadores del perfil activo.
        let bookmarks: Vec<PaletteItem> = self
            .state
            .profiles
            .active()
            .bookmarks
            .iter()
            .take(GOTO_HOME_LIMIT)
            .map(|b| {
                goto_entry(
                    b.name.clone(),
                    b.path.clone(),
                    FldrIcon::BookmarkSimple,
                    true,
                    tab,
                    pane,
                )
            })
            .collect();
        sections.extend(section_or_empty(
            "bookmarks",
            FldrIcon::BookmarkSimple,
            rust_i18n::t!("palette_sec_bookmarks"),
            bookmarks,
        ));

        // Lugares: user dirs (same set/icons as the sidebar).
        let mut places: Vec<PaletteItem> = [
            (
                FldrIcon::House,
                rust_i18n::t!("palette_places_home"),
                dirs::home_dir(),
            ),
            (
                FldrIcon::Monitor,
                rust_i18n::t!("palette_places_desktop"),
                dirs::desktop_dir(),
            ),
            (
                FldrIcon::TextFile,
                rust_i18n::t!("palette_places_documents"),
                dirs::document_dir(),
            ),
            (
                FldrIcon::Download,
                rust_i18n::t!("palette_places_downloads"),
                dirs::download_dir(),
            ),
            (
                FldrIcon::Image,
                rust_i18n::t!("palette_places_pictures"),
                dirs::picture_dir(),
            ),
            (
                FldrIcon::Music,
                rust_i18n::t!("palette_places_music"),
                dirs::audio_dir(),
            ),
            (
                FldrIcon::Video,
                rust_i18n::t!("palette_places_videos"),
                dirs::video_dir(),
            ),
        ]
        .into_iter()
        .filter_map(|(ic, label, p)| {
            p.map(|p| goto_entry(label.to_string(), p, ic, true, tab, pane))
        })
        .collect();
        #[cfg(target_os = "windows")]
        {
            let mut recycle_bin = PaletteItem::new(
                rust_i18n::t!("cmd_nav_recycle_bin_title").to_string(),
                Action::NavigateLocation {
                    tab,
                    location: fldr_model::location::Location::RecycleBin,
                },
            );
            recycle_bin.icon = Some(FldrIcon::Trash);
            places.push(recycle_bin);
        }
        sections.extend(section_or_empty(
            "places",
            FldrIcon::House,
            rust_i18n::t!("palette_sec_places"),
            places,
        ));

        sections
    }

    /// Opt-in (per profile): index every drive and WSL distro for goto.
    pub(crate) fn goto_extended_index(&self) -> bool {
        self.state
            .profiles
            .active()
            .prefs
            .get::<bool>("goto_extended_index")
            .unwrap_or(false)
    }

    /// Flip the per-profile extended goto index (Settings) and rebuild it.
    pub(crate) fn set_goto_extended_index(&mut self, on: bool) {
        self.state.profiles.active_mut().prefs.set("goto_extended_index", &on);
        fldr_core::util::config::save_profiles(&self.state.profiles);
        self.goto_index = None;
        self.goto_snapshot = Default::default();
    }

    /// The "search in content" pill at the right of the goto search row.
    /// Toggles the active profile's `search_in_content`, persists it, and
    /// restarts the search so the results switch modes immediately.
    fn content_toggle_pill(&mut self, active: bool, cx: &mut Context<Self>) -> AnyElement {
        let (accent, accent_fg, border, muted) = {
            let t = cx.theme();
            (t.accent, t.accent_foreground, t.border, t.muted_foreground)
        };
        let view = cx.entity();
        div()
            .id("goto-content-toggle")
            .px_2()
            .py(px(2.))
            .rounded_md()
            .border_1()
            .border_color(if active { accent } else { border })
            .when(active, |s| s.bg(accent).text_color(accent_fg))
            .when(!active, |s| s.text_color(muted))
            .cursor_pointer()
            .text_xs()
            .child(rust_i18n::t!("palette_btn_content"))
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new(
                    rust_i18n::t!("palette_btn_content_tooltip").to_string(),
                )
                .build(window, cx)
            })
            .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                view.update(cx, |this, cx| {
                    let now = !this.state.profiles.active().search_in_content;
                    this.state.profiles.active_mut().search_in_content = now;
                    fldr_core::util::config::save_profiles(&this.state.profiles);
                    // Reset results and relaunch in the new mode.
                    this.relaunch_content_search(cx);
                    this.state.overlay.goto_state.selected_idx = 0;
                    cx.notify();
                });
            })
            .into_any_element()
    }

    /// Extension palette: a flat pick-list of strings provided by a WASM
    /// extension; the chosen label is sent back over the reply channel.
    pub(crate) fn ext_palette_spec(&mut self) -> PaletteSpec {
        let query = self.state.overlay.ext_palette_state.query.clone();
        let labels = self.state.overlay.ext_palette_items.clone();
        let mut items: Vec<PaletteItem> = self
            .fuzzy_scorer
            .rank(&query, labels.iter().map(String::as_str))
            .into_iter()
            .map(|i| {
                let mut item = PaletteItem::new(
                    labels[i].clone(),
                    Action::SubmitExtPalette(labels[i].clone()),
                );
                item.icon = Some(FldrIcon::Palette);
                item
            })
            .collect();
        for item in &mut items {
            item.highlight = self.fuzzy_scorer.match_ranges(&query, &item.title);
        }
        PaletteSpec {
            id: "ext-palette",
            kind: PaletteKind::Ext,
            sections: vec![PaletteSection::flat(items)],
            search_prefix: None,
            search_buttons: Vec::new(),
            footer: FooterSpec::Default,
            empty_text: rust_i18n::t!("palette_no_results").into(),
        }
    }

    /// Command palette: every app command grouped into sections, with icons,
    /// descriptions, live shortcut badges, and a pinned "Quick" section on top.
    /// A non-empty query fuzzy-ranks within each section, drops empty ones and
    /// re-orders the sections themselves by their best-matching item, so the
    /// most relevant category surfaces first.
    pub(crate) fn command_palette_spec(&mut self, cx: &gpui::App) -> PaletteSpec {
        let groups = self.command_groups(cx);
        let pinned = self.state.profiles.active().pinned_commands.clone();
        let query = self.state.overlay.palette_state.query.clone();
        let searching = !query.trim().is_empty();
        let pattern = if searching {
            fldr_core::search::fuzzy::FuzzyScorer::parse_pattern(&query)
        } else {
            None
        };

        // (best item score, declaration order, section) — declaration order is
        // the tie-breaker and the whole order when not searching.
        let mut scored: Vec<(u32, usize, PaletteSection)> = Vec::new();

        // "Quick": the pinned commands, in the order they were pinned.
        let quick_defs: Vec<&CommandDef> = pinned
            .iter()
            .filter_map(|id| {
                groups
                    .iter()
                    .flat_map(|(_, _, _, defs)| defs.iter())
                    .find(|def| def.id == *id)
            })
            .collect();
        if let Some((best, items)) = self.scored_command_items(&quick_defs, true, &pinned, pattern.as_ref()) {
            scored.push((
                best,
                0,
                PaletteSection {
                    id: "quick",
                    icon: Some(FldrIcon::Lightning),
                    title: Some(rust_i18n::t!("palette_sec_quick").into()),
                    collapsible: true,
                    items,
                },
            ));
        }

        for (decl, (id, title, icon, defs)) in groups.into_iter().enumerate() {
            let refs: Vec<&CommandDef> = defs.iter().collect();
            let icon = icon.clone();
            let title = title.clone();
            let id = id;
            if let Some((best, items)) = self.scored_command_items(&refs, false, &pinned, pattern.as_ref()) {
                scored.push((
                    best,
                    decl + 1,
                    PaletteSection {
                        id,
                        icon: Some(icon),
                        title: Some(title.into()),
                        collapsible: true,
                        items,
                    },
                ));
            }
        }

        if let Some(pattern) = pattern.as_ref() {
            if let Some(section) = self.settings_command_section(&query, pattern, cx) {
                scored.push(section);
            }
        }

        if searching {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        }
        let sections: Vec<PaletteSection> = scored.into_iter().map(|(_, _, s)| s).collect();

        PaletteSpec {
            id: "command-palette",
            kind: PaletteKind::Commands,
            sections,
            search_prefix: None,
            search_buttons: Vec::new(),
            footer: FooterSpec::Default,
            empty_text: rust_i18n::t!("palette_no_results").into(),
        }
    }

    /// Settings matching the query, shown with their live value. Switches
    /// flip in place; everything else opens Settings on that row.
    fn settings_command_section(
        &mut self,
        query: &str,
        pattern: &fldr_core::search::fuzzy::Pattern,
        cx: &gpui::App,
    ) -> Option<(u32, usize, PaletteSection)> {
        use crate::ui::settings_palette::{value_label, Control, SETTINGS};
        let mut scored: Vec<(u32, PaletteItem)> = SETTINGS
            .iter()
            .filter_map(|def| {
                let title = def.title();
                let score = self
                    .fuzzy_scorer
                    .score_pattern(pattern, &title)
                    .or_else(|| def.words_match(query).then_some(1))?
                    // Commands named after the same words stay ahead of settings.
                    .saturating_sub(8)
                    .max(1);
                let action = if matches!(def.control, Control::Toggle { .. }) {
                    Action::ToggleSetting(def.id)
                } else {
                    Action::OpenSettingAt(def.id)
                };
                let mut item = PaletteItem::new(title.clone(), action);
                item.icon = Some(def.icon);
                item.highlight = self.fuzzy_scorer.match_ranges_pattern(pattern, &title);
                let category = def.category.title();
                item.description = Some(match value_label(def, self, cx) {
                    Some(value) => format!("{category} · {value}").into(),
                    None => category,
                });
                if let Some(value) = value_label(def, self, cx).filter(|_| matches!(def.control, Control::Toggle { .. })) {
                    item.shortcuts.push(ShortcutHint::Label(value));
                }
                Some((score, item))
            })
            .collect();
        if scored.is_empty() {
            return None;
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        let best = scored[0].0;
        Some((
            best,
            usize::MAX,
            PaletteSection {
                id: "settings",
                icon: Some(FldrIcon::Gear),
                title: Some(rust_i18n::t!("settings_title").into()),
                collapsible: true,
                items: scored.into_iter().map(|(_, item)| item).take(8).collect(),
            },
        ))
    }

    /// Score `defs` against `query`: matching items as palette rows (best
    /// first, highlights applied) plus the section's best score for category
    /// re-ordering. `None` when nothing matches. An empty query keeps the
    /// declared order with score 0.
    fn scored_command_items(
        &mut self,
        defs: &[&CommandDef],
        force_pinned: bool,
        pinned: &[String],
        pattern: Option<&fldr_core::search::fuzzy::Pattern>,
    ) -> Option<(u32, Vec<PaletteItem>)> {
        let scores: Vec<Option<u32>> = if let Some(pat) = pattern {
            defs.iter()
                .map(|d| {
                    if let Some(s) = self.fuzzy_scorer.score_pattern(pat, &d.title) {
                        return Some(s);
                    }
                    if let Some(s) = d.aliases.iter().find_map(|alias| {
                        self.fuzzy_scorer.score_pattern(pat, alias)
                    }) {
                        return Some(s.saturating_sub(5).max(1));
                    }
                    if let Some(s) = self.fuzzy_scorer.score_pattern(pat, &d.id) {
                        return Some(s.saturating_sub(10).max(1));
                    }
                    if !d.description.is_empty() {
                        if let Some(s) = self.fuzzy_scorer.score_pattern(pat, &d.description) {
                            return Some(s.saturating_sub(15).max(1));
                        }
                    }
                    None
                })
                .collect()
        } else {
            vec![None; defs.len()]
        };
        let order: Vec<usize> = if pattern.is_some() {
            let mut v: Vec<usize> = (0..defs.len()).filter(|&i| scores[i].is_some()).collect();
            v.sort_by(|&a, &b| scores[b].cmp(&scores[a]).then(a.cmp(&b)));
            v
        } else {
            (0..defs.len()).collect()
        };
        if order.is_empty() {
            return None;
        }
        let best = order.first().and_then(|&i| scores[i]).unwrap_or(0);
        let items: Vec<PaletteItem> = order
            .into_iter()
            .map(|i| {
                let def = defs[i];
                let shortcut = self.command_shortcut_keystroke(&def.id);
                let recording = self
                    .command_shortcut_capture
                    .as_ref()
                    .is_some_and(|id| id == &def.id);
                let mut item = def.item(
                    force_pinned || pinned.contains(&def.id),
                    shortcut,
                    recording,
                );
                if let Some(pat) = pattern {
                    item.highlight = self.fuzzy_scorer.match_ranges_pattern(pat, &item.title);
                }
                item
            })
            .collect();
        Some((best, items))
    }

    /// The command table: `(section id, section title, section icon, commands)`.
    #[allow(clippy::type_complexity)] // local table shape, read once below
    fn command_groups(
        &self,
        cx: &gpui::App,
    ) -> Vec<(&'static str, gpui::SharedString, FldrIcon, Vec<CommandDef>)> {
        let focused = self.state.focused_tile;

        let tabs = vec![
            CommandDef::new(
                "tab.new",
                rust_i18n::t!("cmd_tab_new_title"),
                rust_i18n::t!("cmd_tab_new_desc"),
                FldrIcon::Plus,
                Action::NewTabFocused,
            ),
            CommandDef::new(
                "tab.close",
                rust_i18n::t!("cmd_tab_close_title"),
                rust_i18n::t!("cmd_tab_close_desc"),
                FldrIcon::X,
                Action::CloseFocusedTab,
            ),
            CommandDef::new(
                "tab.next",
                rust_i18n::t!("cmd_tab_next_title"),
                rust_i18n::t!("cmd_tab_next_desc"),
                FldrIcon::ArrowRight,
                Action::FocusNextTab,
            ),
            CommandDef::new(
                "tab.reopen",
                if rust_i18n::locale().starts_with("es") { "Reabrir pestaña cerrada^restaurar,deshacer,cerrada" } else { "Reopen closed tab^restore,undo,closed" },
                "Ctrl+Shift+T",
                FldrIcon::ArrowLeft,
                Action::ReopenClosedTab,
            ),
            CommandDef::new(
                "tab.detach",
                if rust_i18n::locale().starts_with("es") { "Mover pestaña a nueva ventana^desacoplar,separar" } else { "Move tab to new window^detach,separate" },
                "",
                FldrIcon::ArrowRight,
                Action::DetachFocusedTab,
            ),
            CommandDef::new(
                "tab.previous",
                rust_i18n::t!("cmd_tab_previous_title"),
                rust_i18n::t!("cmd_tab_previous_desc"),
                FldrIcon::ArrowLeft,
                Action::FocusPreviousTab,
            ),
            CommandDef::new(
                "tab.move-left",
                rust_i18n::t!("cmd_tab_move_left_title"),
                rust_i18n::t!("cmd_tab_move_left_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveFocusedTabLeft,
            ),
            CommandDef::new(
                "tab.move-right",
                rust_i18n::t!("cmd_tab_move_right_title"),
                rust_i18n::t!("cmd_tab_move_right_desc"),
                FldrIcon::ArrowRight,
                Action::MoveFocusedTabRight,
            ),
            CommandDef::new(
                "tab.1",
                rust_i18n::t!("cmd_tab_1_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(0),
            ),
            CommandDef::new(
                "tab.2",
                rust_i18n::t!("cmd_tab_2_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(1),
            ),
            CommandDef::new(
                "tab.3",
                rust_i18n::t!("cmd_tab_3_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(2),
            ),
            CommandDef::new(
                "tab.4",
                rust_i18n::t!("cmd_tab_4_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(3),
            ),
            CommandDef::new(
                "tab.5",
                rust_i18n::t!("cmd_tab_5_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(4),
            ),
            CommandDef::new(
                "tab.6",
                rust_i18n::t!("cmd_tab_6_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(5),
            ),
            CommandDef::new(
                "tab.7",
                rust_i18n::t!("cmd_tab_7_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(6),
            ),
            CommandDef::new(
                "tab.8",
                rust_i18n::t!("cmd_tab_8_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(7),
            ),
            CommandDef::new(
                "tab.9",
                rust_i18n::t!("cmd_tab_9_title"),
                rust_i18n::t!("cmd_tab_index_desc"),
                FldrIcon::List,
                Action::FocusTabIndex(8),
            ),
            CommandDef::new(
                "pane.split-h",
                rust_i18n::t!("cmd_pane_split_h_title"),
                rust_i18n::t!("cmd_pane_split_h_desc"),
                FldrIcon::SplitHorizontal,
                Action::SplitHorizontalFocused,
            ),
            CommandDef::new(
                "pane.split-v",
                rust_i18n::t!("cmd_pane_split_v_title"),
                rust_i18n::t!("cmd_pane_split_v_desc"),
                FldrIcon::SplitVertical,
                Action::SplitVerticalFocused,
            ),
            CommandDef::new(
                "pane.close",
                rust_i18n::t!("cmd_pane_close_title"),
                rust_i18n::t!("cmd_pane_close_desc"),
                FldrIcon::X,
                Action::CloseFocusedPane,
            ),
            CommandDef::new(
                "pane.focus-next",
                rust_i18n::t!("cmd_pane_focus_next_title"),
                rust_i18n::t!("cmd_pane_focus_next_desc"),
                FldrIcon::SplitVertical,
                Action::FocusNextPane,
            ),
            CommandDef::new("pane.focus-left", rust_i18n::t!("cmd_pane_left_title"), rust_i18n::t!("cmd_pane_spatial_desc"), FldrIcon::SplitHorizontal, Action::SelectLeftPanel),
            CommandDef::new("pane.focus-right", rust_i18n::t!("cmd_pane_right_title"), rust_i18n::t!("cmd_pane_spatial_desc"), FldrIcon::SplitHorizontal, Action::SelectRightPanel),
            CommandDef::new("pane.focus-above", rust_i18n::t!("cmd_pane_above_title"), rust_i18n::t!("cmd_pane_spatial_desc"), FldrIcon::SplitVertical, Action::SelectPanelAbove),
            CommandDef::new("pane.focus-below", rust_i18n::t!("cmd_pane_below_title"), rust_i18n::t!("cmd_pane_spatial_desc"), FldrIcon::SplitVertical, Action::SelectPanelBelow),
            CommandDef::new("pane.even-siblings", rust_i18n::t!("cmd_pane_even_siblings_title"), rust_i18n::t!("cmd_pane_even_siblings_desc"), FldrIcon::SplitHorizontal, Action::EvenPanelSiblings),
            CommandDef::new("pane.even-all", rust_i18n::t!("cmd_pane_even_all_title"), rust_i18n::t!("cmd_pane_even_all_desc"), FldrIcon::SplitVertical, Action::EvenAllPanes),
            CommandDef::new("pane.move-left", rust_i18n::t!("cmd_pane_move_left_title"), rust_i18n::t!("cmd_pane_move_desc"), FldrIcon::ArrowLeft, Action::MoveTabToPanel(crate::ui::tab_reorder::PanelDirection::Left)),
            CommandDef::new("pane.move-right", rust_i18n::t!("cmd_pane_move_right_title"), rust_i18n::t!("cmd_pane_move_desc"), FldrIcon::ArrowRight, Action::MoveTabToPanel(crate::ui::tab_reorder::PanelDirection::Right)),
            CommandDef::new("pane.move-above", rust_i18n::t!("cmd_pane_move_above_title"), rust_i18n::t!("cmd_pane_move_desc"), FldrIcon::SplitVertical, Action::MoveTabToPanel(crate::ui::tab_reorder::PanelDirection::Above)),
            CommandDef::new("pane.move-below", rust_i18n::t!("cmd_pane_move_below_title"), rust_i18n::t!("cmd_pane_move_desc"), FldrIcon::SplitVertical, Action::MoveTabToPanel(crate::ui::tab_reorder::PanelDirection::Below)),
            CommandDef::new("folder.inherit-view", rust_i18n::t!("cmd_folder_inherit_title"), rust_i18n::t!("cmd_folder_inherit_desc"), FldrIcon::Folder, Action::ToggleFolderViewRecursive),
        ];

        let nav = vec![
            CommandDef::new(
                "nav.back",
                rust_i18n::t!("cmd_nav_back_title"),
                rust_i18n::t!("cmd_nav_back_desc"),
                FldrIcon::ArrowLeft,
                Action::NavigateBack(focused),
            ),
            CommandDef::new(
                "nav.forward",
                rust_i18n::t!("cmd_nav_forward_title"),
                rust_i18n::t!("cmd_nav_forward_desc"),
                FldrIcon::ArrowRight,
                Action::NavigateForward(focused),
            ),
            CommandDef::new(
                "nav.parent",
                rust_i18n::t!("cmd_nav_parent_title"),
                rust_i18n::t!("cmd_nav_parent_desc"),
                FldrIcon::ArrowCounterClockwise,
                Action::NavigateUp(focused),
            ),
            CommandDef::new(
                "nav.goto",
                rust_i18n::t!("cmd_nav_goto_title"),
                rust_i18n::t!("cmd_nav_goto_desc"),
                FldrIcon::Search,
                Action::OpenGotoBar,
            ),
            CommandDef::new(
                "nav.refresh",
                rust_i18n::t!("cmd_nav_refresh_title"),
                rust_i18n::t!("cmd_nav_refresh_desc"),
                FldrIcon::ArrowClockwise,
                Action::Refresh(focused),
            ),
            #[cfg(target_os = "windows")]
            CommandDef::new(
                "nav.recycle-bin",
                rust_i18n::t!("cmd_nav_recycle_bin_title"),
                rust_i18n::t!("cmd_nav_recycle_bin_desc"),
                FldrIcon::Trash,
                Action::NavigateLocation {
                    tab: focused,
                    location: fldr_model::location::Location::RecycleBin,
                },
            ),
        ];

        let selection = vec![
            CommandDef::new(
                "selection.previous",
                rust_i18n::t!("cmd_selection_previous_title"),
                rust_i18n::t!("cmd_selection_previous_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Previous,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.next",
                rust_i18n::t!("cmd_selection_next_title"),
                rust_i18n::t!("cmd_selection_next_desc"),
                FldrIcon::ArrowRight,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Next,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.left",
                rust_i18n::t!("cmd_selection_left_title"),
                rust_i18n::t!("cmd_selection_left_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Left,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.right",
                rust_i18n::t!("cmd_selection_right_title"),
                rust_i18n::t!("cmd_selection_right_desc"),
                FldrIcon::ArrowRight,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Right,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.first",
                rust_i18n::t!("cmd_selection_first_title"),
                rust_i18n::t!("cmd_selection_first_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::First,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.last",
                rust_i18n::t!("cmd_selection_last_title"),
                rust_i18n::t!("cmd_selection_last_desc"),
                FldrIcon::ArrowRight,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Last,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.page-up",
                rust_i18n::t!("cmd_selection_page_up_title"),
                rust_i18n::t!("cmd_selection_page_up_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::PageUp,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.page-down",
                rust_i18n::t!("cmd_selection_page_down_title"),
                rust_i18n::t!("cmd_selection_page_down_desc"),
                FldrIcon::ArrowRight,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::PageDown,
                    extend: false,
                },
            ),
            CommandDef::new(
                "selection.extend-previous",
                rust_i18n::t!("cmd_selection_extend_previous_title"),
                rust_i18n::t!("cmd_selection_extend_previous_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Previous,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-next",
                rust_i18n::t!("cmd_selection_extend_next_title"),
                rust_i18n::t!("cmd_selection_extend_next_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Next,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-left",
                rust_i18n::t!("cmd_selection_extend_left_title"),
                rust_i18n::t!("cmd_selection_extend_left_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Left,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-right",
                rust_i18n::t!("cmd_selection_extend_right_title"),
                rust_i18n::t!("cmd_selection_extend_right_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Right,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-first",
                rust_i18n::t!("cmd_selection_extend_first_title"),
                rust_i18n::t!("cmd_selection_extend_first_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::First,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-last",
                rust_i18n::t!("cmd_selection_extend_last_title"),
                rust_i18n::t!("cmd_selection_extend_last_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::Last,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-page-up",
                rust_i18n::t!("cmd_selection_extend_page_up_title"),
                rust_i18n::t!("cmd_selection_extend_page_up_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::PageUp,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.extend-page-down",
                rust_i18n::t!("cmd_selection_extend_page_down_title"),
                rust_i18n::t!("cmd_selection_extend_page_down_desc"),
                FldrIcon::SelectionAll,
                Action::MoveSelection {
                    target: crate::input::action::SelectionMove::PageDown,
                    extend: true,
                },
            ),
            CommandDef::new(
                "selection.cursor-previous",
                rust_i18n::t!("cmd_selection_cursor_previous_title"),
                rust_i18n::t!("cmd_selection_cursor_previous_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveCursor(crate::input::action::SelectionMove::Previous),
            ),
            CommandDef::new(
                "selection.cursor-next",
                rust_i18n::t!("cmd_selection_cursor_next_title"),
                rust_i18n::t!("cmd_selection_cursor_next_desc"),
                FldrIcon::ArrowRight,
                Action::MoveCursor(crate::input::action::SelectionMove::Next),
            ),
            CommandDef::new(
                "selection.cursor-left",
                rust_i18n::t!("cmd_selection_cursor_left_title"),
                rust_i18n::t!("cmd_selection_cursor_left_desc"),
                FldrIcon::ArrowLeft,
                Action::MoveCursor(crate::input::action::SelectionMove::Left),
            ),
            CommandDef::new(
                "selection.cursor-right",
                rust_i18n::t!("cmd_selection_cursor_right_title"),
                rust_i18n::t!("cmd_selection_cursor_right_desc"),
                FldrIcon::ArrowRight,
                Action::MoveCursor(crate::input::action::SelectionMove::Right),
            ),
            CommandDef::new(
                "selection.toggle",
                rust_i18n::t!("cmd_selection_toggle_title"),
                rust_i18n::t!("cmd_selection_toggle_desc"),
                FldrIcon::Square,
                Action::ToggleSelectionCursor,
            ),
            CommandDef::new(
                "selection.open",
                rust_i18n::t!("cmd_selection_open_title"),
                rust_i18n::t!("cmd_selection_open_desc"),
                FldrIcon::Folder,
                Action::OpenCursor,
            ),
        ];

        let view = vec![
            CommandDef::new(
                "view.transfers",
                "File transfers",
                "Show local file transfer progress",
                FldrIcon::Copy,
                Action::ShowLocalTransfers,
            ),
            CommandDef::new(
                "view.hidden",
                rust_i18n::t!("cmd_view_hidden_title"),
                rust_i18n::t!("cmd_view_hidden_desc"),
                FldrIcon::Eye,
                Action::ToggleHidden,
            ),
            CommandDef::new(
                "view.vim-mode",
                rust_i18n::t!("cmd_view_vim_mode_title"),
                rust_i18n::t!("cmd_view_vim_mode_desc"),
                FldrIcon::Lightning,
                Action::ToggleVimMode,
            ),
            CommandDef::new(
                "view.inspector",
                rust_i18n::t!(if crate::ui::inspector::LEGACY_CONTENT { "cmd_view_inspector_title" } else { "settings_inspector" }),
                rust_i18n::t!(if crate::ui::inspector::LEGACY_CONTENT { "cmd_view_inspector_desc" } else { "inspector_details" }),
                FldrIcon::Columns,
                Action::ToggleInspector,
            ),
            CommandDef::new(
                "view.branch-view",
                rust_i18n::t!("cmd_view_branch_view_title"),
                rust_i18n::t!("cmd_view_branch_view_desc"),
                FldrIcon::TreeStructure,
                Action::ToggleBranchViewFocused,
            ),
            CommandDef::new(
                "view.sidebar",
                rust_i18n::t!("cmd_view_sidebar_title"),
                rust_i18n::t!("cmd_view_sidebar_desc"),
                FldrIcon::List,
                Action::ToggleSidebar,
            ),
            CommandDef::new(
                "view.sidebar-collapse",
                if self.state.settings.sidebar_collapsed {
                    rust_i18n::t!("sidebar_expand")
                } else {
                    rust_i18n::t!("sidebar_collapse")
                },
                "",
                FldrIcon::SidebarSimple,
                Action::ToggleSidebarCollapsed,
            ),
            CommandDef::new(
                "view.details",
                rust_i18n::t!("cmd_view_details_title"),
                rust_i18n::t!("cmd_view_details_desc"),
                FldrIcon::Details,
                Action::SetViewMode(ViewMode::Details),
            ),
            CommandDef::new(
                "view.grid",
                rust_i18n::t!("cmd_view_grid_title"),
                rust_i18n::t!("cmd_view_grid_desc"),
                FldrIcon::Grid,
                Action::SetViewMode(ViewMode::Grid),
            ),
            CommandDef::new(
                "view.list",
                rust_i18n::t!("cmd_view_list_title"),
                rust_i18n::t!("cmd_view_list_desc"),
                FldrIcon::List,
                Action::SetViewMode(ViewMode::List),
            ),
            CommandDef::new(
                "view.miller",
                rust_i18n::t!("cmd_view_miller_title"),
                rust_i18n::t!("cmd_view_miller_desc"),
                FldrIcon::Columns,
                Action::SetViewMode(ViewMode::Miller),
            ),
            CommandDef::new(
                "view.tree",
                rust_i18n::t!("cmd_view_tree_title"),
                rust_i18n::t!("cmd_view_tree_desc"),
                FldrIcon::TreeStructure,
                Action::SetViewMode(ViewMode::Tree),
            ),
            CommandDef::new(
                "view.group-none",
                rust_i18n::t!("cmd_group_none"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::None),
            ),
            CommandDef::new(
                "view.group-date",
                rust_i18n::t!("cmd_group_date"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Date),
            ),
            CommandDef::new(
                "view.group-size",
                rust_i18n::t!("cmd_group_size"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Size),
            ),
            CommandDef::new(
                "view.group-type",
                rust_i18n::t!("cmd_group_type"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Type),
            ),
            CommandDef::new(
                "view.group-name",
                rust_i18n::t!("cmd_group_name"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Name),
            ),
            CommandDef::new(
                "view.group-created",
                rust_i18n::t!("cmd_group_created"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Created),
            ),
            CommandDef::new(
                "view.group-accessed",
                rust_i18n::t!("cmd_group_accessed"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Accessed),
            ),
            CommandDef::new(
                "view.group-deleted",
                rust_i18n::t!("cmd_group_deleted"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Deleted),
            ),
            CommandDef::new(
                "view.group-origin",
                rust_i18n::t!("cmd_group_origin"), "", FldrIcon::List,
                Action::SetGroupBy(fldr_model::tab::GroupBy::Origin),
            ),
            CommandDef::new(
                "view.group-expand",
                rust_i18n::t!("cmd_group_expand"), "", FldrIcon::List,
                Action::SetAllGroupsCollapsed(false),
            ),
            CommandDef::new(
                "view.group-collapse",
                rust_i18n::t!("cmd_group_collapse"), "", FldrIcon::List,
                Action::SetAllGroupsCollapsed(true),
            ),
            CommandDef::new(
                "view.zoom-in",
                rust_i18n::t!("cmd_zoom_in_title"),
                rust_i18n::t!("cmd_zoom_in_desc"),
                FldrIcon::Plus,
                Action::ZoomIn,
            ),
            CommandDef::new(
                "view.zoom-out",
                rust_i18n::t!("cmd_zoom_out_title"),
                rust_i18n::t!("cmd_zoom_out_desc"),
                FldrIcon::ArrowCounterClockwise,
                Action::ZoomOut,
            ),
            CommandDef::new(
                "view.zoom-reset",
                rust_i18n::t!("cmd_zoom_reset_title"),
                rust_i18n::t!("cmd_zoom_reset_desc"),
                FldrIcon::ArrowClockwise,
                Action::ZoomReset,
            ),
            CommandDef::new(
                "view.content-zoom-in",
                rust_i18n::t!("cmd_content_zoom_in_title"),
                rust_i18n::t!("cmd_content_zoom_in_desc"),
                FldrIcon::Plus,
                Action::PaneContentZoomIn,
            ),
            CommandDef::new(
                "view.content-zoom-out",
                rust_i18n::t!("cmd_content_zoom_out_title"),
                rust_i18n::t!("cmd_content_zoom_out_desc"),
                FldrIcon::ArrowCounterClockwise,
                Action::PaneContentZoomOut,
            ),
            CommandDef::new(
                "folder.toggle-folders-first",
                rust_i18n::t!("cmd_folder_toggle_folders_first_title"),
                rust_i18n::t!("cmd_folder_toggle_folders_first_desc"),
                FldrIcon::Folder,
                Action::ToggleFoldersFirstFocused,
            ),
            CommandDef::new(
                "folder.toggle-files",
                rust_i18n::t!("cmd_folder_toggle_files_title"),
                rust_i18n::t!("cmd_folder_toggle_files_desc"),
                FldrIcon::File,
                Action::ToggleShowFilesFocused,
            ),
            CommandDef::new(
                "folder.toggle-folders",
                rust_i18n::t!("cmd_folder_toggle_folders_title"),
                rust_i18n::t!("cmd_folder_toggle_folders_desc"),
                FldrIcon::Folder,
                Action::ToggleShowFoldersFocused,
            ),
            CommandDef::new(
                "folder.search",
                rust_i18n::t!("cmd_folder_search_title"),
                rust_i18n::t!("cmd_folder_search_desc"),
                FldrIcon::Search,
                Action::OpenSearchInPlace,
            ),
            CommandDef::new(
                "folder.search-subfolders",
                rust_i18n::t!("cmd_folder_search_subfolders_title"),
                rust_i18n::t!("cmd_folder_search_subfolders_desc"),
                FldrIcon::Search,
                Action::ToggleSearchInSubfolders,
            ),
        ];

        let edit = vec![
            CommandDef::new(
                "edit.select-all",
                rust_i18n::t!("cmd_edit_select_all_title"),
                rust_i18n::t!("cmd_edit_select_all_desc"),
                FldrIcon::SelectionAll,
                Action::SelectAll,
            ),
            CommandDef::new(
                "edit.invert",
                rust_i18n::t!("cmd_edit_invert_title"),
                rust_i18n::t!("cmd_edit_invert_desc"),
                FldrIcon::SelectionInverse,
                Action::InvertSelection,
            ),
            CommandDef::new(
                "edit.undo",
                rust_i18n::t!("cmd_edit_undo_title"),
                rust_i18n::t!("cmd_edit_undo_desc"),
                FldrIcon::ArrowCounterClockwise,
                Action::Undo,
            ),
            CommandDef::new(
                "edit.redo",
                rust_i18n::t!("cmd_edit_redo_title"),
                rust_i18n::t!("cmd_edit_redo_desc"),
                FldrIcon::ArrowClockwise,
                Action::Redo,
            ),
            CommandDef::new(
                "edit.batch-rename",
                rust_i18n::t!("cmd_edit_batch_rename_title"),
                rust_i18n::t!("cmd_edit_batch_rename_desc"),
                FldrIcon::PencilSimple,
                Action::OpenBatchRename,
            ),
        ];

        let selected_paths = self.state.selected_paths();
        let focused_dir = self
            .tab_data_for(focused)
            .and_then(|t| t.location.fs_dir().map(std::path::Path::to_path_buf));
        let archive_focused = self.tab_data_for(focused).is_some_and(|t| t.location.is_archive());
        let recycle_focused = self
            .tab_data_for(focused)
            .is_some_and(|t| t.location == fldr_model::location::Location::RecycleBin);
        // In the recycle bin, trash/delete don't apply to the $R payloads —
        // restore/purge below take their place.
        let mut files = Vec::new();

        if !recycle_focused && !selected_paths.is_empty() {
            files.push(CommandDef::new(
                "files.copy",
                rust_i18n::t!("root_copy"),
                rust_i18n::t!("cmd_files_copy_desc"),
                FldrIcon::Copy,
                Action::Copy(selected_paths.clone()),
            ));
        }
        if !archive_focused && !recycle_focused {
            if !selected_paths.is_empty() {
                files.push(CommandDef::new(
                    "files.cut",
                    rust_i18n::t!("root_cut"),
                    rust_i18n::t!("cmd_files_cut_desc"),
                    FldrIcon::Scissors,
                    Action::Cut(selected_paths.clone()),
                ));
            }
            if let Some(dir) = &focused_dir {
                files.push(CommandDef::new(
                    "files.paste",
                    rust_i18n::t!("root_paste"),
                    rust_i18n::t!("cmd_files_paste_desc"),
                    FldrIcon::Clipboard,
                    Action::Paste { dest: dir.clone() },
                ));
            }
        }
        if let Some(dir) = &focused_dir {
            files.push(CommandDef::new(
                "files.open-terminal",
                rust_i18n::t!("cmd_files_open_terminal_title"),
                rust_i18n::t!("cmd_files_open_terminal_desc"),
                FldrIcon::Lightning,
                Action::OpenTerminal { dir: dir.clone() },
            ));
        }

        if !recycle_focused {
            files.push(
                CommandDef::new(
                    "files.create-folder",
                    rust_i18n::t!("cmd_files_create_folder_title"),
                    rust_i18n::t!("cmd_files_create_folder_desc"),
                    FldrIcon::Folder,
                    Action::CreateFolderFocused,
                )
                .with_aliases(&[
                    "new folder",
                    "create folder",
                    "nueva carpeta",
                    "crear carpeta",
                    "folder",
                    "carpeta",
                    "mkdir",
                    "new dir",
                ]),
            );
            files.push(
                CommandDef::new(
                    "files.create-file",
                    rust_i18n::t!("cmd_files_create_file_title"),
                    rust_i18n::t!("cmd_files_create_file_desc"),
                    FldrIcon::File,
                    Action::CreateFileFocused,
                )
                .with_aliases(&[
                    "new file",
                    "create file",
                    "nuevo archivo",
                    "crear archivo",
                    "file",
                    "archivo",
                    "touch",
                ]),
            );
        }

        files.push(
            CommandDef::new(
                "files.open-in-window",
                rust_i18n::t!("cmd_files_open_window_title"),
                rust_i18n::t!("cmd_files_open_window_desc"),
                FldrIcon::Folder,
                Action::OpenSelectedInNewWindow,
            )
            .with_aliases(&[
                "new window",
                "open in new window",
                "open window",
                "nueva ventana",
                "abrir en nueva ventana",
                "abrir ventana",
                "window",
                "ventana",
            ]),
        );

        files.push(
            CommandDef::new(
                "files.open-dir-right-split",
                rust_i18n::t!("cmd_files_open_right_split_title"),
                rust_i18n::t!("cmd_files_open_right_split_desc"),
                FldrIcon::SplitHorizontal,
                Action::OpenSelectedDirInRightSplit,
            )
            .with_aliases(&[
                "split right",
                "open in right split",
                "right split",
                "split horizontal",
                "dividir derecha",
                "abrir en division derecha",
                "division derecha",
                "panel derecho",
                "split",
            ]),
        );

        files.push(
            CommandDef::new(
                "files.open-dir-bottom-split",
                rust_i18n::t!("cmd_files_open_bottom_split_title"),
                rust_i18n::t!("cmd_files_open_bottom_split_desc"),
                FldrIcon::SplitVertical,
                Action::OpenSelectedDirInBottomSplit,
            )
            .with_aliases(&[
                "split bottom",
                "open in bottom split",
                "bottom split",
                "split vertical",
                "dividir abajo",
                "abrir en division inferior",
                "division inferior",
                "panel inferior",
                "split down",
            ]),
        );

        if self.tab_data_for(focused).is_some_and(|tab| matches!(tab.location, fldr_model::location::Location::Directory(_))) {
            files.push(CommandDef::new("folder.calculate-size", rust_i18n::t!("size_command"),
                rust_i18n::t!("size_command_desc"), FldrIcon::FolderMeasure, Action::CalculateFolderSize(focused)));
        }

        if !selected_paths.is_empty() && self.tab_data_for(focused).is_some_and(|tab| matches!(tab.location, fldr_model::location::Location::Directory(_))) {
            files.push(CommandDef::new("files.park-in-dock", rust_i18n::t!("file_dock_park"),
                rust_i18n::t!("file_dock_description"), FldrIcon::TrayArrowDown, Action::ParkInFileDock(selected_paths.clone())));
        }
        if !selected_paths.is_empty() && !recycle_focused {
            files.push(CommandDef::new(
                "files.convert",
                rust_i18n::t!("convert_title"),
                rust_i18n::t!("convert_description"),
                FldrIcon::ArrowClockwise,
                Action::OpenConverter,
            ));
            files.push(CommandDef::new(
                "files.rename",
                rust_i18n::t!("cmd_files_rename_title"),
                rust_i18n::t!("cmd_files_rename_desc"),
                FldrIcon::PencilSimple,
                Action::RenameFocused,
            ));
            files.push(CommandDef::new(
                "files.trash",
                rust_i18n::t!("cmd_files_trash_title"),
                rust_i18n::t!("cmd_files_trash_desc"),
                FldrIcon::Trash,
                Action::Delete {
                    paths: selected_paths.clone(),
                    to_trash: true,
                },
            ));
            files.push(CommandDef::new(
                "files.delete",
                rust_i18n::t!("cmd_files_delete_title"),
                rust_i18n::t!("cmd_files_delete_desc"),
                FldrIcon::Trash,
                Action::Delete {
                    paths: selected_paths.clone(),
                    to_trash: false,
                },
            ));
            files.push(CommandDef::new(
                "files.compress",
                rust_i18n::t!("cmd_files_compress_title"),
                rust_i18n::t!("cmd_files_compress_desc"),
                FldrIcon::File,
                Action::CompressToZip(selected_paths.clone()),
            ));
            files.push(CommandDef::new(
                "files.open-dirs-in-tabs",
                rust_i18n::t!("cmd_files_open_dirs_tabs_title"),
                rust_i18n::t!("cmd_files_open_dirs_tabs_desc"),
                FldrIcon::Folder,
                Action::OpenSelectedDirsInNewTabs,
            ));
            files.push(CommandDef::new(
                "files.copy-path",
                rust_i18n::t!("cmd_files_copy_path_title"),
                rust_i18n::t!("cmd_files_copy_path_desc"),
                FldrIcon::Copy,
                Action::CopyPathsToClipboard(selected_paths.clone()),
            ));
            files.push(CommandDef::new(
                "files.properties",
                rust_i18n::t!("cmd_files_properties_title"),
                rust_i18n::t!("cmd_files_properties_desc"),
                FldrIcon::Gear,
                Action::OpenPropertiesFocused,
            ));
        }
        if let Some(action) = crate::input::shortcuts::current_path_copy_action(
            self.tab_data_for(focused).map(|tab| &tab.location),
        ) {
            files.push(CommandDef::new(
                "files.copy-current-path",
                rust_i18n::t!("cmd_files_copy_current_path_title"),
                rust_i18n::t!("cmd_files_copy_current_path_desc"),
                FldrIcon::Copy,
                action,
            ));
        }
        #[cfg(windows)]
        if self.can_paste_shortcuts() {
            files.push(CommandDef::new("files.paste-shortcut", rust_i18n::t!("cmd_paste_shortcut_title"),
                rust_i18n::t!("cmd_paste_shortcut_desc"), FldrIcon::Copy, Action::PasteShortcutFocused));
        }
        if recycle_focused {
            files.push(CommandDef::new(
                "recycle.restore",
                rust_i18n::t!("cmd_recycle_restore_title"),
                rust_i18n::t!("cmd_recycle_restore_desc"),
                FldrIcon::ArrowCounterClockwise,
                Action::RestoreSelectedFromRecycleBin,
            ));
            files.push(CommandDef::new(
                "recycle.purge",
                rust_i18n::t!("cmd_recycle_purge_title"),
                rust_i18n::t!("cmd_recycle_purge_desc"),
                FldrIcon::Trash,
                Action::PurgeSelectedFromRecycleBin,
            ));
        }
        files.push(CommandDef::new(
            "recycle.empty",
            rust_i18n::t!("cmd_recycle_empty_title"),
            rust_i18n::t!("cmd_recycle_empty_desc"),
            FldrIcon::Trash,
            Action::EmptyRecycleBin,
        ));

        let mut profiles: Vec<CommandDef> = self
            .state
            .profiles
            .profiles
            .iter()
            .enumerate()
            .map(|(idx, profile)| {
                CommandDef::new(
                    &format!("profile:{}", profile.name),
                    rust_i18n::t!("cmd_profile_switch_title", name = profile.name.clone()),
                    rust_i18n::t!("cmd_profile_switch_desc"),
                    FldrIcon::UserSwitch,
                    Action::SwitchProfile(idx),
                )
            })
            .collect();
        // Management commands: create a fresh profile (auto-named, inherits the
        // current view) and delete the active one.
        profiles.push(CommandDef::new(
            "profile.new",
            rust_i18n::t!("cmd_profile_new_title"),
            rust_i18n::t!("cmd_profile_new_desc"),
            FldrIcon::UserSwitch,
            Action::CreateProfile(String::new()),
        ));
        profiles.push(CommandDef::new(
            "profile.rename",
            rust_i18n::t!(
                "cmd_profile_rename_title",
                name = self.state.profiles.active().name.clone()
            ),
            rust_i18n::t!("cmd_profile_rename_desc"),
            FldrIcon::PencilSimple,
            Action::OpenRenameProfile,
        ));
        if self.state.profiles.profiles.len() > 1 {
            profiles.push(CommandDef::new(
                "profile.delete",
                rust_i18n::t!(
                    "cmd_profile_delete_title",
                    name = self.state.profiles.active().name.clone()
                ),
                rust_i18n::t!("cmd_profile_delete_desc"),
                FldrIcon::Trash,
                Action::DeleteActiveProfile,
            ));
        }

        let themes: Vec<CommandDef> = gpui_component::ThemeRegistry::global(cx)
            .sorted_themes()
            .iter()
            .filter(|cfg| crate::app::theme::theme_is_available(cfg.name.as_ref()))
            .map(|cfg| {
                let name = cfg.name.to_string();
                CommandDef::new(
                    &format!("theme:{name}"),
                    rust_i18n::t!("cmd_theme_switch_title", name = fldr_core::util::display::theme_label(&name)),
                    rust_i18n::t!("cmd_theme_switch_desc"),
                    FldrIcon::Palette,
                    Action::SetTheme(name),
                )
            })
            .collect();

        let mut ext = vec![CommandDef::new(
            "ext.manager",
            rust_i18n::t!("ext_manager_title"),
            rust_i18n::t!("ext_manager_desc"),
            FldrIcon::PuzzlePiece,
            Action::OpenExtManager,
        )];
        // Dynamically register every enabled non-builtin, non-thumbnailer command
        // with prefix `ext.<ext_id>.<cmd_id>` so they appear in the palette.
        for extension in self.ext_registry.extensions.iter().filter(|e| e.enabled) {
            if extension.manifest.hidden
                || matches!(
                    extension.manifest.kind,
                    fldr_model::ext_model::ExtKind::Builtin
                        | fldr_model::ext_model::ExtKind::ToolProvider
                )
            {
                continue;
            }
            for cmd in extension
                .manifest
                .commands
                .iter()
                .filter(|c| !c.thumbnail && !c.preview)
            {
                ext.push(CommandDef::new(
                    &format!("ext.{}.{}", extension.manifest.id, cmd.id),
                    cmd.title.clone(),
                    extension.manifest.name.clone(),
                    FldrIcon::PuzzlePiece,
                    Action::Ext(crate::app::ext::ExtAction::Run {
                        ext_id: extension.manifest.id.clone(),
                        cmd_id: cmd.id.clone(),
                    }),
                ));
            }
        }

        let system = vec![
            CommandDef::new(
                "sys.palette",
                rust_i18n::t!("fldr_menu_command_palette"),
                "",
                FldrIcon::Lightning,
                Action::OpenPalette,
            ),
            CommandDef::new(
                "sys.getting-started",
                rust_i18n::t!("cmd_sys_getting_started_title"),
                rust_i18n::t!("cmd_sys_getting_started_desc"),
                FldrIcon::Lightning,
                Action::OpenGettingStarted,
            ),
            CommandDef::new(
                "sys.guide",
                rust_i18n::t!("cmd_sys_guide_title"),
                rust_i18n::t!("cmd_sys_guide_desc"),
                FldrIcon::Lifebuoy,
                Action::OpenGuide(0),
            ),
            CommandDef::new(
                "sys.settings",
                rust_i18n::t!("cmd_sys_settings_title"),
                rust_i18n::t!("cmd_sys_settings_desc"),
                FldrIcon::Gear,
                Action::OpenSettings,
            ),
            CommandDef::new(
                "sys.crash-reports",
                rust_i18n::t!("cmd_sys_crash_reports_title"),
                rust_i18n::t!("cmd_sys_crash_reports_desc"),
                FldrIcon::Lifebuoy,
                Action::OpenCrashReports,
            ),
            CommandDef::new(
                "sys.save-session",
                rust_i18n::t!("cmd_sys_save_session_title"),
                rust_i18n::t!("cmd_sys_save_session_desc"),
                FldrIcon::Download,
                Action::SaveSession,
            ),
        ];

        vec![
            (
                "tabs",
                rust_i18n::t!("palette_cat_tabs").into(),
                FldrIcon::SplitHorizontal,
                tabs,
            ),
            (
                "nav",
                rust_i18n::t!("palette_cat_nav").into(),
                FldrIcon::ArrowsLeftRight,
                nav,
            ),
            (
                "selection",
                rust_i18n::t!("palette_cat_selection").into(),
                FldrIcon::SelectionAll,
                selection,
            ),
            (
                "view",
                rust_i18n::t!("palette_cat_view").into(),
                FldrIcon::Eye,
                view,
            ),
            (
                "edit",
                rust_i18n::t!("palette_cat_edit").into(),
                FldrIcon::PencilSimple,
                edit,
            ),
            (
                "files",
                rust_i18n::t!("palette_cat_files").into(),
                FldrIcon::Trash,
                files,
            ),
            (
                "profiles",
                rust_i18n::t!("palette_cat_profiles").into(),
                FldrIcon::UserSwitch,
                profiles,
            ),
            (
                "themes",
                rust_i18n::t!("palette_cat_themes").into(),
                FldrIcon::Palette,
                themes,
            ),
            (
                "ext",
                rust_i18n::t!("palette_cat_ext").into(),
                FldrIcon::PuzzlePiece,
                ext,
            ),
            (
                "system",
                rust_i18n::t!("palette_cat_system").into(),
                FldrIcon::Gear,
                system,
            ),
        ]
    }
}
