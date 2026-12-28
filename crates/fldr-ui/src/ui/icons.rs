use fldr_model::file_entry::FileKind;
use gpui::{div, img, svg, AnyElement, Hsla, IntoElement, ParentElement, Styled};

#[inline]
pub(crate) fn is_windows_theme(name: &str) -> bool {
    name == "Atlas Windows" || name == "Clearline Glass"
}

const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff",
];
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "ogg", "m4a", "aac"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "webm", "avi"];
const TEXT_EXTS: &[&str] = &[
    "txt", "md", "markdown", "toml", "json", "yaml", "yml", "css", "html", "xml",
];
const CODE_EXTS: &[&str] = &[
    "rs", "js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "py", "pyw", "go",
    "java", "c", "cc", "cpp", "cxx", "h", "hpp", "cs", "csx", "php", "rb", "swift",
    "kt", "kts", "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd", "lua", "dart",
    "zig", "html", "htm", "css", "scss", "sass", "less", "json", "jsonc", "vue",
    "svelte", "astro", "xml", "yaml", "yml", "toml", "sql", "graphql", "gql",
];
const ARCHIVE_EXTS: &[&str] = &["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "tgz"];
const PRESENTATION_EXTS: &[&str] = &["ppt", "pptx", "odp", "key"];
const DOCUMENT_EXTS: &[&str] = &["doc", "docx", "odt", "rtf"];
const SPREADSHEET_EXTS: &[&str] = &["xls", "xlsx", "csv", "tsv", "ods"];

#[derive(Clone, Copy)]
pub(crate) enum FldrIcon {
    House,
    Monitor,
    Folder,
    File,
    TextFile,
    Download,
    Image,
    Audio,
    Video,
    Cloud,
    Dropbox,
    Seafile,
    GoogleDrive,
    OneDrive,
    FolderCompare,
    HardDrives,
    HardDrive,
    HardDriveSystem,
    Usb,
    Phone,
    Details,
    Grid,
    List,
    Columns,
    CaretDown,
    CaretRight,
    Music,
    Search,
    Copy,
    Scissors,
    Clipboard,
    // Palette engine: section/command icons + per-item buttons.
    Star,
    StarFill,
    Plus,
    Lightning,
    Command,
    Gear,
    Palette,
    UserSwitch,
    PuzzlePiece,
    ArrowsLeftRight,
    SplitHorizontal,
    SplitVertical,
    SidebarSimple,
    Eye,
    PencilSimple,
    ArrowCounterClockwise,
    ArrowClockwise,
    SelectionAll,
    SelectionInverse,
    SortAscending,
    TreeStructure,
    GitBranch,
    ClockCounterClockwise,
    Trash,
    Tag,
    GlobeSimple,
    DiscordLogo,
    Lifebuoy,
    TerminalWindow,
    BookmarkSimple,
    X,
    Minus,
    Funnel,
    Square,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    TrayArrowDown,
    Lock,
    // Settings palette.
    Check,
    ArrowUpRight,
    Info,
    Keyboard,
    TextAa,
    TextT,
    Gauge,
    CursorClick,
    Drop,
    MagnifyingGlassPlus,
    Sparkle,
    AppWindow,
    SlidersHorizontal,
    Leaf,
    ArrowsVertical,
    Translate,
    FolderOpen,
    FolderMeasure,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum FileTypeIcon {
    Folder,
    File,
    Document,
    Pdf,
    Image,
    Audio,
    Video,
    Code,
    Python,
    Archive,
    Presentation,
}

impl FldrIcon {
    /// Whether this icon variant has a faithful Segoe Fluent / MDL2 glyph mapping.
    /// Icons without a native Windows glyph (or with mismatched glyphs like GitBranch
    /// or TreeStructure which would otherwise map to a plain folder or webcam icon)
    /// return false and render via Phosphor SVG.
    #[inline]
    pub(crate) const fn has_windows_glyph(self) -> bool {
        !matches!(
            self,
            Self::TerminalWindow
                | Self::GitBranch
                | Self::TreeStructure
                | Self::Gauge
                | Self::CursorClick
                | Self::Drop
                | Self::Sparkle
                | Self::AppWindow
                | Self::SlidersHorizontal
                | Self::Leaf
                | Self::ArrowsVertical
                | Self::Translate
                | Self::FolderOpen
                | Self::FolderMeasure
                | Self::FolderCompare
                | Self::Dropbox
                | Self::Seafile
                | Self::GoogleDrive
                | Self::OneDrive
        )
    }

    #[inline]
    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::FolderMeasure => "icons/fileop-folder-size.svg",
            Self::House => "icons/ph/house.svg",
            Self::Monitor => "icons/ph/monitor.svg",
            Self::Folder => "icons/ph/folder.svg",
            Self::File => "icons/ph/file.svg",
            Self::TextFile => "icons/ph/file-text.svg",
            Self::Download => "icons/ph/download-simple.svg",
            Self::Image => "icons/ph/image.svg",
            Self::Audio | Self::Music => "icons/ph/music-notes.svg",
            Self::Video => "icons/ph/film-strip.svg",
            Self::Cloud => "icons/ph/cloud.svg",
            Self::Dropbox => "icons/providers/dropbox.svg",
            Self::Seafile => "icons/providers/seafile.svg",
            Self::GoogleDrive => "icons/providers/google-drive.svg",
            Self::OneDrive => "icons/providers/onedrive.svg",
            Self::FolderCompare => "icons/folder-compare.svg",
            Self::HardDrives => "icons/ph/hard-drives.svg",
            Self::HardDrive => "icons/ph/hard-drive.svg",
            Self::HardDriveSystem => "icons/ph/hard-drive-system.svg",
            Self::Usb => "icons/ph/usb.svg",
            Self::Phone => "icons/phone.svg",
            Self::Details => "icons/ph/list-dashes.svg",
            Self::Grid => "icons/ph/grid-four.svg",
            Self::List => "icons/ph/list-bullets.svg",
            Self::Columns => "icons/ph/columns.svg",
            Self::CaretDown => "icons/ph/caret-down.svg",
            Self::CaretRight => "icons/ph/caret-right.svg",
            Self::Search => "icons/ph/magnifying-glass.svg",
            Self::Copy => "icons/ph/copy-simple.svg",
            Self::Scissors => "icons/ph/scissors.svg",
            Self::Clipboard => "icons/ph/clipboard.svg",
            Self::Star => "icons/ph/star.svg",
            Self::StarFill => "icons/ph/star-fill.svg",
            Self::Plus => "icons/ph/plus.svg",
            Self::Lightning => "icons/ph/lightning.svg",
            Self::Command => "icons/ph/command.svg",
            Self::Gear => "icons/ph/gear.svg",
            Self::Palette => "icons/ph/palette.svg",
            Self::UserSwitch => "icons/ph/user-switch.svg",
            Self::PuzzlePiece => "icons/ph/puzzle-piece.svg",
            Self::ArrowsLeftRight => "icons/ph/arrows-left-right.svg",
            Self::SplitHorizontal => "icons/ph/split-horizontal.svg",
            Self::SplitVertical => "icons/ph/split-vertical.svg",
            Self::SidebarSimple => "icons/ph/sidebar-simple.svg",
            Self::Eye => "icons/ph/eye.svg",
            Self::PencilSimple => "icons/ph/pencil-simple.svg",
            Self::ArrowCounterClockwise => "icons/ph/arrow-counter-clockwise.svg",
            Self::ArrowClockwise => "icons/ph/arrow-clockwise.svg",
            Self::SelectionAll => "icons/ph/selection-all.svg",
            Self::SelectionInverse => "icons/ph/selection-inverse.svg",
            Self::SortAscending => "icons/ph/sort-ascending.svg",
            Self::TreeStructure => "icons/ph/tree-structure.svg",
            Self::GitBranch => "icons/ph/git-branch.svg",
            Self::ClockCounterClockwise => "icons/ph/clock-counter-clockwise.svg",
            Self::Trash => "icons/ph/trash.svg",
            Self::Tag => "icons/ph/tag.svg",
            Self::GlobeSimple => "icons/ph/globe-simple.svg",
            Self::DiscordLogo => "icons/ph/discord-logo.svg",
            Self::Lifebuoy => "icons/ph/lifebuoy.svg",
            Self::TerminalWindow => "icons/ph/terminal-window.svg",
            Self::BookmarkSimple => "icons/ph/bookmark-simple.svg",
            Self::X => "icons/ph/x.svg",
            Self::Minus => "icons/ph/minus.svg",
            Self::Funnel => "icons/ph/funnel.svg",
            Self::Square => "icons/ph/square.svg",
            Self::ArrowLeft => "icons/ph/arrow-left.svg",
            Self::ArrowRight => "icons/ph/arrow-right.svg",
            Self::ArrowUp => "icons/ph/arrow-up.svg",
            Self::ArrowDown => "icons/ph/arrow-down.svg",
            Self::TrayArrowDown => "icons/ph/tray-arrow-down.svg",
            Self::Lock => "icons/ph/lock-simple.svg",
            Self::Check => "icons/ph/check.svg",
            Self::ArrowUpRight => "icons/ph/arrow-up-right.svg",
            Self::Info => "icons/ph/info.svg",
            Self::Keyboard => "icons/ph/keyboard.svg",
            Self::TextAa => "icons/ph/text-aa.svg",
            Self::TextT => "icons/ph/text-t.svg",
            Self::Gauge => "icons/ph/gauge.svg",
            Self::CursorClick => "icons/ph/cursor-click.svg",
            Self::Drop => "icons/ph/drop.svg",
            Self::MagnifyingGlassPlus => "icons/ph/magnifying-glass-plus.svg",
            Self::Sparkle => "icons/ph/sparkle.svg",
            Self::AppWindow => "icons/ph/app-window.svg",
            Self::SlidersHorizontal => "icons/ph/sliders-horizontal.svg",
            Self::Leaf => "icons/ph/leaf.svg",
            Self::ArrowsVertical => "icons/ph/arrows-vertical.svg",
            Self::Translate => "icons/ph/translate.svg",
            Self::FolderOpen => "icons/ph/folder-open.svg",
        }
    }
}


#[inline]
pub(crate) fn icon(kind: FldrIcon, size: f32, color: Hsla) -> AnyElement {
    svg()
        .path(kind.path())
        .size(crate::ui::rem_px(size))
        .flex_none()
        .text_color(color)
        .into_any_element()
}

#[inline]
pub(crate) fn windows_icon(kind: FldrIcon, size: f32, color: Hsla) -> AnyElement {
    div()
        .size(crate::ui::rem_px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .font_family("Segoe Fluent Icons")
        .text_size(crate::ui::rem_px(size))
        .text_color(color)
        .child(windows_icon_glyph(kind))
        .into_any_element()
}

/// Render either a Windows Fluent icon or an SVG icon based on the active theme.
#[inline]
pub(crate) fn theme_icon(
    kind: FldrIcon,
    size: f32,
    color: Hsla,
    windows_theme: bool,
) -> AnyElement {
    if windows_theme && kind.has_windows_glyph() {
        windows_icon(kind, size, color)
    } else {
        icon(kind, size, color)
    }
}

#[inline]
pub(crate) fn windows_icon_glyph(kind: FldrIcon) -> &'static str {
    match kind {
        FldrIcon::Lock => "\u{E72E}",
        FldrIcon::House => "\u{E80F}",
        FldrIcon::Monitor => "\u{E7F4}",
        FldrIcon::Folder => "\u{E8B7}",
        FldrIcon::File | FldrIcon::TextFile => "\u{E8A5}",
        FldrIcon::Download => "\u{E896}",
        FldrIcon::Image => "\u{E8B9}",
        FldrIcon::Audio | FldrIcon::Music => "\u{EC4F}",
        FldrIcon::Video => "\u{E8B2}",
        FldrIcon::Cloud | FldrIcon::Dropbox | FldrIcon::Seafile | FldrIcon::GoogleDrive | FldrIcon::OneDrive => "\u{E753}",
        FldrIcon::HardDrives | FldrIcon::HardDrive | FldrIcon::HardDriveSystem => "\u{EDA2}",
        FldrIcon::Usb => "\u{E88E}",
        FldrIcon::Phone => "\u{E8EA}",
        FldrIcon::Trash => "\u{E74D}",
        FldrIcon::ArrowLeft => "\u{E72B}",
        FldrIcon::ArrowRight => "\u{E72A}",
        FldrIcon::ArrowUp => "\u{E74A}",
        FldrIcon::ArrowDown => "\u{E74B}",
        FldrIcon::Plus => "\u{E710}",
        FldrIcon::X => "\u{E711}",
        FldrIcon::Search => "\u{E721}",
        FldrIcon::BookmarkSimple => "\u{E734}",
        FldrIcon::CaretDown => "\u{E70D}",
        FldrIcon::CaretRight => "\u{E76C}",
        FldrIcon::Details => "\u{E8FD}",
        FldrIcon::Grid => "\u{ECA5}",
        FldrIcon::List => "\u{EA37}",
        FldrIcon::Columns => "\u{E9D2}",
        FldrIcon::Copy => "\u{E8C8}",
        FldrIcon::Scissors => "\u{E8C6}",
        FldrIcon::Clipboard => "\u{E77F}",
        FldrIcon::Star => "\u{E734}",
        FldrIcon::StarFill => "\u{E735}",
        FldrIcon::Lightning => "\u{E945}",
        FldrIcon::Command => "\u{E765}",
        FldrIcon::Gear => "\u{E713}",
        FldrIcon::Palette => "\u{E771}",
        FldrIcon::UserSwitch => "\u{E748}",
        FldrIcon::PuzzlePiece => "\u{EA86}",
        FldrIcon::ArrowsLeftRight => "\u{E8AB}",
        FldrIcon::SplitHorizontal => "\u{E9EF}",
        FldrIcon::SplitVertical => "\u{E9F0}",
        FldrIcon::SidebarSimple => "\u{E700}",
        FldrIcon::Eye => "\u{E890}",
        FldrIcon::PencilSimple => "\u{E70F}",
        FldrIcon::ArrowCounterClockwise => "\u{E72C}",
        FldrIcon::ArrowClockwise => "\u{E72A}",
        FldrIcon::SelectionAll => "\u{E762}",
        FldrIcon::SelectionInverse => "\u{E8B5}",
        FldrIcon::SortAscending => "\u{E8CB}",
        FldrIcon::TreeStructure => "\u{E8B7}",
        // Segoe Fluent / MDL2 has no Git Branch icon (\u{E8B8} is webcam in Fluent);
        // excluded from Windows glyphs via FldrIcon::has_windows_glyph().
        FldrIcon::GitBranch => "\u{E8B8}",
        FldrIcon::ClockCounterClockwise => "\u{E81C}",
        FldrIcon::Tag => "\u{E8EC}",
        FldrIcon::GlobeSimple => "\u{E774}",
        FldrIcon::DiscordLogo => "\u{E8F2}",
        FldrIcon::Lifebuoy => "\u{E789}",
        FldrIcon::TerminalWindow => "\u{E756}",
        FldrIcon::Minus => "\u{E738}",
        FldrIcon::Funnel => "\u{E71C}",
        FldrIcon::Square => "\u{E739}",
        FldrIcon::TrayArrowDown => "\u{E896}",
        FldrIcon::Check => "\u{E73E}",
        FldrIcon::ArrowUpRight => "\u{E8A7}",
        FldrIcon::Info => "\u{E946}",
        FldrIcon::Keyboard => "\u{E765}",
        FldrIcon::TextAa => "\u{E8D2}",
        FldrIcon::TextT => "\u{E8E9}",
        FldrIcon::MagnifyingGlassPlus => "\u{E8A3}",
        // No faithful Fluent glyph; excluded via has_windows_glyph().
        FldrIcon::Gauge | FldrIcon::CursorClick | FldrIcon::Drop | FldrIcon::Sparkle | FldrIcon::AppWindow | FldrIcon::SlidersHorizontal | FldrIcon::Leaf | FldrIcon::ArrowsVertical | FldrIcon::Translate | FldrIcon::FolderOpen | FldrIcon::FolderMeasure | FldrIcon::FolderCompare => "",
    }
}

#[inline]
pub(crate) fn fldr_logo(size: f32) -> AnyElement {
    img("icons/fldr-logo.png")
        .size(crate::ui::rem_px(size))
        .flex_none()
        .into_any_element()
}

/// Cache the finalized FLDR artwork, preserving its colors on every theme.
fn fldr_logo_image(dark: bool) -> std::sync::Arc<gpui::RenderImage> {
    use std::sync::{Arc, LazyLock};
    fn decode(_dark: bool) -> Arc<gpui::RenderImage> {
        let mut pixels = image::load_from_memory(include_bytes!("../../../../FLDR-logo.png"))
            .expect("embedded FLDR icon must decode").into_rgba8();
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2); // GPUI uploads straight BGRA.
        }
        Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)]))
    }
    static WHITE: LazyLock<Arc<gpui::RenderImage>> = LazyLock::new(|| decode(true));
    static BLACK: LazyLock<Arc<gpui::RenderImage>> = LazyLock::new(|| decode(false));
    if dark { WHITE.clone() } else { BLACK.clone() }
}

pub(crate) fn themed_fldr_logo(size: f32, dark: bool) -> AnyElement {
    img(fldr_logo_image(dark))
        .size(crate::ui::rem_px(size)).flex_none().into_any_element()
}

/// Lightweight fallback while native or custom icons are unavailable.
#[inline]
pub(crate) fn file_type_icon(kind: &FileKind, extension: Option<&str>, size: f32) -> AnyElement {
    let glyph = match file_type_icon_kind(kind, extension) {
        FileTypeIcon::Folder => FldrIcon::Folder,
        FileTypeIcon::Image => FldrIcon::Image,
        FileTypeIcon::Audio => FldrIcon::Audio,
        FileTypeIcon::Video => FldrIcon::Video,
        FileTypeIcon::Document | FileTypeIcon::Pdf => FldrIcon::TextFile,
        _ => FldrIcon::File,
    };
    let color = if matches!(kind, FileKind::Dir) {
        gpui::hsla(0.12, 0.75, 0.55, 1.0)
    } else {
        gpui::hsla(0., 0., 0.55, 1.0)
    };
    icon(glyph, size, color)
}

#[inline]
pub(crate) fn file_type_icon_kind(kind: &FileKind, extension: Option<&str>) -> FileTypeIcon {
    match kind {
        FileKind::Dir => FileTypeIcon::Folder,
        FileKind::Symlink => FileTypeIcon::File,
        FileKind::File => extension.map_or(FileTypeIcon::File, file_type_icon_for_ext),
    }
}

#[inline]
fn file_type_icon_for_ext(ext: &str) -> FileTypeIcon {
    if ext.eq_ignore_ascii_case("pdf") {
        FileTypeIcon::Pdf
    } else if ext.eq_ignore_ascii_case("py") {
        FileTypeIcon::Python
    } else if matches_ext(ext, IMAGE_EXTS) {
        FileTypeIcon::Image
    } else if matches_ext(ext, AUDIO_EXTS) {
        FileTypeIcon::Audio
    } else if matches_ext(ext, VIDEO_EXTS) {
        FileTypeIcon::Video
    } else if matches_ext(ext, CODE_EXTS) {
        FileTypeIcon::Code
    } else if matches_ext(ext, ARCHIVE_EXTS) {
        FileTypeIcon::Archive
    } else if matches_ext(ext, PRESENTATION_EXTS) {
        FileTypeIcon::Presentation
    } else if matches_ext(ext, DOCUMENT_EXTS)
        || matches_ext(ext, SPREADSHEET_EXTS)
        || matches_ext(ext, TEXT_EXTS)
    {
        FileTypeIcon::Document
    } else {
        FileTypeIcon::File
    }
}

#[inline]
fn matches_ext(ext: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}
