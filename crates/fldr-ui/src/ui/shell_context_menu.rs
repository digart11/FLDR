//! File Pilot–style right-click menu: an overlay combining FLDR's own
//! commands (top) with the native Windows shell context menu (Open with, Send to,
//! 7-Zip, Properties, …) enumerated by the [`crate::shell_menu`] worker.
//!
//! The FLDR section is cross-platform; native items only appear on Windows.
//! FLDR rows dispatch the same boxed gpui actions the old `PopupMenu` used, so
//! all existing wiring is reused. Native rows are invoked through the worker.

use fldr_model::clamp::ClampLenient;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use fldr_model::ext_model::CommandRef;
use fldr_model::file_entry::{SortColumn, SortDir};
use fldr_model::settings::{PcView, ViewMode};

use crate::ui::dg::{motion::RetainedSpring, DgTextInputState};
use gpui::{
    div, px, AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Pixels, Point, RenderImage, Styled, Window,
};
use gpui_component::{kbd::Kbd, ActiveTheme};

use crate::app::App;
use crate::input::action::Action;
use crate::ui::icons::FldrIcon;

#[cfg(feature = "ui-lab")]
pub mod diagnostic;

/// One native shell entry, ready for rendering (icon already a GPU texture).
#[derive(Clone)]
pub(crate) struct UiNativeItem {
    pub id: u32,
    pub title: String,
    pub verb: Option<String>,
    pub icon: Option<Arc<RenderImage>>,
    pub kind: UiItemKind,
    pub disabled: bool,
    pub is_default: bool,
}

// Shell command ids are bounded; reserve one local id for the combined group.
const OPEN_WITH_GROUP: u32 = 0x10000;
const SORT_GROUP: u32 = 0x10004;
const VIEW_GROUP: u32 = 0x10001;

const MORE_GROUP: u32 = 0x10002;
const CHOOSE_APP: u32 = 0x10003;

fn duplicate_verb(verb: Option<&str>, chooser: bool, copy_path: bool) -> bool {
    verb.is_some_and(|v| v.eq_ignore_ascii_case("FLDR.open")
        || v.eq_ignore_ascii_case("pastelink") || v.eq_ignore_ascii_case("pasteshortcut")
        || (chooser && (v.eq_ignore_ascii_case("openwith") || v.eq_ignore_ascii_case("openas")))
        || (copy_path && ["copyaspath", "windows.copyaspath", "copypath"].iter().any(|name| v.eq_ignore_ascii_case(name))))
}

/// Only the legacy local fallback (e.g. a sidebar path absent from the
/// listing) needs a filesystem probe. Never ask the UI thread to resolve
/// an unknown drive, Windows share, device namespace or network mapping.
#[cfg(windows)]
fn known_local_context_path(path: &std::path::Path, drives: &[fldr_core::fs::mounts::DriveInfo]) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    let Prefix::Disk(letter) = prefix.kind() else { return false };
    path.has_root() && drives.iter().any(|drive| {
        !drive.is_network && !drive.is_removable &&
            matches!(drive.mount_point.components().next(), Some(Component::Prefix(root))
                if matches!(root.kind(), Prefix::Disk(local) if local == letter))
    })
}

fn context_folder_probe(path: &std::path::Path) -> bool {
    #[cfg(windows)]
    if !known_local_context_path(path, &fldr_core::fs::mounts::list_drives()) {
        return false;
    }
    path.is_dir()
}

fn native_open_with(item: &UiNativeItem) -> bool {
    item.verb.as_deref().is_some_and(|verb| verb.eq_ignore_ascii_case("openwith"))
}

fn side_position(left: f32, width: f32, window: f32) -> (f32, f32) {
    let gap = 4.0;
    if left + width * 2.0 + gap <= window - 6.0 {
        (left, left + width + gap)
    } else if left - width - gap >= 6.0 {
        (left, left - width - gap)
    } else {
        (window - 6.0 - gap - width * 2.0, window - 6.0 - width)
    }
}

fn more_rows(title: String, native: &[UiNativeItem], expanded: &HashSet<u32>, loading: bool, rows: &mut Vec<CtxRow>) {
    let open = expanded.contains(&MORE_GROUP);
    let title = if open && loading { format!("{title}...") } else { title };
    rows.push(CtxRow::Native { id: MORE_GROUP, title,
        icon: None, depth: 0, submenu: true, expanded: open, disabled: false, is_default: false });
    if open && !loading {
        push_native_tree(native, 1, expanded, rows);
    }
}

#[derive(Clone)]
pub(crate) enum UiItemKind {
    Normal,
    Separator,
    Submenu { children: Option<Vec<UiNativeItem>> },
}

/// State for the open right-click menu. `None` on `App` when closed.
pub(crate) struct CtxMenuState {
    #[cfg(windows)]
    right_drop: Option<PendingRightDrop>,
    /// Monotonic id; stale `Built` events from a prior open are ignored.
    pub menu_id: u64,
    pub focus: FocusHandle,
    pub input: DgTextInputState,
    pub scroll_top: f32,
    pub side_scroll: f32,
    pub side_drag: Option<f32>,
    pub scroll_motion: RetainedSpring,
    pub input_bounds: Option<gpui::Bounds<Pixels>>,
    pub input_line: Option<gpui::ShapedLine>,
    pub input_scroll_x: f32,
    pub input_drag: bool,
    pub scroll_drag: Option<f32>,
    /// Top-left of the panel, in window-logical pixels.
    pub anchor: Point<Pixels>,
    /// Physical screen pixels for the native `InvokeCommand` (`ptInvoke`).
    pub screen_pt: (i32, i32),
    pub paths: Vec<PathBuf>,
    pub native: Vec<UiNativeItem>,
    /// Promoted prefix of the original native tree. Every command has one row.
    primary_count: usize,
    // A published menu never takes new top-level rows. Commands that miss
    // the first-paint budget remain accessible through More.
    discovering: bool,
    published: bool,
    more_requested: bool,
    origin: fldr_model::pane::TabId,
    private: bool,
    can_bookmark: bool,
    folder: bool,
    archives: bool,
    chooser: bool,
    shell_allowed: bool,
    pub shell_started: Option<Instant>,
    pub loading: bool,
    /// Keyboard cursor into the flattened list of selectable rows.
    pub selected: usize,
    /// Keyboard navigation requested that the selected row be scrolled into view.
    pub scroll_to_selected: bool,
    /// Inline-expanded submenu ids (no query / tree mode).
    pub expanded: HashSet<u32>,
    /// True when opened on empty space (background), not on a file selection.
    pub background: bool,
    /// Extension commands that apply to the current selection (prefix `ext.`).
    pub ext_cmds: Vec<CommandRef>,
    /// Associated system desktop applications for "Open with..."
    pub desktop_apps: Vec<fldr_core::fs::desktop_apps::DesktopApp>,
}

/// FLDR's own commands. Each maps to a label, icon and a boxed gpui action that
/// the root `FLDR` key context handles against the current selection.
#[derive(Clone, Copy, PartialEq)]
enum FldrCmd {
    AddPlace,
    SaveNetworkLocation,
    Park,
    DiskCleanup,
    ProtectFolder,
    UnlockFolder,
    Convert,
    ExtractHere,
    ExtractFolder,
    Open,
    Rename,
    Copy,
    CopyPath,
    CopyCurrentPath,
    Cut,
    Paste,
    #[cfg(windows)]
    PasteShortcut,
    Trash,
    DeletePerm,
    Restore,
    Properties,
    NewFolder,
    NewFile,
    OpenTerminal,
    Refresh,
    SelectAll,
}

fn archive_files(paths: &[PathBuf]) -> bool {
    use fldr_core::fs::archive::{archive_format, ArchiveFormat};
    !paths.is_empty() && paths.iter().all(|path| {
        path.is_absolute() && match archive_format(path) {
            Some(ArchiveFormat::Tar(fldr_core::fs::archive::tar_backend::Compression::Zst)) => false,
            Some(ArchiveFormat::Zip | ArchiveFormat::Tar(_)) => true,
            Some(ArchiveFormat::Rar) => cfg!(feature = "rar"),
            Some(ArchiveFormat::SevenZ) => cfg!(feature = "sevenz"),
            None => false,
        }
    })
}

impl FldrCmd {
    fn allowed_at_server(self, background: bool) -> bool {
        matches!(self, Self::Refresh | Self::SelectAll | Self::SaveNetworkLocation)
            || if background { self == Self::CopyCurrentPath }
            else { matches!(self, Self::Open | Self::CopyPath) }
    }

    fn label(self) -> String {
        match self {
            Self::AddPlace => "Add to Places".into(),
            Self::SaveNetworkLocation => "Save to Network".into(),
            Self::Park => rust_i18n::t!("file_dock_park").into_owned(),
            Self::DiskCleanup => rust_i18n::t!("cleanup_open").to_string(),
            Self::ProtectFolder => rust_i18n::t!("vault_context_protect").to_string(),
            Self::UnlockFolder => rust_i18n::t!("vault_context_unlock").to_string(),
            Self::ExtractHere => rust_i18n::t!("archive_extract_here").into_owned(),
            Self::ExtractFolder => rust_i18n::t!("archive_extract_folder").into_owned(),
            Self::Convert => rust_i18n::t!("convert_title").to_string(),
            Self::Open => rust_i18n::t!("root_open").to_string(),
            Self::Rename => rust_i18n::t!("root_rename").to_string(),
            Self::CopyPath => "Copy Path".into(),
            Self::CopyCurrentPath => "Copy Current Folder Path".into(),
            Self::Copy => rust_i18n::t!("root_copy").to_string(),
            Self::NewFolder => rust_i18n::t!("root_new_folder").to_string(),
            Self::NewFile => rust_i18n::t!("cmd_files_create_file_title").to_string(),
            Self::OpenTerminal => rust_i18n::t!("cmd_files_open_terminal_title").to_string(),
            Self::Refresh => rust_i18n::t!("cmd_nav_refresh_title").to_string(),
            Self::SelectAll => rust_i18n::t!("root_select_all").to_string(),
            Self::Cut => rust_i18n::t!("root_cut").to_string(),
            Self::Paste => rust_i18n::t!("root_paste").to_string(),
            #[cfg(windows)]
            Self::PasteShortcut => rust_i18n::t!("cmd_paste_shortcut_title").to_string(),
            Self::Trash => rust_i18n::t!("ctx_delete").to_string(),
            Self::DeletePerm => rust_i18n::t!("root_delete_permanently").to_string(),
            Self::Restore => rust_i18n::t!("root_restore").to_string(),
            Self::Properties => rust_i18n::t!("root_properties").to_string(),
        }
    }
    fn icon(self) -> Option<FldrIcon> {
        match self {
            Self::AddPlace => Some(FldrIcon::Folder),
            Self::SaveNetworkLocation => Some(FldrIcon::GlobeSimple),
            Self::Park => Some(FldrIcon::TrayArrowDown),
            Self::DiskCleanup => Some(FldrIcon::HardDrive),
            Self::ProtectFolder | Self::UnlockFolder => Some(FldrIcon::Lock),
            Self::ExtractHere | Self::ExtractFolder => Some(FldrIcon::Folder),
            Self::Convert => Some(FldrIcon::ArrowClockwise),
            Self::Open => Some(FldrIcon::Eye),
            Self::Rename => Some(FldrIcon::PencilSimple),
            Self::Copy | Self::CopyPath | Self::CopyCurrentPath => Some(FldrIcon::Copy),
            Self::Cut => Some(FldrIcon::Scissors),
            Self::Paste => Some(FldrIcon::Clipboard),
            #[cfg(windows)]
            Self::PasteShortcut => Some(FldrIcon::Copy),
            Self::Trash => Some(FldrIcon::Trash),
            Self::DeletePerm => Some(FldrIcon::X),
            Self::Restore => Some(FldrIcon::ArrowCounterClockwise),
            Self::Properties => Some(FldrIcon::Gear),
            Self::NewFolder => Some(FldrIcon::Folder),
            Self::NewFile => Some(FldrIcon::File),
            Self::OpenTerminal => Some(FldrIcon::Lightning),
            Self::Refresh => Some(FldrIcon::ArrowClockwise),
            Self::SelectAll => Some(FldrIcon::SelectionAll),
        }
    }

    fn command_id(self) -> &'static str {
        match self {
            Self::AddPlace => "places.add",
            Self::SaveNetworkLocation => "network.save-location",
            Self::Park => "files.park-in-dock",
            Self::DiskCleanup => "disk.cleanup",
            Self::ProtectFolder => "vault.protect",
            Self::UnlockFolder => "vault.unlock",
            Self::ExtractHere => "files.extract-here",
            Self::ExtractFolder => "files.extract-folder",
            Self::Convert => "files.convert",
            Self::Open => "selection.open",
            Self::Rename => "files.rename",
            Self::CopyPath => "files.copy-path",
            Self::CopyCurrentPath => "files.copy-current-path",
            Self::Copy => "files.copy",
            Self::Cut => "files.cut",
            Self::Paste => "files.paste",
            #[cfg(windows)]
            Self::PasteShortcut => "files.paste-shortcut",
            Self::Trash => "files.trash",
            Self::DeletePerm => "files.delete",
            Self::Refresh => "nav.refresh",
            Self::SelectAll => "edit.select-all",
            Self::Restore => "recycle.restore",
            Self::Properties => "files.properties",
            Self::NewFolder => "files.create-folder",
            Self::NewFile => "files.create-file",
            Self::OpenTerminal => "files.open-terminal",
        }
    }
}

// Match the Details header, including Type's extension ordering.
const SORT_COLUMNS: [SortColumn; 4] = [
    SortColumn::Name, SortColumn::Size, SortColumn::Modified, SortColumn::Extension,
];

fn sort_label(col: &SortColumn) -> String {
    match col {
        SortColumn::Name => rust_i18n::t!("column_name").into_owned(),
        SortColumn::Size => rust_i18n::t!("column_size").into_owned(),
        SortColumn::Modified => "Date modified".into(),
        SortColumn::Extension => rust_i18n::t!("column_type").into_owned(),
        _ => unreachable!("only browser sort columns are offered"),
    }
}

// Shared by every normal menu before adding selection-specific commands.
// A right-drag operation returns its own rows before this point.
fn browser_controls(
    expanded: &HashSet<u32>,
    view: ViewPreset,
    server: bool,
    flat_only: bool,
    current: Option<(&SortColumn, &SortDir)>,
) -> Vec<CtxRow> {
    let group = |id, title, disabled| CtxRow::Native {
        id, title, icon: None, depth: 0, submenu: true,
        expanded: expanded.contains(&id), disabled, is_default: false,
    };
    let mut rows = vec![group(VIEW_GROUP, rust_i18n::t!("ctx_view").to_string(), false)];
    if expanded.contains(&VIEW_GROUP) {
        let mut add_view = |preset| rows.push(CtxRow::View {
            preset, active: view == preset, depth: 1,
            enabled: !flat_only || !matches!(preset, ViewPreset::Tree | ViewPreset::Columns),
        });
        if matches!(view, ViewPreset::Pc(_)) {
            for mode in PcView::ALL { add_view(ViewPreset::Pc(mode)); }
        } else {
            for &preset in VIEW_PRESETS { add_view(preset); }
        }
    }
    let pc = matches!(view, ViewPreset::Pc(_));
    rows.push(group(SORT_GROUP, "Sort".into(), pc || current.is_none()));
    if let Some((selected, dir)) = current.filter(|_| expanded.contains(&SORT_GROUP) && !pc) {
        for column in SORT_COLUMNS {
            rows.push(CtxRow::Sort {
                enabled: !server || column == SortColumn::Name,
                current: (&column == selected).then(|| dir.clone()),
                column,
            });
        }
    }
    rows
}

/// Explorer-style View presets shared by item and background menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewPreset {
    Pc(PcView),
    IconsXl,
    IconsLarge,
    IconsMedium,
    IconsSmall,
    List,
    Details,
    Tree,
    Columns,
}

const VIEW_PRESETS: &[ViewPreset] = &[
    ViewPreset::IconsXl,
    ViewPreset::IconsLarge,
    ViewPreset::IconsMedium,
    ViewPreset::IconsSmall,
    ViewPreset::List,
    ViewPreset::Details,
    ViewPreset::Tree,
    ViewPreset::Columns,
];

impl ViewPreset {
    fn label(self) -> String {
        match self {
            Self::Pc(mode) => {
                let (label, _) = crate::ui::view_mode_selector::pc_label_icon(mode);
                rust_i18n::t!(label).to_string()
            }
            Self::IconsXl => rust_i18n::t!("view_icons_xl").to_string(),
            Self::IconsLarge => rust_i18n::t!("view_icons_large").to_string(),
            Self::IconsMedium => rust_i18n::t!("view_icons_medium").to_string(),
            Self::IconsSmall => rust_i18n::t!("view_icons_small").to_string(),
            Self::List => rust_i18n::t!("view_list").to_string(),
            Self::Details => rust_i18n::t!("view_details").to_string(),
            Self::Tree => rust_i18n::t!("view_tree").to_string(),
            Self::Columns => rust_i18n::t!("view_columns").to_string(),
        }
    }
    fn icon(self) -> FldrIcon {
        match self {
            Self::Pc(mode) => crate::ui::view_mode_selector::pc_label_icon(mode).1,
            Self::IconsXl | Self::IconsLarge | Self::IconsMedium | Self::IconsSmall => FldrIcon::Grid,
            Self::List => FldrIcon::List,
            Self::Details => FldrIcon::Details,
            Self::Tree => FldrIcon::TreeStructure,
            Self::Columns => FldrIcon::Columns,
        }
    }
    /// Grid thumbnail size; these land on the toolbar slider's 16px steps.
    fn thumbnail_size(self) -> Option<f32> {
        match self {
            Self::IconsXl => Some(256.0),
            Self::IconsLarge => Some(160.0),
            Self::IconsMedium => Some(96.0),
            Self::IconsSmall => Some(64.0),
            _ => None,
        }
    }
    fn view_mode(self) -> ViewMode {
        match self {
            Self::List => ViewMode::List,
            Self::Details => ViewMode::Details,
            Self::Tree => ViewMode::Tree,
            Self::Columns => ViewMode::Miller,
            _ => ViewMode::Grid,
        }
    }
    /// The preset that best describes a pane's current view.
    fn current(mode: &ViewMode, thumbnail_size: f32) -> Self {
        match mode {
            ViewMode::List => Self::List,
            ViewMode::Details => Self::Details,
            ViewMode::Tree => Self::Tree,
            ViewMode::Miller => Self::Columns,
            ViewMode::Grid => VIEW_PRESETS
                .iter()
                .copied()
                .filter_map(|preset| preset.thumbnail_size().map(|size| (preset, (size - thumbnail_size).abs())))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map_or(Self::IconsMedium, |(preset, _)| preset),
        }
    }
}

/// FLDR items for normal directory views. `true` = separator follows the item.
const FLDR_ITEMS: &[(FldrCmd, bool)] = &[
    (FldrCmd::Open, false),
    (FldrCmd::Convert, false),
    (FldrCmd::Rename, true),
    (FldrCmd::Copy, false),
    (FldrCmd::CopyPath, false),
    (FldrCmd::Cut, false),
    (FldrCmd::Park, false),
    (FldrCmd::Paste, true),
    #[cfg(windows)]
    (FldrCmd::PasteShortcut, true),
    (FldrCmd::Trash, true),
    (FldrCmd::Properties, false),
];

/// FLDR items shown when the current tab is the Recycle Bin.
const FLDR_ITEMS_RECYCLE: &[(FldrCmd, bool)] = &[
    (FldrCmd::Restore, false),
    (FldrCmd::Cut, false),
    (FldrCmd::DeletePerm, true),
    (FldrCmd::Properties, false),
];

/// FLDR items shown on right-click on empty background (no file selection).
const FLDR_ITEMS_BACKGROUND: &[(FldrCmd, bool)] = &[
    (FldrCmd::NewFile, false),
    (FldrCmd::NewFolder, false),
    (FldrCmd::CopyCurrentPath, false),
    (FldrCmd::OpenTerminal, true),
    (FldrCmd::Paste, false),
    #[cfg(windows)]
    (FldrCmd::PasteShortcut, false),
    (FldrCmd::Refresh, false),
    (FldrCmd::SelectAll, false),
];

/// A logical (non-element) row, recomputed each frame and shared by the renderer
/// and the keyboard handler so selection indices always agree.
#[derive(Clone)]
enum CtxRow {
    Separator,
    Loading,
    Disabled(FldrCmd),
    Fldr {
        cmd: FldrCmd,
    },
    Ext {
        ext_id: String,
        cmd_id: String,
        title: String,
    },
    Native {
        id: u32,
        title: String,
        icon: Option<Arc<RenderImage>>,
        depth: u8,
        submenu: bool,
        expanded: bool,
        disabled: bool,
        is_default: bool,
    },
    DesktopApp {
        app: fldr_core::fs::desktop_apps::DesktopApp,
        depth: u8,
    },
    Sort {
        column: SortColumn,
        current: Option<SortDir>,
        enabled: bool,
    },
    View {
        preset: ViewPreset,
        active: bool,
        depth: u8,
        enabled: bool,
    },
}

impl CtxRow {
    fn selectable(&self) -> bool {
        matches!(
            self,
            CtxRow::Fldr { .. }
                | CtxRow::Ext { .. }
                | CtxRow::Native { disabled: false, .. }
                | CtxRow::DesktopApp { .. }
                | CtxRow::Sort { enabled: true, .. }
                | CtxRow::View { enabled: true, .. }
        )
    }
}

#[cfg(windows)]
pub(crate) struct PendingRightDrop {
    pub network: Option<(fldr_model::network::ConnectionId, u64, fldr_core::network::Operation)>,
    pub paths: Vec<PathBuf>,
    pub dest: PathBuf,
    pub from_self: bool,
    pub allowed: windows::Win32::System::Ole::DROPEFFECT,
    pub copy_here: bool,
    pub move_here: bool,
    pub shortcut_here: bool,
    pub anchor: Point<Pixels>,
}

impl App {
    #[cfg(windows)]
    pub(crate) fn open_pending_right_drop(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drop) = self.pending_right_drop.take() else { return; };
        self.close_ctx_menu(cx);
        self.close_type_filter_menu(cx);
        self.close_breadcrumb_menu(cx);
        self.ctx_menu_seq += 1;
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.ctx_menu = Some(CtxMenuState {
            menu_id: self.ctx_menu_seq,
            focus,
            input: DgTextInputState::new(""),
            scroll_top: 0.0,
            side_scroll: 0.0, side_drag: None,
            scroll_motion: RetainedSpring::new(0.0, Instant::now()),
            input_bounds: None,
            input_line: None,
            input_scroll_x: 0.0,
            input_drag: false,
            scroll_drag: None,
            anchor: drop.anchor,
            screen_pt: cursor_screen_pos(),
            paths: Vec::new(),
            native: Vec::new(),
            primary_count: 0, discovering: false, published: false, more_requested: false,
            origin: self.state.focused_tile,
            archives: false,
            private: false, can_bookmark: false, folder: false, chooser: false, shell_allowed: false,
            shell_started: None, loading: false,
            selected: 0,
            scroll_to_selected: true,
            expanded: HashSet::new(),
            background: false,
            ext_cmds: Vec::new(),
            desktop_apps: Vec::new(),
            right_drop: Some(drop),
        });
        self.notify_all_panes(cx);
        cx.notify();
    }
    /// Open the right-click menu for `paths` anchored at `anchor` (window-logical
    /// px). Build once for a bounded local selection. Background, drive,
    /// UNC and large menus keep the lazy More options path.
    pub(crate) fn open_ctx_menu(
        &mut self,
        paths: Vec<PathBuf>,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.suppress_next_shell_ctx_menu {
            self.suppress_next_shell_ctx_menu = false;
            self.close_ctx_menu(cx);
            return;
        }
        if paths.is_empty() {
            return;
        }
        self.close_type_filter_menu(cx);
        self.close_breadcrumb_menu(cx);
        if self.ctx_menu.is_some() { self.close_ctx_menu(cx); }
        self.ctx_menu_seq += 1;
        let menu_id = self.ctx_menu_seq;

        let native = Vec::new();
        // Physical screen pixels for the eventual native invoke.
        let screen_pt = cursor_screen_pos();

        // Same-parent grouping: the native shell menu needs one parent folder.
        // If the selection spans parents we still show FLDR items (native empty).
        let drive = paths.len() == 1 && fldr_core::cleanup::is_drive_root(&paths[0]);
        let same_parent = paths
            .first()
            .and_then(|p| p.parent())
            .map(|p0| paths.iter().all(|p| p.parent() == Some(p0)))
            .unwrap_or(false);

        let is_recycle_bin = self
            .state
            .active_tab_data()
            .is_some_and(|t| matches!(t.location, fldr_model::location::Location::RecycleBin));

        let is_network_root = paths.iter().any(|path| fldr_model::location::is_network_root(path));
        let virtual_members = self.state.active_tab_data().is_some_and(|tab| tab.location.is_archive());
        let private = paths.iter().any(|p| fldr_core::vault::is_private_path(p));
        #[cfg(windows)]
        let shell_allowed = self.shell_menu.is_some() && (drive || same_parent)
            && !virtual_members && !is_recycle_bin && !is_network_root && !private;
        #[cfg(not(windows))]
        let shell_allowed = false;

        // Resolve directory membership once. Multi-selection used to rescan
        // the listing and allocate every path on every menu paint.
        let selected_kind = self.state.active_tab_state().and_then(|tab| {
            let [path] = paths.as_slice() else { return None };
            let entry = tab.entries.get(*tab.selection.selected.iter().next()?)?;
            entry.matches_path(path).then(|| entry.kind())
        });
        let directories = self.state.active_tab_state().map(|tab| {
            tab.entries.iter().chain(tab.miller.columns.iter().flat_map(|c| c.entries.iter()))
                .filter(|e| e.kind() == fldr_model::file_entry::FileKind::Dir)
        });
        let mut remaining: HashSet<&std::path::Path> = HashSet::new();
        let can_bookmark = match paths.as_slice() {
            [_] if selected_kind.is_some() => selected_kind == Some(fldr_model::file_entry::FileKind::Dir),
            [path] => drive || directories.is_some_and(|mut dirs| dirs.any(|e| e.matches_path(path))),
            _ => {
                remaining.extend(paths.iter().map(PathBuf::as_path));
                for entry in directories.into_iter().flatten() {
                    remaining.remove(entry.path().as_path());
                    if remaining.is_empty() { break; }
                }
                remaining.is_empty()
            }
        };
        let folder = paths.len() == 1 && !drive && !virtual_members && !is_network_root
            && !private && !is_recycle_bin && (can_bookmark || (selected_kind != Some(fldr_model::file_entry::FileKind::File) && context_folder_probe(&paths[0])));
        let chooser = shell_allowed && !folder && !drive && paths.len() == 1;

        let selection: Vec<(Option<String>, bool)> = paths
            .iter()
            .map(|p| {
                (
                    p.extension().map(|e| e.to_string_lossy().to_lowercase()),
                    if paths.len() == 1 { folder || can_bookmark } else { !remaining.contains(p.as_path()) },
                )
            })
            .collect();
        let archives = selection.iter().all(|(_, dir)| !dir) && archive_files(&paths);
        let ext_cmds = if virtual_members || drive || is_network_root || private {
            Vec::new()
        } else {
            self.ext_registry.context_commands_for(&selection)
        };
        let desktop_apps = if cfg!(windows) || virtual_members || drive || paths.is_empty() || is_recycle_bin || is_network_root || private {
            Vec::new()
        } else {
            paths
                .first()
                .map(|p| fldr_core::fs::desktop_apps::apps_for_file(p))
                .unwrap_or_default()
        };

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.ctx_menu = Some(CtxMenuState {
            #[cfg(windows)]
            right_drop: None,
            menu_id,
            focus,
            input: DgTextInputState::new(""),
            scroll_top: 0.0,
            side_scroll: 0.0, side_drag: None,
            scroll_motion: RetainedSpring::new(0.0, Instant::now()),
            input_bounds: None,
            input_line: None,
            input_scroll_x: 0.0,
            input_drag: false,
            scroll_drag: None,
            anchor,
            screen_pt,
            paths,
            native,
            primary_count: 0, discovering: false, published: false, more_requested: false,
            origin: self.state.focused_tile,
            private, can_bookmark, folder, archives, chooser, shell_allowed,
            shell_started: None, loading: false,
            selected: 0,
            scroll_to_selected: true,
            expanded: HashSet::new(),
            background: false,
            ext_cmds,
            desktop_apps,
        });
        #[cfg(windows)]
        if shell_allowed && !drive && self.ctx_menu.as_ref().is_some_and(|m| primary_selection(&m.paths)) {
            self.start_shell_build(true);
        }
        // Cached pane content must drop its tooltip builder even if the pointer
        // has not moved (including a menu opened from the keyboard).
        self.notify_all_panes(cx);
        cx.notify();
    }

    /// Close the menu, dismissing the worker's COM objects (Windows).
    pub(crate) fn close_ctx_menu(&mut self, cx: &mut Context<Self>) {
        if self.ctx_menu.is_some() {
            self.cancel_command_shortcut_capture();
        }
        if let Some(state) = self.ctx_menu.take() {
            #[cfg(windows)]
            if let Some(handle) = self.shell_menu.as_ref().filter(|_| state.shell_started.is_some()) {
                handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id: state.menu_id });
            }
            let _ = state;
        }

        cx.notify();
    }

    /// The existing foreground drain drives only blink edges, not continuous frames.
    pub(crate) fn tick_ctx_menu_timeout(&mut self) -> bool {
        let Some(menu) = self.ctx_menu.as_mut() else {
            return false;
        };
        if menu.loading
            && menu.shell_started.is_some_and(|t| t.elapsed() >= std::time::Duration::from_secs(5))
        {
            // Preserve published rows and their live action IDs. A slow
            // extension must not move the menu or invalidate its prefix.
            menu.published = true;
            menu.expanded.remove(&MORE_GROUP);
            menu.loading = false;
            return true;
        }

        false
    }

    /// Drain shell-worker events into the open menu. Returns whether anything
    /// changed (so the event-driven drain repaints). Windows-only.
    #[cfg(windows)]
    pub(crate) fn drain_shell_menu_events(&mut self, cx: &mut Context<Self>) -> bool {
        use crate::shell_menu::ShellMenuEvent;
        let Some(handle) = self.shell_menu.clone() else {
            return false;
        };
        let events = handle.drain_events();
        if events.is_empty() {
            return false;
        }
        let mut dirty = false;
        for ev in events {
            match ev {
                ShellMenuEvent::Deferred { id } => {
                    if let Some(m) = self.ctx_menu.as_mut().filter(|m| m.menu_id == id && m.loading) {
                        m.loading = false;
                        m.shell_started = None;
                        m.discovering = false;
                        if m.expanded.contains(&MORE_GROUP) { self.start_shell_build(false); }
                        dirty = true;
                    }
                }
                ShellMenuEvent::Built { id, mut items, primary } => {
                    let stale = !self.ctx_menu.as_ref().is_some_and(|m|
                        m.menu_id == id && m.shell_started.is_some());
                    if stale {
                        handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id });
                        continue;
                    }
                    if self.ctx_menu.as_ref().is_some_and(|menu| !menu.background) {
                        // Only the selection menu provides FLDR Properties.
                        // Keep the native action in background menus and submenus.
                        if let Some(menu) = self.ctx_menu.as_ref() {
                            let copy_path = fldr_model::file_presentation::copy_path(&menu.paths).is_some();
                            items.retain(|item| !native_properties_item(item)
                                && !duplicate_verb(item.verb.as_deref(), menu.chooser, copy_path));
                        }
                    }
                    if self.ctx_menu.as_ref().is_some_and(|m| m.background) {
                        items.retain(|item| !duplicate_verb(item.verb.as_deref(), false, true));
                    }
                    let mut ui = native_items_to_ui(items, cx);
                    if let Some(m) = self.ctx_menu.as_mut() {
                        if m.discovering {
                            if !m.published {
                                m.primary_count = partition_primary(&mut ui, &primary);
                            }
                            m.native = ui;
                            m.discovering = false;
                        } else {
                            // Keep every classic provider, even a similarly named
                            // legacy popup that may expose additional commands.
                            m.native.extend(ui);
                        }
                        m.loading = false;
                        if m.expanded.contains(&MORE_GROUP) && !m.more_requested {
                            self.start_shell_build(false);
                        }
                    }
                    dirty = true;
                }
                ShellMenuEvent::SubmenuExpanded { id, item_id, items } => {
                    if self.ctx_menu.as_ref().map(|m| m.menu_id) != Some(id) {
                        continue;
                    }
                    let ui = native_items_to_ui(items, cx);
                    if let Some(m) = self.ctx_menu.as_mut() {
                        let mut slot = Some(ui);
                        fill_submenu(&mut m.native, item_id, &mut slot);
                    }
                    dirty = true;
                }
                ShellMenuEvent::InvokeDone { id, result } => {
                    if let Err(e) = result {
                        tracing::warn!(menu_id = id, "shell invoke failed: {e}");
                    }
                    handle.send(crate::shell_menu::ShellMenuRequest::Dismiss { id });
                    if self.ctx_menu.as_ref().map(|m| m.menu_id) == Some(id) {
                        self.ctx_menu = None;
                    }
                    dirty = true;
                }
            }
        }
        if dirty {
            cx.notify();
        }
        dirty
    }

    /// The focus handle of the context menu, for `sync_overlay_focus`.
    pub(crate) fn ctx_menu_focus(&self, cx: &Context<Self>) -> Option<FocusHandle> {
        let _ = cx;
        self.ctx_menu.as_ref().map(|menu| menu.focus.clone())
    }

    /// Build the command and native submenu tree.
    fn ctx_menu_rows(&self) -> Vec<CtxRow> {
        let Some(state) = self.ctx_menu.as_ref() else {
            return Vec::new();
        };
        let is_recycle_bin = self.tab_data_for(state.origin)
            .is_some_and(|t| matches!(t.location, fldr_model::location::Location::RecycleBin));
        #[cfg(windows)]
        if let Some(drop) = &state.right_drop {
            let row = |id: u32, title: String, enabled: bool| CtxRow::Native {
                id, title, icon: None, depth: 0,
                submenu: false, expanded: false,
                disabled: !enabled, is_default: false,
            };
            let mut rows = Vec::new();
            if drop.network.is_some() {
                return vec![
                    row(1, rust_i18n::t!("dnd_intent_copy").to_string(), true),
                    CtxRow::Separator,
                    row(4, rust_i18n::t!("root_cancel").to_string(), true),
                ];
            }
            let staged = crate::dnd::windows::staged_archive_drag(&drop.paths, drop.from_self);
            if staged || archive_files(&drop.paths) {
                rows.push(row(5, rust_i18n::t!("archive_extract_here").to_string(), drop.copy_here));
                if !staged {
                    rows.push(row(6, rust_i18n::t!("archive_extract_folder").to_string(), drop.copy_here));
                    rows.push(CtxRow::Separator);
                }
            }
            if !staged {
                rows.push(row(1, rust_i18n::t!("dnd_intent_copy").to_string(), drop.copy_here));
                rows.push(row(2, rust_i18n::t!("dnd_intent_move").to_string(), drop.move_here));
                rows.push(row(3, rust_i18n::t!("dnd_intent_link").to_string(), drop.shortcut_here));
            }
            rows.push(CtxRow::Separator);
            rows.push(row(4, rust_i18n::t!("root_cancel").to_string(), true));
            return rows;
        }

        let pc_background = state.background && self.is_pc_pane(state.origin);
        let mut fldr_items = if pc_background {
            &[(FldrCmd::Refresh, true), (FldrCmd::Properties, false)][..]
        } else if state.background {
            FLDR_ITEMS_BACKGROUND
        } else if is_recycle_bin {
            FLDR_ITEMS_RECYCLE
        } else {
            FLDR_ITEMS
        }.to_vec();
        // Virtual backgrounds have no filesystem destination for Paste or New.
        if state.background && state.paths.is_empty() && !pc_background {
            fldr_items.retain(|(cmd, _)| matches!(cmd, FldrCmd::Refresh | FldrCmd::SelectAll));
        }
        let server = self.is_network_server_pane(state.origin)
            || (state.background && state.paths.iter().any(|path|
                fldr_model::location::network_server_root(path).is_some()));
        let network_items = !state.background && state.paths.iter()
            .any(|path| fldr_model::location::is_network_root(path));
        let can_add_place = if state.background {
            server || self.tab_data_for(state.origin).is_some_and(|tab| tab.location.fs_dir().is_some())
        } else { state.can_bookmark };
        let drive_root = cfg!(windows)
            && !state.background
            && state.paths.len() == 1
            && fldr_core::cleanup::is_drive_root(&state.paths[0]);
        if drive_root {
            fldr_items = vec![
                (FldrCmd::Open, false),
                (FldrCmd::DiskCleanup, true),
                (FldrCmd::CopyPath, false),
                (FldrCmd::Properties, false),
            ];
            if self.is_pc_pane(state.origin) && fldr_core::fs::mounts::list_drives().iter()
                .any(|drive| drive.mount_point == state.paths[0] && drive.is_network) {
                fldr_items.retain(|(cmd, _)| *cmd != FldrCmd::DiskCleanup);
            }
        }
        fldr_items.retain(|(cmd, _)| match cmd {
            FldrCmd::CopyPath => !is_recycle_bin && (drive_root || server || network_items || self.tab_data_for(state.origin).is_some_and(|t|
                matches!(t.location, fldr_model::location::Location::Directory(_))))
                && fldr_model::file_presentation::copy_path(&state.paths).is_some(),
            FldrCmd::CopyCurrentPath => server || crate::input::shortcuts::current_path_copy_action(
                self.tab_data_for(state.origin).map(|tab| &tab.location),
            ).is_some(),
            _ => true,
        });
        if !network_items && !state.background && !is_recycle_bin && !drive_root {
            if state.private {
                fldr_items = vec![(FldrCmd::UnlockFolder, false)];
            } else if state.folder
                && self.tab_data_for(state.origin).is_some_and(|t| !t.location.is_archive()) {
                fldr_items.insert(2, (FldrCmd::ProtectFolder, false));
                if !fldr_core::vault::live::is_private(&state.paths[0]) {
                    fldr_items.insert(1, (FldrCmd::OpenTerminal, false));
                }
            }
        }

        if !self.tab_data_for(state.origin).is_some_and(|tab| matches!(tab.location, fldr_model::location::Location::Directory(_))) {
            fldr_items.retain(|(cmd, _)| *cmd != FldrCmd::Park);
        }
        if can_add_place && !is_recycle_bin {
            let cmd = if server || network_items { FldrCmd::SaveNetworkLocation } else { FldrCmd::AddPlace };
            fldr_items.push((cmd, false));
        }
        if server || network_items {
            fldr_items.retain(|(cmd, _)| cmd.allowed_at_server(state.background));
            if server {
                if !state.background {
                    fldr_items.push((FldrCmd::Refresh, false));
                }
            }
        }
        if self.tab_data_for(state.origin).is_some_and(|t| t.location.is_archive()) {
            fldr_items.retain(|(cmd, _)| matches!(cmd, FldrCmd::Open | FldrCmd::Copy | FldrCmd::Refresh | FldrCmd::SelectAll));
        } else if !state.background && !is_recycle_bin && !server && !network_items
            && state.archives && !can_add_place
            && !state.private
        {
            fldr_items.splice(1..1, [(FldrCmd::ExtractHere, false), (FldrCmd::ExtractFolder, true)]);
        }
        let pane = self.tab_data_for(state.origin);
        let current_view = if self.is_pc_pane(state.origin) {
            ViewPreset::Pc(self.state.settings.pc_view)
        } else {
            pane.map_or(ViewPreset::Details, |tab| ViewPreset::current(&tab.view_mode, tab.thumbnail_size))
        };
        #[cfg(feature = "provider-host")]
        let flat_only = pane.is_some_and(|tab| matches!(tab.location, fldr_model::location::Location::Remote { .. }));
        #[cfg(not(feature = "provider-host"))]
        let flat_only = false;
        let rows = {
            let mut rows = browser_controls(&state.expanded, current_view, server, flat_only,
                pane.map(|t| (&t.sort_col, &t.sort_dir)));
            rows.push(CtxRow::Separator);
            for (cmd, sep_after) in &fldr_items {
                #[cfg(windows)]
                if *cmd == FldrCmd::PasteShortcut && !self.can_paste_shortcuts() {
                    rows.push(CtxRow::Disabled(*cmd));
                    if *sep_after { rows.push(CtxRow::Separator); }
                    continue;
                }
                rows.push(CtxRow::Fldr { cmd: *cmd });
                if *cmd == FldrCmd::Open && state.chooser && state.desktop_apps.is_empty() {
                    rows.push(CtxRow::Native { id: CHOOSE_APP, title: rust_i18n::t!("open_with").to_string(),
                        icon: None, depth: 0, submenu: false, expanded: false, disabled: false, is_default: false });
                } else if *cmd == FldrCmd::Open && (!state.desktop_apps.is_empty()) {
                    let expanded = state.expanded.contains(&OPEN_WITH_GROUP);
                    rows.push(CtxRow::Native { id: OPEN_WITH_GROUP, title: rust_i18n::t!("open_with").to_string(), icon: None,
                        depth: 0, submenu: true, expanded, disabled: false, is_default: false });
                    if expanded {
                        for app in &state.desktop_apps {
                            rows.push(CtxRow::DesktopApp { app: app.clone(), depth: 1 });
                        }
                        for native in state.native.iter().filter(|item| native_open_with(item)) {
                            match &native.kind {
                                UiItemKind::Submenu { children: Some(children) } => push_native_tree(children, 1, &state.expanded, &mut rows),
                                UiItemKind::Submenu { children: None } => rows.push(CtxRow::Loading),
                                _ => push_native_tree(std::slice::from_ref(native), 1, &state.expanded, &mut rows),
                            }
                        }
                    }
                }
                if *sep_after {
                    rows.push(CtxRow::Separator);
                }
            }
            if !state.ext_cmds.is_empty() {
                rows.push(CtxRow::Separator);
                for cmd in &state.ext_cmds {
                    rows.push(CtxRow::Ext {
                        ext_id: cmd.ext_id.clone(),
                        cmd_id: cmd.command.id.clone(),
                        title: cmd.command.title.clone(),
                    });
                }
            }
            let (primary, secondary) = state.native.split_at(state.primary_count);
            if !primary.is_empty() {
                rows.push(CtxRow::Separator);
                push_native_tree(primary, 0, &state.expanded, &mut rows);
            }
            if state.shell_allowed {
                rows.push(CtxRow::Separator);
                more_rows(rust_i18n::t!("ctx_more_options").to_string(), secondary, &state.expanded, state.loading, &mut rows);
            }
            rows
        };
        sanitize_separators(rows)
    }

    /// Render the context-menu overlay layer (scrim + anchored panel).
    pub(crate) fn render_ctx_menu_layer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Retain focus and outside-click dismissal during discovery, but never
        // lay out invisible, clickable command rows. The worker wakes us on
        // completion. A stalled provider cannot block the first frame forever.
        let view = cx.entity();
        let scrim = div()
            .id("ctx-menu-scrim")
            .absolute().inset_0().size_full()
            .on_mouse_down(MouseButton::Left, {
                let v = view.clone();
                move |_e, _w, cx| v.update(cx, |this, cx| this.close_ctx_menu(cx))
            })
            .on_mouse_down(MouseButton::Right, {
                let v = view.clone();
                move |_e, _w, cx| v.update(cx, |this, cx| this.close_ctx_menu(cx))
            });
        if let Some(menu) = self.ctx_menu.as_mut() {
            if !menu.published && menu.discovering && menu.shell_started
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(400))
            {
                window.request_animation_frame();
                return gpui::deferred(scrim.track_focus(&menu.focus)).priority(2).into_any_element();
            }
            menu.published = true;
        }
        let (fg, muted, border, accent, accent_fg, bg, radius) = {
            let t = cx.theme();
            (
                t.popover_foreground,
                t.muted_foreground,
                t.border,
                t.accent,
                t.accent_foreground,
                t.popover,
                f32::from(t.radius),
            )
        };
        let rows = self.ctx_menu_rows();
        let selectable_count = rows.iter().filter(|row| row.selectable()).count();
        if let Some(state) = self.ctx_menu.as_mut() {
            if selectable_count == 0 {
                state.selected = 0;
            } else if state.selected >= selectable_count {
                state.selected = selectable_count - 1;
                state.scroll_to_selected = true;
            }
        }
        let state = self.ctx_menu.as_ref();
        let reveal_ms = f32::MAX;
        let (anchor, selected) = state
            .map(|s| (s.anchor, s.selected))
            .unwrap_or((Point::default(), 0));

        // Clamp the panel into the window so it never spills off an edge.
        let win = window.bounds().size;
        let zoom = f32::from(window.rem_size()) / crate::ui::BASE_PX;
        #[cfg(windows)]
        let compact = state.is_some_and(|s| s.right_drop.is_some());
        #[cfg(not(windows))]
        let compact = false;

        let menu_width = if compact { 220.0 } else { 340.0 };
        let width = (menu_width * zoom).min((f32::from(win.width) - 12.0).max(1.0));
        let (ax, ay) = (f32::from(anchor.x), f32::from(anchor.y));
        let (ww, wh) = (f32::from(win.width), f32::from(win.height));

        let split = rows.iter().position(|row| matches!(row,
            CtxRow::Native { id: MORE_GROUP, expanded: true, depth: 0, .. }))
            .map_or(rows.len(), |index| index + 1);
        let has_side = split < rows.len();
        let width = if has_side { width.min(((ww - 16.0) / 2.0).max(1.0)) } else { width };
        let height = |items: &[CtxRow]| (items.iter().map(ctx_row_height).sum::<f32>() + 8.0) * zoom;
        let content_h = height(&rows[..split]);
        let side_content = height(&rows[split..]);
        let max_h = (wh - 12.0).max(1.0);
        // Include the bottom border so a fitting list does not acquire a
        // one-pixel overflow and paint an unnecessary full-height scrollbar.
        let est_h = (content_h + zoom).min(max_h);
        let list_h = est_h;
        let side_h = (side_content + zoom).min(max_h);
        let left = ax.min((ww - width - 6.0).max(6.0)).max(6.0);
        let (left, side_left) = if has_side { side_position(left, width, ww) } else { (left, 0.0) };
        let top = ay.min((wh - est_h - 6.0).max(6.0)).max(6.0);

        // Logical rows remain the command authority; DG only receives ink and ids.
        let selected_child_idx = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.selectable())
            .nth(selected)
            .map(|(index, _)| index);
        let mut ink = Vec::with_capacity(rows.len());
        for (index, row) in rows.iter().enumerate() {
            use crate::ui::dg::menu::{MenuIcon, MenuRow, MenuRowKind};
            let mut item = MenuRow {
                kind: MenuRowKind::Item,
                label: "".into(),
                icon: None,
                shortcut: None,
                shortcut_editable: false,
                shortcut_recording: false,
                depth: 0,
                disabled: false,
                emphasized: false,
                submenu: false,
                expanded: false,
            };
            match row {
                CtxRow::Separator => item.kind = MenuRowKind::Separator,
                CtxRow::Loading => {
                    item.kind = MenuRowKind::Loading;
                    item.label = rust_i18n::t!("palette_searching").to_string().into();
                }
                CtxRow::Disabled(cmd) => {
                    item.disabled = true;
                    item.label = cmd.label().into();
                    item.icon = cmd.icon().map(MenuIcon::Theme);
                }
                CtxRow::Fldr { cmd } => {
                    item.label = cmd.label().to_string().into();
                    item.icon = cmd.icon().map(MenuIcon::Theme);
                    let command_id = cmd.command_id();
                    item.shortcut_editable = crate::input::commands::command_remappable(command_id);
                    item.shortcut_recording =
                        self.command_shortcut_capture.as_deref() == Some(command_id);
                    item.shortcut = if item.shortcut_recording {
                        Some(rust_i18n::t!("palette_shortcut_recording").into())
                    } else if let Some(key) = self.command_shortcut_keystroke(command_id) {
                        Some(Kbd::format(&key).into())
                    } else {
                        None
                    };
                }
                CtxRow::Ext { title, .. } => {
                    item.label = title.clone().into();
                    item.icon = Some(MenuIcon::Theme(FldrIcon::PuzzlePiece));
                }
                CtxRow::Native {
                    id,
                    title,
                    icon,
                    depth,
                    submenu,
                    expanded,
                    disabled,
                    is_default,
                    ..
                } => {
                    item.label = title.clone().into();
                    item.icon = if matches!(*id, OPEN_WITH_GROUP | CHOOSE_APP) {
                        Some(MenuIcon::Theme(FldrIcon::Grid))
                    } else if *id == SORT_GROUP {
                        Some(MenuIcon::Theme(FldrIcon::ArrowsVertical))
                    } else if *id == VIEW_GROUP {
                        Some(MenuIcon::Theme(FldrIcon::Eye))
                    } else {
                        icon.clone().map(MenuIcon::Image).or_else(|| {
                            let menu = state?;
                            let item = menu.native[..menu.primary_count].iter().find(|it| it.id == *id)?;
                            let verb = item.verb.as_deref().unwrap_or_default();
                            Some(MenuIcon::Theme(if verb.eq_ignore_ascii_case("edit")
                                || matches!(verb, "FLDR.Editor" | "FLDR.Notepad") { FldrIcon::PencilSimple }
                                else if *submenu || matches!(verb, "WinRAR" | "extract") { FldrIcon::Folder }
                                else { FldrIcon::PuzzlePiece }))
                        })
                    };
                    item.depth = depth.saturating_sub(u8::from(index >= split));
                    item.submenu = *submenu;
                    item.expanded = *expanded;
                    item.disabled = *disabled;
                    item.emphasized = *is_default;
                }
                CtxRow::Sort { column, current, enabled } => {
                    item.label = sort_label(column).into();
                    item.depth = 1;
                    item.disabled = !enabled;
                    item.emphasized = current.is_some();
                    if let Some(dir) = current {
                        item.shortcut = Some(if *dir == SortDir::Asc { "↑" } else { "↓" }.into());
                    }
                }
                CtxRow::View { preset, active, depth, enabled } => {
                    item.disabled = !enabled;
                    item.label = if *depth == 0 { format!("{} {}", rust_i18n::t!("ctx_view"), preset.label()) } else { preset.label() }.into();
                    item.icon = Some(MenuIcon::Theme(preset.icon()));
                    item.depth = *depth;
                    item.emphasized = *active;
                    if *active {
                        item.shortcut = Some("\u{2713}".into());
                    }
                }
                CtxRow::DesktopApp { app, depth } => {
                    item.label = if *depth == 0 { format!("{} {}", rust_i18n::t!("open_with"), app.name) } else { app.name.clone() }.into();
                    item.depth = *depth;
                    item.icon = Some(MenuIcon::Theme(FldrIcon::Eye));
                }
            }
            ink.push(item);
        }
        // The list now has a single layout child. Keyboard visibility uses pixel slots.
        if self
            .ctx_menu
            .as_ref()
            .is_some_and(|state| state.scroll_to_selected)
        {
            if let Some(index) = selected_child_idx {
                let side = index >= split;
                let start = if side { split } else { 0 };
                let row_top = 4.0 * zoom + ink[start..index].iter().map(|r| r.height(zoom)).sum::<f32>();
                let row_bottom = row_top + ink[index].height(zoom);
                let viewport = ((if side { side_h } else { list_h }) - zoom).max(1.0);
                if let Some(menu) = self.ctx_menu.as_mut() {
                    let scroll = if side { &mut menu.side_scroll } else { &mut menu.scroll_top };
                    *scroll = crate::ui::dg::menu::visible_scroll_top(*scroll, viewport, row_top, row_bottom);
                }
            }
            if let Some(state) = self.ctx_menu.as_mut() {
                state.scroll_to_selected = false;
            }
        }
        let menu_id = self.ctx_menu.as_ref().map_or(0, |state| state.menu_id);
        let snapshot = Rc::new(rows);
        let hover_rows = snapshot.clone();
        let hover_view = view.clone();
        let on_hover = Rc::new(
            move |index: usize, _window: &mut Window, cx: &mut gpui::App| {
                if !hover_rows.get(index).is_some_and(CtxRow::selectable) { return; }
                let ordinal = hover_rows
                    .iter()
                    .take(index)
                    .filter(|row| row.selectable())
                    .count();
                hover_view.update(cx, |this, cx| {
                    if let Some(state) = this
                        .ctx_menu
                        .as_mut()
                        .filter(|state| state.menu_id == menu_id)
                    {
                        if state.selected != ordinal {
                            state.selected = ordinal;
                            cx.notify();
                        }
                    }
                });
            },
        );
        let activate_view = view.clone();
        let edit_rows = snapshot.clone();
        let edit_view = view.clone();
        let on_edit_shortcut = Rc::new(
            move |index: usize, _window: &mut Window, cx: &mut gpui::App| {
                edit_view.update(cx, |this, cx| {
                    if this
                        .ctx_menu
                        .as_ref()
                        .is_some_and(|state| state.menu_id == menu_id)
                    {
                        if let Some(CtxRow::Fldr { cmd }) = edit_rows.get(index) {
                            this.process_actions(vec![Action::StartCommandShortcutCapture(
                                cmd.command_id().to_string(),
                            )]);
                            cx.notify();
                        }
                    }
                });
            },
        );
        let on_activate = Rc::new(
            move |index: usize, window: &mut Window, cx: &mut gpui::App| {
                activate_view.update(cx, |this, cx| {
                    if this
                        .ctx_menu
                        .as_ref()
                        .is_some_and(|state| state.menu_id == menu_id)
                    {
                        if let Some(row) = snapshot.get(index) {
                            this.activate_ctx_row(row, window, cx);
                        }
                    }
                });
            },
        );
        let colors = crate::ui::dg::menu::MenuColors {
            foreground: fg, muted, border, accent, accent_foreground: accent_fg,
        };
        let side_canvas = has_side.then(|| crate::ui::dg::menu::MenuCanvas::new(
            ink.split_off(split), selected_child_idx.and_then(|index| index.checked_sub(split)),
            colors, reveal_ms, on_hover.clone(), on_activate.clone(), on_edit_shortcut.clone(),
        ).side(split));
        let canvas = crate::ui::dg::menu::MenuCanvas::new(
            ink, selected_child_idx.filter(|index| *index < split), colors, reveal_ms,
            on_hover, on_activate, on_edit_shortcut,
        );

        let Some(menu) = self.ctx_menu.as_mut() else {
            return div().into_any_element();
        };
        let viewport_h = (list_h - zoom).max(0.0);
        menu.scroll_top = menu
            .scroll_top
            .clamp_lenient(0.0, (content_h - viewport_h).max(0.0));
        let instant = self.state.settings.disable_animations
            || self.state.settings.scroll_smoothness <= 0.0
            || menu.scroll_drag.is_some();
        let scroll_config = crate::ui::motion::Spring {
            omega: 54.0 - 24.0 * self.state.settings.scroll_smoothness.clamp(0.0, 1.0),
            zeta: 1.0,
        }
        .config();
        let (scroll, scrolling) = menu.scroll_motion.sample_with_config(
            menu.scroll_top,
            instant,
            Instant::now(),
            scroll_config,
        );
        let scroll = scroll.clamp_lenient(0.0, (content_h - viewport_h).max(0.0));
        if scrolling {
            window.request_animation_frame();
        }
        let focus = menu.focus.clone();
        let panel = crate::ui::dg::menu_panel::MenuPanel {
            app: view.downgrade(),
            menu_id,
            side: false,
            focus: focus.clone(),
            input: menu.input.paint_snapshot(),
            show_search: false,
            recording: self.command_shortcut_capture.is_some(),
            scroll,
            content_h,
            height: est_h,
            colors: crate::ui::dg::menu_panel::PanelColors {
                background: bg,
                foreground: fg,
                muted,
                border,
                accent,
                radius: if bg.alpha < 1.0 { 10.0 * zoom } else { radius },
            },
            rows: crate::ui::dg::menu_panel::MenuPanel::rows(canvas),
        };
        let side_panel = side_canvas.map(|canvas| {
            menu.side_scroll = menu.side_scroll.clamp_lenient(0.0, (side_content - side_h + zoom).max(0.0));
            let y = (top + content_h - 34.0 * zoom - scroll).min(wh - side_h - 6.0).max(6.0);
            div().absolute().left(px(side_left)).top(px(y)).w(px(width)).h(px(side_h))
                .child(crate::ui::dg::menu_panel::MenuPanel {
                    app: view.downgrade(), menu_id, side: true, focus: focus.clone(),
                    input: menu.input.paint_snapshot(), show_search: false, recording: false,
                    scroll: menu.side_scroll, content_h: side_content, height: side_h,
                    colors: panel.colors, rows: crate::ui::dg::menu_panel::MenuPanel::rows(canvas),
                })
        });
        // Only generic GPUI boxes remain: anchoring/focus and the fullscreen scrim.
        // All visible components and scrolling belong to DG.
        gpui::deferred(
            scrim
                .child(
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(width))
                        .h(px(est_h))
                        .track_focus(&focus)
                        .paint_offset(gpui::point(
                            px(0.0),
                            px(4.0
                                * zoom
                                * (1.0 - crate::ui::motion::menu_row_progress(reveal_ms, 0))),
                        ))
                        .child(panel),
                )
                .children(side_panel),
        )
        .priority(2)
        .into_any_element()
    }

    /// Consume menu navigation before the pane handles the key.
    pub(crate) fn handle_ctx_menu_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.command_shortcut_capture.is_some() {
            return self.handle_command_shortcut_key(ev);
        }
        let key = ev.keystroke.key.as_str();

        #[cfg(windows)]
        if self.ctx_menu.as_ref().is_some_and(|m| m.right_drop.is_some())
            && !matches!(key, "escape" | "up" | "down" | "enter")
        {
            return true;
        }
        if let Some(menu) = self.ctx_menu.as_mut() {
            menu.published = true;
        }
        let rows = self.ctx_menu_rows();
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.selectable())
            .map(|(i, _)| i)
            .collect();
        let count = selectable.len();
        if matches!(key, "left" | "escape") {
            if let Some(group) = selectable.iter().position(|&index| matches!(rows[index],
                CtxRow::Native { id: MORE_GROUP, expanded: true, .. })) {
                if let Some(menu) = self.ctx_menu.as_mut() {
                    if key == "escape" || (menu.selected >= group && !matches!(
                        selectable.get(menu.selected).and_then(|&i| rows.get(i)),
                        Some(CtxRow::Native { depth: 1.., expanded: true, .. }))) {
                        menu.selected = group;
                        self.set_more_expanded(false);
                        return true;
                    }
                }
            }
        }

        match ev.keystroke.key.as_str() {
            "escape" => {
                self.close_ctx_menu(cx);
                true
            }
            "home" | "end" => {
                if let Some(m) = self.ctx_menu.as_mut() {
                    m.selected = if key == "home" { 0 } else { count.saturating_sub(1) };
                    m.scroll_to_selected = true;
                }
                true
            }
            "down" => {
                if let Some(m) = self.ctx_menu.as_mut() {
                    if count > 0 {
                        m.selected = (m.selected + 1) % count;
                        m.scroll_to_selected = true;
                    }
                }
                true
            }
            "up" => {
                if let Some(m) = self.ctx_menu.as_mut() {
                    if count > 0 {
                        m.selected = (m.selected + count - 1) % count;
                        m.scroll_to_selected = true;
                    }
                }
                true
            }
            "right" => {
                self.ctx_expand_selected(&rows, &selectable, true);
                true
            }
            "left" => {
                self.ctx_expand_selected(&rows, &selectable, false);
                true
            }
            "enter" => {
                self.ctx_activate_selected(&rows, &selectable, window, cx);
                true
            }
            _ => false,
        }
    }

    fn ctx_expand_selected(&mut self, rows: &[CtxRow], selectable: &[usize], expand: bool) {
        let more = self.ctx_menu.as_ref().and_then(|m| selectable.get(m.selected))
            .and_then(|&i| rows.get(i)).is_some_and(|row| matches!(row, CtxRow::Native { id: MORE_GROUP, .. }));
        if more {
            self.set_more_expanded(expand);
            return;
        }
        let local_group = self.ctx_menu.as_ref().and_then(|m| selectable.get(m.selected))
            .and_then(|&index| rows.get(index)).is_some_and(|row| matches!(row, CtxRow::Native { id: OPEN_WITH_GROUP, .. }));
        if local_group {
            self.set_open_with_expanded(expand);
            return;
        }
        let Some(m) = self.ctx_menu.as_mut() else {
            return;
        };
        let Some(&row_i) = selectable.get(m.selected) else {
            return;
        };
        if let CtxRow::Native { id, submenu, .. } = &rows[row_i] {
            if *submenu {
                if expand {
                    m.expanded.insert(*id);
                    // Lazy children: ask the worker if not loaded.
                    let need = !matches!(*id, VIEW_GROUP | SORT_GROUP) && submenu_children_missing(&m.native, *id);
                    #[cfg(windows)]
                    if need {
                        if let Some(handle) = &self.shell_menu {
                            handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                                id: m.menu_id,
                                item_id: *id,
                            });
                        }
                    }
                    #[cfg(not(windows))]
                    let _ = need;
                } else {
                    m.expanded.remove(id);
                }
            }
        }
    }

    fn ctx_activate_selected(
        &mut self,
        rows: &[CtxRow],
        selectable: &[usize],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.ctx_menu.as_ref().map(|m| m.selected).unwrap_or(0);
        let Some(&row_i) = selectable.get(selected) else {
            return;
        };
        self.activate_ctx_row(&rows[row_i], window, cx);
    }

    fn activate_ctx_row(&mut self, row: &CtxRow, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        if self.ctx_menu.as_ref().is_some_and(|m| m.right_drop.is_some()) {
            let CtxRow::Native { id, disabled, .. } = row else { return; };
            if *disabled { return; }
            let Some(drop) = self.ctx_menu.as_mut().and_then(|m| m.right_drop.take()) else { return; };
            self.close_ctx_menu(cx);
            use crate::ui::drag_hover::{right_drop_choices, DragHoverDropCommand};

            if let Some((connection, epoch, op)) = drop.network {
                if *id == 1 {
                    self.execute_network_menu_copy(connection, epoch, op, cx);
                }
                cx.notify();
                return;
            }
            let command = DragHoverDropCommand::TransferTo(drop.dest.clone());
            let choices = right_drop_choices(&command, &drop.paths, drop.allowed);
            match *id {
                5 if choices.copy && crate::dnd::windows::staged_archive_drag(&drop.paths, drop.from_self) => {
                    self.execute_drag_hover_drop(command, drop.paths, drop.from_self, true, false, true);
                }
                5 | 6 if choices.copy && archive_files(&drop.paths) => {
                    self.mark_drag_committed();
                    self.extract_archives(drop.paths, drop.dest, *id == 6);
                }
                1 if choices.copy => self.execute_drag_hover_drop(
                    command, drop.paths, drop.from_self, true, false, true,
                ),
                2 if choices.move_files => self.execute_drag_hover_drop_with_modifiers(
                    command, drop.paths, drop.from_self, false, true,
                ),
                3 if choices.shortcut => {
                    self.mark_drag_committed();
                    self.create_shortcuts_in(drop.paths, drop.dest);
                }
                _ => {}
            }
            cx.notify();
            return;
        }
        self.cancel_command_shortcut_capture();
        match row {
            CtxRow::Fldr { cmd } => self.run_ctx_fldr(*cmd, window, cx),
            CtxRow::Ext { ext_id, cmd_id, .. } => {
                let ext_id = ext_id.clone();
                let cmd_id = cmd_id.clone();
                self.run_ctx_ext(&ext_id, &cmd_id, cx);
            }
            CtxRow::Native { id, submenu, disabled: false, .. } => {
                self.activate_ctx_native(*id, *submenu, window, cx)
            }
            CtxRow::DesktopApp { app, .. } => {
                let app = app.clone();
                self.run_ctx_desktop_app(&app, cx);
            }
            CtxRow::Sort { column, enabled: true, .. } => {
                let Some(pane) = self.ctx_menu.as_ref().map(|m|m.origin) else {return};
                self.close_ctx_menu(cx);
                let Some(tab) = self.tab_data_for(pane) else {return};
                let dir = if tab.sort_col == *column && tab.sort_dir == SortDir::Asc {
                    SortDir::Desc
                } else { SortDir::Asc };
                self.activate_tab(pane);
                if self.state.focused_tile != pane { return; }
                self.process_actions([Action::SetSort { col: column.clone(), dir }]);
                self.flush_dirty_panes(cx);
                cx.notify();
            }
            CtxRow::View { preset, enabled: true, .. } => self.run_ctx_view(*preset, cx),
            _ => {}
        }
    }

    fn run_ctx_view(&mut self, preset: ViewPreset, cx: &mut Context<Self>) {
        let Some(pane) = self.ctx_menu.as_ref().map(|menu| menu.origin) else { return };
        self.close_ctx_menu(cx);
        if self.tab_data_for(pane).is_none() { return; }
        self.activate_tab(pane);
        if let ViewPreset::Pc(mode) = preset {
            self.set_pc_view(mode);
            self.notify_all_panes(cx);
            cx.notify();
            return;
        }
        match preset.thumbnail_size() {
            Some(size) => self.set_pane_grid_thumbnail_size(pane, size),
            None => self.set_pane_view_mode(pane, preset.view_mode()),
        };
        cx.notify();
    }

    pub(crate) fn run_ctx_desktop_app(
        &mut self,
        app: &fldr_core::fs::desktop_apps::DesktopApp,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.ctx_menu.take() {
            let _ = fldr_core::fs::desktop_apps::launch_desktop_app(app, &state.paths);
        }

        cx.notify();
    }

    fn run_ctx_ext(&mut self, ext_id: &str, cmd_id: &str, cx: &mut Context<Self>) {
        self.close_ctx_menu(cx);
        self.handle_ext_action(crate::app::ext::ExtAction::Run {
            ext_id: ext_id.to_string(),
            cmd_id: cmd_id.to_string(),
        });
        cx.notify();
    }

    #[cfg(feature = "ui-lab")]
    pub(crate) fn diagnostic_cleanup_menu(&mut self, path: PathBuf, activate: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.open_ctx_menu(vec![path],gpui::point(gpui::px(400.),gpui::px(180.)),window,cx);
        let available=self.ctx_menu_rows().iter().any(|row|matches!(row,CtxRow::Fldr {cmd:FldrCmd::DiskCleanup}));
        if available && activate {
            let paths=self.ctx_menu.as_ref().map(|m|m.paths.clone());
            self.run_ctx_fldr(FldrCmd::DiskCleanup,window,cx);
            assert!(self.cleanup_panel.is_some(),"Cleanup menu command did not open the panel: {paths:?}");
        }else{self.close_ctx_menu(cx);}
        available
    }

    /// Run a command against the selection captured when the menu opened.
    fn run_ctx_fldr(&mut self, cmd: FldrCmd, _window: &mut Window, cx: &mut Context<Self>) {
        let is_archive = self
            .state
            .active_tab_data()
            .is_some_and(|t| t.location.is_archive());
        let menu_paths = self
            .ctx_menu
            .as_ref()
            .filter(|m| !m.background)
            .map(|m| m.paths.clone())
            .unwrap_or_default();
        let menu_anchor = self.ctx_menu.as_ref().map(|m| m.anchor);
        let menu_folder = self.ctx_menu.as_ref().is_some_and(|m| m.folder);
        let background = self.ctx_menu.as_ref().is_some_and(|m| m.background);
        let server_path = self.ctx_menu.as_ref().filter(|m| m.background)
            .and_then(|m| m.paths.first())
            .filter(|path| fldr_model::location::network_server_root(path).is_some())
            .cloned()
            .or_else(|| self.state.active_tab_data().and_then(|tab| {
                matches!(tab.location, fldr_model::location::Location::NetworkServer(_))
                    .then(|| tab.location.display_path())
            }));
        let network_items = menu_paths.iter().any(|path| fldr_model::location::is_network_root(path));
        self.close_ctx_menu(cx);
        if (server_path.is_some() || network_items) && !cmd.allowed_at_server(background) {
            return;
        }
        match cmd {
            FldrCmd::SaveNetworkLocation => {
                let paths = if menu_paths.is_empty() {
                    server_path.into_iter().collect()
                } else {
                    menu_paths
                };
                self.bookmark_network_locations(paths);
            }
            FldrCmd::AddPlace => {
                let paths = if menu_paths.is_empty() {
                    self.state.active_tab_data().and_then(|tab| tab.location.fs_dir())
                        .map(std::path::Path::to_path_buf).into_iter().collect()
                } else { menu_paths };
                for path in paths { self.add_place(path); }
                cx.notify();
            }
            FldrCmd::Park => self.process_actions([Action::ParkInFileDock(menu_paths)]),
            FldrCmd::DiskCleanup => {
                if let [path] = menu_paths.as_slice() {
                    self.open_disk_cleanup(path.clone(), cx);
                }
            }
            FldrCmd::ProtectFolder => {
                if let [path] = menu_paths.as_slice() {
                    self.request_vault(path.clone(), crate::app::vault::Phase::Create);
                }
            }
            FldrCmd::UnlockFolder => {
                if let Some(path) = menu_paths.first() { self.try_open_vault(path); }
            }
            FldrCmd::Convert => {
                if !is_archive {
                    self.open_converter_for(menu_paths);
                    // Open at the right-click point, beside the files, not where the menu item was.
                    if let Some(anchor) = menu_anchor {
                        self.anchor_converter(anchor);
                    }
                }
                else { self.toast_error(rust_i18n::t!("convert_local_only").into_owned()); }
            }
            FldrCmd::Open => match menu_paths.as_slice() {
                [path] if fldr_model::location::is_network_root(path)
                    || (cfg!(windows) && fldr_core::cleanup::is_drive_root(path)) => {
                    self.navigate(self.state.focused_tile, path.clone());
                }
                _ => self.open_cursor(),
            },
            FldrCmd::Rename => self.process_actions(vec![Action::RenameFocused]),
            FldrCmd::CopyPath => {
                if fldr_model::file_presentation::copy_path(&menu_paths).is_some() {
                    self.process_actions([Action::CopyPathsToClipboard(menu_paths)]);
                }
            }
            FldrCmd::CopyCurrentPath => {
                let action = server_path.map(|path| Action::CopyPathsToClipboard(vec![path]))
                    .or_else(|| crate::input::shortcuts::current_path_copy_action(
                        self.state.active_tab_data().map(|tab| &tab.location),
                    ));
                if let Some(action) = action {
                    self.process_actions([action]);
                }
            }
            FldrCmd::ExtractHere | FldrCmd::ExtractFolder => {
                if !is_archive && archive_files(&menu_paths) {
                    let mut groups = std::collections::HashMap::<PathBuf, Vec<PathBuf>>::new();
                    for archive in menu_paths {
                        if let Some(parent) = archive.parent() {
                            groups.entry(parent.to_path_buf()).or_default().push(archive);
                        }
                    }
                    for (dest, archives) in groups {
                        self.extract_archives(archives, dest, cmd == FldrCmd::ExtractFolder);
                    }
                }
            }
            FldrCmd::Copy => {
                let paths = if menu_paths.is_empty() { self.selected_paths() } else { menu_paths };
                if !paths.is_empty() { self.process_actions(vec![Action::Copy(paths)]); }
            }
            FldrCmd::Cut => {
                if is_archive {
                    self.toast_error(rust_i18n::t!("root_cut_archive_error").into());
                } else {
                    let paths = if menu_paths.is_empty() {
                        self.selected_paths()
                    } else {
                        menu_paths.clone()
                    };
                    if !paths.is_empty() {
                        self.process_actions(vec![Action::Cut(paths)]);
                    }
                }
            }
            FldrCmd::Paste => {
                if let Some(dest) = self
                    .state
                    .active_tab_data()
                    .and_then(|t| t.location.fs_dir().map(|p| p.to_path_buf()))
                {
                    self.process_actions(vec![Action::Paste { dest }]);
                }
            }
            #[cfg(windows)]
            FldrCmd::PasteShortcut => self.paste_shortcuts_focused(),
            FldrCmd::Trash | FldrCmd::DeletePerm => {
                if is_archive {
                    self.toast_error(rust_i18n::t!("root_delete_archive_error").into());
                } else {
                    let paths = if menu_paths.is_empty() {
                        self.selected_paths()
                    } else {
                        menu_paths.clone()
                    };
                    if !paths.is_empty() {
                        self.process_actions(vec![Action::Delete {
                            paths,
                            to_trash: cmd == FldrCmd::Trash,
                        }]);
                    }
                }
            }
            FldrCmd::Restore => {
                self.restore_selected_from_recycle_bin();
            }
            FldrCmd::Properties if background && self.is_pc_pane(self.state.focused_tile) => {
                show_this_pc_properties();
            }
            FldrCmd::Properties => {
                let paths = if menu_paths.is_empty() {
                    self.selected_paths()
                } else {
                    menu_paths.clone()
                };
                #[cfg(windows)]
                match paths.as_slice() {
                    [] => {}
                    [single] => show_properties(single),
                    many => show_properties_multi(many),
                }
                // No native "properties" verb outside Windows — use our own
                // themed overlay instead (F3 #15).
                #[cfg(not(windows))]
                self.open_properties(paths);
            }
            FldrCmd::SelectAll => {
                self.process_actions(vec![Action::SelectAll]);
            }
            FldrCmd::NewFolder => {
                self.process_actions(vec![Action::CreateFolderFocused]);
            }
            FldrCmd::NewFile => {
                self.process_actions(vec![Action::CreateFileFocused]);
            }
            FldrCmd::OpenTerminal => {
                if !background {
                    if let [dir] = menu_paths.as_slice() {
                        if menu_folder && !fldr_core::vault::is_private_path(dir)
                            && !fldr_core::vault::live::is_private(dir) {
                            self.process_actions(vec![Action::OpenTerminal { dir: dir.clone() }]);
                        }
                    }
                } else if let Some(dir) = self
                    .state
                    .active_tab_data()
                    .and_then(|t| t.location.fs_dir().map(|p| p.to_path_buf()))
                {
                    self.process_actions(vec![Action::OpenTerminal { dir }]);
                }
            }
            FldrCmd::Refresh => {
                self.process_actions(vec![Action::Refresh(self.state.focused_tile)]);
            }
        }
        cx.notify();
    }

    /// Open the background right-click menu anchored at `anchor` (no file selection).
    #[allow(dead_code)]
    pub(crate) fn open_background_ctx_menu(
        &mut self,
        current_dir: Option<PathBuf>,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.suppress_next_shell_ctx_menu {
            self.suppress_next_shell_ctx_menu = false;
            self.close_ctx_menu(cx);
            return;
        }
        self.close_type_filter_menu(cx);
        self.close_breadcrumb_menu(cx);
        if self.ctx_menu.is_some() { self.close_ctx_menu(cx); }
        self.ctx_menu_seq += 1;
        let menu_id = self.ctx_menu_seq;
        let screen_pt = cursor_screen_pos();

        // Retain the server path for Copy Path and bookmarking without asking
        // the Windows Shell to build a filesystem menu for the server itself.
        let current_dir = current_dir.or_else(|| self.state.active_tab_data().and_then(|tab| {
            matches!(tab.location, fldr_model::location::Location::NetworkServer(_))
                .then(|| tab.location.display_path())
        }));
        #[cfg(windows)]
        let shell_allowed = self.shell_menu.is_some() && current_dir.as_ref().is_some_and(|path|
            fldr_model::location::network_server_root(path).is_none()
                && !fldr_core::cleanup::is_drive_root(path));
        #[cfg(not(windows))]
        let shell_allowed = false;

        let native = Vec::new();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.ctx_menu = Some(CtxMenuState {
            #[cfg(windows)]
            right_drop: None,
            menu_id,
            focus,
            input: DgTextInputState::new(""),
            scroll_top: 0.0,
            side_scroll: 0.0, side_drag: None,
            scroll_motion: RetainedSpring::new(0.0, Instant::now()),
            input_bounds: None,
            input_line: None,
            input_scroll_x: 0.0,
            input_drag: false,
            scroll_drag: None,
            anchor,
            screen_pt,
            paths: current_dir.into_iter().collect(),
            native,
            primary_count: 0, discovering: false, published: false, more_requested: false,
            origin: self.state.focused_tile,
            archives: false,
            private: false, can_bookmark: false, folder: false, chooser: false, shell_allowed,
            shell_started: None, loading: false,
            selected: 0,
            scroll_to_selected: true,
            expanded: HashSet::new(),
            background: true,
            ext_cmds: vec![],
            desktop_apps: Vec::new(),
        });
        self.notify_all_panes(cx);
        cx.notify();
    }

    /// Native row: a submenu toggles inline expansion; a leaf invokes the verb.
    fn activate_ctx_native(
        &mut self,
        id: u32,
        submenu: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if id == MORE_GROUP {
            let expand = self.ctx_menu.as_ref().is_some_and(|m| !m.expanded.contains(&MORE_GROUP));
            self.set_more_expanded(expand);
            cx.notify();
            return;
        }
        #[cfg(windows)]
        if id == CHOOSE_APP {
            let path = self.ctx_menu.as_ref().filter(|m| m.chooser).and_then(|m| m.paths.first()).cloned();
            self.close_ctx_menu(cx);
            if let Some(path) = path { queue_properties(PropertiesRequest::Choose(path)); }
            return;
        }
        if id == OPEN_WITH_GROUP {
            let expanded = self.ctx_menu.as_ref().is_some_and(|menu| menu.expanded.contains(&OPEN_WITH_GROUP));
            self.set_open_with_expanded(!expanded);
            cx.notify();
            return;
        }
        if matches!(id, VIEW_GROUP | SORT_GROUP) {
            if let Some(menu) = self.ctx_menu.as_mut() {
                if !menu.expanded.remove(&id) {
                    menu.expanded.insert(id);
                }
                menu.scroll_to_selected = true;
            }
            cx.notify();
            return;
        }
        if submenu {
            let expand = self
                .ctx_menu
                .as_ref()
                .map(|m| !m.expanded.contains(&id))
                .unwrap_or(false);
            if let Some(m) = self.ctx_menu.as_mut() {
                if expand {
                    m.expanded.insert(id);
                } else {
                    m.expanded.remove(&id);
                }
            }
            #[cfg(windows)]
            if expand {
                let (need, menu_id) = self
                    .ctx_menu
                    .as_ref()
                    .map(|m| (submenu_children_missing(&m.native, id), m.menu_id))
                    .unwrap_or((false, 0));
                if need {
                    if let Some(handle) = &self.shell_menu {
                        handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu {
                            id: menu_id,
                            item_id: id,
                        });
                    }
                }
            }
            cx.notify();
            return;
        }
        // Leaf: invoke through the worker, close the overlay immediately.
        #[cfg(windows)]
        if let Some(m) = self.ctx_menu.as_ref() {
            if let Some(handle) = &self.shell_menu {
                handle.send(crate::shell_menu::ShellMenuRequest::Invoke {
                    id: m.menu_id,
                    item_id: id,
                    screen_pt: m.screen_pt,
                });
            }
        }
        #[cfg(not(windows))]
        let _ = id;
        // Visually close now; the worker frees its COM objects on InvokeDone.
        self.ctx_menu = None;

        cx.notify();
    }

    fn set_more_expanded(&mut self, expand: bool) {
        let Some(menu) = self.ctx_menu.as_mut().filter(|m| m.shell_allowed) else { return };
        menu.scroll_to_selected = true;
        if !expand {
            menu.expanded.remove(&MORE_GROUP);
            menu.side_drag = None;
            menu.side_scroll = 0.0;
            return;
        }
        menu.expanded.insert(MORE_GROUP);
        #[cfg(windows)]
        self.start_shell_build(false);
    }

    #[cfg(windows)]
    fn start_shell_build(&mut self, primary: bool) {
        let Some(menu) = self.ctx_menu.as_mut().filter(|m| m.shell_allowed) else { return };
        if !menu.loading && !menu.discovering && !menu.more_requested {
            if let Some(handle) = &self.shell_menu {
                menu.shell_started = Some(Instant::now());
                menu.loading = true;
                menu.discovering = primary;
                menu.more_requested = !primary;
                handle.send(crate::shell_menu::ShellMenuRequest::Build {
                    id: menu.menu_id, paths: menu.paths.clone(), primary,
                });
            }
        }
    }

    fn set_open_with_expanded(&mut self, expanded: bool) {
        let Some(menu) = &mut self.ctx_menu else { return; };
        if expanded { menu.expanded.insert(OPEN_WITH_GROUP); }
        else { menu.expanded.remove(&OPEN_WITH_GROUP); }
        menu.scroll_to_selected = true;
        #[cfg(windows)]
        if expanded {
            if let Some(handle) = &self.shell_menu {
                for item in menu.native.iter().filter(|item| native_open_with(item) && submenu_children_missing(std::slice::from_ref(item), item.id)) {
                    handle.send(crate::shell_menu::ShellMenuRequest::ExpandSubmenu { id: menu.menu_id, item_id: item.id });
                }
            }
        }
    }
}

#[cfg(windows)]
fn primary_selection(paths: &[PathBuf]) -> bool {
    use std::path::{Component, Prefix};
    paths.len() <= 64 && paths.first().is_some_and(|path| path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))))
}

#[cfg(windows)]
fn partition_primary(items: &mut [UiNativeItem], ids: &[u32]) -> usize {
    let mut count = 0;
    for &id in ids.iter().take(crate::shell_menu::MAX_PRIMARY) {
        if let Some(i) = items[count..].iter().position(|it| it.id == id && !it.disabled
            && !matches!(it.kind, UiItemKind::Separator)) {
            items[count..=count + i].rotate_right(1);
            count += 1;
        }
    }
    count
}

/// Remove leading, trailing, and consecutive `Separator` rows so no orphaned
/// dividers appear when a context-menu section is empty.
fn sanitize_separators(rows: Vec<CtxRow>) -> Vec<CtxRow> {
    let mut out: Vec<CtxRow> = Vec::with_capacity(rows.len());
    for row in rows {
        let is_sep = matches!(row, CtxRow::Separator);
        if is_sep && matches!(out.last(), None | Some(CtxRow::Separator)) {
            continue;
        }
        out.push(row);
    }
    // Strip trailing separator.
    if matches!(out.last(), Some(CtxRow::Separator)) {
        out.pop();
    }
    out
}

fn ctx_row_height(row: &CtxRow) -> f32 {
    match row {
        CtxRow::Separator => 9.0,
        CtxRow::Loading
        | CtxRow::Disabled(_)
        | CtxRow::Fldr { .. }
        | CtxRow::Ext { .. }
        | CtxRow::Native { .. }
        | CtxRow::DesktopApp { .. }
        | CtxRow::Sort { .. }
        | CtxRow::View { .. } => 30.0,
    }
}

/// Work item for the dedicated Properties thread.
#[cfg(windows)]
enum PropertiesRequest {
    Choose(PathBuf),
    Path(PathBuf),
    Multi(Vec<PathBuf>),
    ThisPc,
}

/// Queue a Properties sheet on a dedicated STA thread with its own perpetual
/// message pump. Never open it on the gpui thread: `ShellExecuteExW` and
/// `SHMultiFileProperties` pump messages while building the sheet, which
/// re-enters gpui's foreground tasks while the App is already borrowed
/// (`BorrowMutError` inside a wndproc → process abort). The pump also keeps the
/// modeless sheet alive after the call returns.
#[cfg(windows)]
#[allow(unsafe_code)]
fn queue_properties(request: PropertiesRequest) {
    use std::sync::mpsc::{Sender, TryRecvError};
    use std::sync::{Mutex, OnceLock};
    static TX: OnceLock<Mutex<Sender<PropertiesRequest>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PropertiesRequest>();
        let spawned = std::thread::Builder::new()
            .name("fldr-properties".into())
            .spawn(move || unsafe {
                use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW,
                    TranslateMessage, MSG, PM_REMOVE, QS_ALLINPUT,
                };
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let mut msg = MSG::default();
                loop {
                    loop {
                        match rx.try_recv() {
                            Ok(PropertiesRequest::Choose(path)) => {
                                use std::os::windows::ffi::OsStrExt;
                                use windows::Win32::UI::Shell::{SHOpenWithDialog, OPENASINFO, OAIF_EXEC};
                                let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                                let info = OPENASINFO {
                                    pcszFile: windows::core::PCWSTR(file.as_ptr()),
                                    pcszClass: windows::core::PCWSTR::null(),
                                    oaifInFlags: OAIF_EXEC,
                                };
                                let _ = SHOpenWithDialog(None, &info);
                            }
                            Ok(PropertiesRequest::Path(path)) => shell_properties(&path),
                            Ok(PropertiesRequest::Multi(paths)) => multi_properties(&paths),
                            Ok(PropertiesRequest::ThisPc) => {
                                shell_properties_raw("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}");
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                    let _ = MsgWaitForMultipleObjects(None, false, 50, QS_ALLINPUT);
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start properties thread");
        }
        Mutex::new(tx)
    });
    if let Some(tx) = tx.lock().or_else(fldr_model::sync::recover).ok() {
        let _ = tx.send(request);
    }
}

/// `ShellExecuteExW` "properties" verb. Runs on the Properties thread only.
#[cfg(windows)]
#[allow(unsafe_code)]
fn shell_properties_raw(target: &str) {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;

    let verb: Vec<u16> = "properties\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND::default(),
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOW.0,
        ..Default::default()
    };
    unsafe {
        let _ = ShellExecuteExW(&mut info);
    }
}

#[cfg(windows)]
fn shell_properties(path: &std::path::Path) {
    shell_properties_raw(&path.to_string_lossy());
}

/// Combined sheet for a multi-select (`SHMultiFileProperties`, as Explorer).
/// Falls back to one sheet per path when the data object can't be built.
#[cfg(windows)]
#[allow(unsafe_code)]
fn multi_properties(paths: &[PathBuf]) {
    use crate::dnd::windows::data_object::FldrDataObject;
    use std::sync::atomic::AtomicU32;
    use windows::Win32::System::Ole::DROPEFFECT_COPY;
    use windows::Win32::UI::Shell::SHMultiFileProperties;

    let data_obj = FldrDataObject::new(paths, DROPEFFECT_COPY, Arc::new(AtomicU32::new(0)));
    let ok = data_obj.is_some_and(|obj| unsafe { SHMultiFileProperties(&obj, 0).is_ok() });
    if !ok {
        for path in paths {
            shell_properties(path);
        }
    }
}

/// Open the native shell Properties dialog for `path` (any file system object).
/// No-op on non-Windows.
pub(crate) fn show_properties(path: &std::path::Path) {
    #[cfg(windows)]
    queue_properties(PropertiesRequest::Path(path.to_path_buf()));
    #[cfg(not(windows))]
    let _ = path;
}

/// Open the shell Properties dialog for "This PC".
pub(crate) fn show_this_pc_properties() {
    #[cfg(windows)]
    queue_properties(PropertiesRequest::ThisPc);
}

/// Open the combined native Properties dialog for several paths at once.
#[cfg(windows)]
fn show_properties_multi(paths: &[PathBuf]) {
    queue_properties(PropertiesRequest::Multi(paths.to_vec()));
}

/// Append the native tree (depth-aware, expansion-aware) as logical rows.
fn push_native_tree(
    items: &[UiNativeItem],
    depth: u8,
    expanded: &HashSet<u32>,
    out: &mut Vec<CtxRow>,
) {
    for it in items {
        match &it.kind {
            UiItemKind::Separator => out.push(CtxRow::Separator),
            UiItemKind::Normal => out.push(CtxRow::Native {
                id: it.id,
                title: it.title.clone(),
                icon: it.icon.clone(),
                depth,
                submenu: false,
                expanded: false,
                disabled: it.disabled,
                is_default: it.is_default,
            }),
            UiItemKind::Submenu { children } => {
                let is_exp = expanded.contains(&it.id);
                out.push(CtxRow::Native {
                    id: it.id,
                    title: it.title.clone(),
                    icon: it.icon.clone(),
                    depth,
                    submenu: true,
                    expanded: is_exp,
                    disabled: it.disabled,
                    is_default: it.is_default,
                });
                if is_exp {
                    if let Some(ch) = children {
                        push_native_tree(ch, depth + 1, expanded, out);
                    }
                }
            }
        }
    }
}

/// True when submenu `id` exists but its children are not yet loaded.
fn submenu_children_missing(items: &[UiNativeItem], id: u32) -> bool {
    for it in items {
        if let UiItemKind::Submenu { children } = &it.kind {
            if it.id == id {
                return children.is_none();
            }
            if let Some(ch) = children {
                if submenu_children_missing(ch, id) {
                    return true;
                }
            }
        }
    }
    false
}

/// Place freshly-expanded children under submenu `id` (depth ≥ 2 lazy path).
/// `slot` is taken once the target is found, so recursion stops cleanly.
fn fill_submenu(items: &mut [UiNativeItem], id: u32, slot: &mut Option<Vec<UiNativeItem>>) {
    for it in items.iter_mut() {
        if let UiItemKind::Submenu { children } = &mut it.kind {
            if it.id == id {
                *children = slot.take();
                return;
            }
            if let Some(ch) = children {
                fill_submenu(ch, id, slot);
                if slot.is_none() {
                    return;
                }
            }
        }
    }
}

/// Capture the cursor position in physical screen pixels (for `ptInvoke`).
#[cfg(windows)]
#[allow(unsafe_code)]
fn cursor_screen_pos() -> (i32, i32) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    (pt.x, pt.y)
}

#[cfg(not(windows))]
fn cursor_screen_pos() -> (i32, i32) {
    (0, 0)
}

/// Identify the native action already supplied by FLDR's selection menu.
#[cfg(windows)]
fn native_properties_item(item: &crate::shell_menu::NativeMenuItem) -> bool {
    if !matches!(item.kind, crate::shell_menu::NativeItemKind::Normal) {
        return false;
    }
    if let Some(verb) = &item.verb {
        return verb.eq_ignore_ascii_case("properties");
    }
    // Some shell handlers do not expose a canonical verb. Only accept exact
    // system labels; application-specific commands must remain available.
    ["properties", "propiedades"]
        .iter()
        .any(|title| item.title.eq_ignore_ascii_case(title))
}

/// Convert worker `NativeMenuItem`s (with `RawIcon`) to UI items whose icons are
/// GPU textures. Recurses into eagerly-loaded submenu children.
#[cfg(windows)]
fn native_items_to_ui(
    items: Vec<crate::shell_menu::NativeMenuItem>,
    cx: &mut Context<App>,
) -> Vec<UiNativeItem> {
    use crate::shell_menu::NativeItemKind;
    let _ = cx;
    items
        .into_iter()
        .map(|it| {
            let icon = it.icon.and_then(raw_icon_to_texture);
            let kind = match it.kind {
                NativeItemKind::Normal => UiItemKind::Normal,
                NativeItemKind::Separator => UiItemKind::Separator,
                NativeItemKind::Submenu { children } => UiItemKind::Submenu {
                    children: children.map(|ch| native_items_to_ui(ch, cx)),
                },
            };
            UiNativeItem {
                id: it.id,
                title: it.title,
                verb: it.verb,
                icon,
                kind,
                disabled: it.disabled,
                is_default: it.is_default,
            }
        })
        .collect()
}

/// `RawIcon` (straight RGBA) → `RenderImage` (gpui expects BGRA, so swap R↔B).
#[cfg(windows)]
fn raw_icon_to_texture(raw: crate::shell_menu::RawIcon) -> Option<Arc<RenderImage>> {
    let mut bytes = raw.rgba;
    for px in bytes.chunks_exact_mut(4) {
        px.swap(0, 2); // RGBA → BGRA
    }
    let buf = image::RgbaImage::from_raw(raw.w, raw.h, bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn context_path_never_probes_unmapped_drives_or_network_paths() {
        use std::path::Path;
        let drive = |root: &str, network: bool| fldr_core::fs::mounts::DriveInfo {
            label: String::new(), mount_point: root.into(), total_bytes: 0,
            available_bytes: 0, is_removable: false, is_system: false, is_network: network,
        };
        let snapshot = [drive(r"D:\", false), drive(r"Y:\", true)];
        assert!(known_local_context_path(Path::new(r"d:\data"), &snapshot));
        for path in [r"\\server\share\folder", r"Y:\offline", r"Z:\unknown",
                     r"\\?\UNC\server\share", r"\\.\D:\", r"D:relative"] {
            assert!(!known_local_context_path(Path::new(path), &snapshot), "{path}");
        }
    }

    #[test]
    fn browser_groups_and_available_sort_columns() {
        let sort = Some((&SortColumn::Name, &SortDir::Desc));
        for (view, server, count) in [
            (ViewPreset::Details, false, 4),
            (ViewPreset::List, true, 1),
            (ViewPreset::Pc(PcView::Details), false, 0),
        ] {
            let rows = browser_controls(&HashSet::from([SORT_GROUP]), view, server, false, sort);
            assert!(matches!(rows[0], CtxRow::Native { id: VIEW_GROUP, depth: 0, .. }));
            assert!(matches!(rows[1], CtxRow::Native { id: SORT_GROUP, depth: 0, disabled, .. } if disabled == (count == 0)));
            assert_eq!(rows[2..].iter().filter(|r| r.selectable()).count(), count);
            if count > 0 {
                assert_eq!(rows.len(), 6);
                assert!(matches!(rows[2], CtxRow::Sort { column: SortColumn::Name, current: Some(SortDir::Desc), .. }));
            }
        }
        let rows = browser_controls(&HashSet::from([VIEW_GROUP]), ViewPreset::List, false, true, sort);
        assert_eq!(rows.iter().filter(|r| matches!(r, CtxRow::View { active: true, .. })).count(), 1);
        assert_eq!(rows.iter().filter(|r| !r.selectable()).count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn split_promoted_and_secondary_commands_without_duplicating_or_losing_submenus() {
        let item = |id, kind| UiNativeItem { id, title: format!("item {id}"), verb: None,
            disabled: false, icon: None, kind, is_default: false };
        let mut native = [
            item(0, UiItemKind::Separator), item(42, UiItemKind::Normal),
            item(0x20000, UiItemKind::Submenu { children: None }), item(0, UiItemKind::Normal),
            item(43, UiItemKind::Normal),
        ];
        native[4].disabled = true;
        let count = partition_primary(&mut native, &[0, 0x20000, 43]);
        assert_eq!(count, 2);
        assert!(submenu_children_missing(&native, 0x20000));
        fill_submenu(&mut native, 0x20000, &mut Some(vec![item(21, UiItemKind::Normal)]));
        let expanded = HashSet::from([MORE_GROUP, 0x20000]);
        let mut rows = vec![];
        push_native_tree(&native[..count], 0, &expanded, &mut rows);
        more_rows("More".into(), &native[count..], &expanded, false, &mut rows);
        assert!(matches!(rows[0], CtxRow::Native { id: 0, depth: 0, .. }));
        assert!(matches!(rows[1], CtxRow::Native { id: 0x20000, depth: 0, submenu: true, .. }));
        assert!(matches!(rows[2], CtxRow::Native { id: 21, depth: 1, .. }));
        assert!(matches!(rows[3], CtxRow::Native { id: MORE_GROUP, .. }));
        assert!(matches!(rows[5], CtxRow::Native { id: 42, depth: 1, .. }));
        assert!(!rows[6].selectable());
        assert_eq!(rows.len(), 7);
    }

    #[cfg(windows)]
    #[test]
    fn avoid_speculative_work_for_network_or_mass_selections() {
        assert!(primary_selection(&[PathBuf::from(r"C:\projekty\żółć.css")]));
        assert!(!primary_selection(&[PathBuf::from(r"\\server\share\img.png")]));
        assert!(!primary_selection(&[PathBuf::from("relative.txt")]));
        assert!(!primary_selection(&vec![PathBuf::from(r"C:\work\item"); 65]));
    }

    #[test]
    fn stage3_native_equivalence_and_side_layout() {
        for verb in ["FLDR.open", "Windows.CopyAsPath", "pastelink", "OpenWith"] {
            assert!(duplicate_verb(Some(verb), true, true));
        }
        assert!(!duplicate_verb(Some("openwith"), false, true));
        assert!(!duplicate_verb(Some("copyaspath"), true, false));
        assert!(!duplicate_verb(Some("FLDR.explorer"), true, true));
        assert!(!duplicate_verb(None, true, true));
        assert!(!CtxRow::Disabled(FldrCmd::Paste).selectable());
        for left in [6.0, 250.0, 550.0] {
            let (main, side) = side_position(left, 340.0, 900.0);
            assert!((main - side).abs() >= 340.0);
            assert!(main.min(side) >= 6.0 && main.max(side) <= 554.0);
        }
    }

    #[test]
    fn stage2_primary_and_lazy_native_rows() {
        assert_eq!(FLDR_ITEMS.iter().filter(|(cmd, _)| *cmd == FldrCmd::Trash).count(), 1);
        assert!(!FLDR_ITEMS.iter().any(|(cmd, _)| *cmd == FldrCmd::DeletePerm));
        assert_eq!(FLDR_ITEMS.iter().filter(|(cmd, _)| *cmd == FldrCmd::CopyPath).count(), 1);
        let native = [UiNativeItem { id: 42, verb: None, title: "Open with".into(),
            icon: None, kind: UiItemKind::Normal, disabled: false, is_default: false }];
        assert!(!native_open_with(&native[0]));
        let mut rows = Vec::new();
        more_rows("More options".into(), &native, &HashSet::new(), false, &mut rows);
        assert!(matches!(rows.as_slice(), [CtxRow::Native { id: MORE_GROUP, .. }]));
        let expanded = HashSet::from([MORE_GROUP]);
        rows.clear();
        more_rows("More options".into(), &native, &expanded, true, &mut rows);
        assert!(matches!(rows.as_slice(), [CtxRow::Native { id: MORE_GROUP, .. }]));
        rows.clear();
        more_rows("More options".into(), &native, &expanded, false, &mut rows);
        assert!(matches!(rows.as_slice(), [_, CtxRow::Native { id: 42, depth: 1, .. }]));
    }

    #[test]
    fn view_presets_round_trip_and_snap_grid_sizes() {
        for preset in VIEW_PRESETS {
            let size = preset.thumbnail_size().unwrap_or(128.0);
            assert_eq!(ViewPreset::current(&preset.view_mode(), size), *preset);
        }
        assert_eq!(ViewPreset::current(&ViewMode::Grid, 128.0), ViewPreset::IconsLarge);
        assert_eq!(ViewPreset::current(&ViewMode::Grid, 384.0), ViewPreset::IconsXl);
    }

    #[cfg(windows)]
    #[test]
    fn native_properties_identity_preserves_application_commands_and_submenus() {
        use crate::shell_menu::{NativeItemKind, NativeMenuItem};
        let item = |title: &str, verb: Option<&str>, kind| NativeMenuItem {
            id: 42,
            title: title.into(),
            verb: verb.map(str::to_owned),
            icon: None,
            kind,
            disabled: false,
            is_default: false,
        };
        for (title, verb) in [
            ("Properties", None),
            ("Propiedades", None),
            ("Localized", Some("PROPERTIES")),
        ] {
            assert!(native_properties_item(&item(
                title,
                verb,
                NativeItemKind::Normal
            )));
        }
        for (title, verb) in [
            ("Image properties", None),
            ("Properties", Some("app.properties")),
            ("WinRAR", None),
        ] {
            assert!(!native_properties_item(&item(
                title,
                verb,
                NativeItemKind::Normal
            )));
        }
        assert!(!native_properties_item(&item(
            "Properties",
            None,
            NativeItemKind::Submenu { children: None }
        )));
    }

    #[test]
    fn every_fldr_menu_command_uses_the_palette_binding_registry() {
        for items in [FLDR_ITEMS, FLDR_ITEMS_BACKGROUND, FLDR_ITEMS_RECYCLE] {
            for (cmd, _) in items {
                assert!(
                    crate::input::commands::command_remappable(cmd.command_id()),
                    "{}",
                    cmd.command_id()
                );
            }
        }
    }
}
