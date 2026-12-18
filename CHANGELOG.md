# Changelog

All notable changes to FLDR are documented here.

## [1.4.0] — In development

### RC1 · `46acf93` · `v1.4.0-rc1`

- Added FTP, explicit and implicit FTPS, and SFTP connections, with transfer recovery.
- Extended Quick View with animated images, native media playback, selectable text, PSD composites and additional metadata.

### RC2 · Development branch

- Added **Settings → Files → Folder Intelligence Header**, off by default. Each pane shows immediate counts, a category bar based on item counts and a recursive byte total only when the statistics cache reports an exact result.
- Select a category to narrow the current listing. Select it again or use **×** on the active category to clear it. The eye toggles hidden items temporarily. Counts include eligible hidden children. Windows system entries are excluded from the header listing.
- Fixed a split-pane path mismatch that could copy a loaded provider's rows into a new pane showing a different folder. Splits now have independent selection, filters and watchers.
- Protected directory previews, results and errors against superseded navigation. Expanded Tree requests now carry their own operation and source location.
- Discarded previous connection rows when the next network session is unavailable. Quick search now checks the listing version and visibility options before applying background row indices.
- Restricted watcher updates to immediate directory children and handled moves across directory boundaries.

### Open reliability investigation

The intermittent local-drive content changes, unexpected hidden folders, empty drive views after network access and incorrect icons reported in RC1 have no confirmed common cause. The fixes above address specific failure paths. See [RC2 validation](docs/rc2-validation.md) for test scope, measurements and limitations.

## [1.1.0]

### File operations and reliability

- Improved Fast Recycle for eligible local operations, including Recycle Bin quota handling and nested folders.
- Reduced unnecessary transfer-panel interruptions in supported Windows file operations.

### Native Windows integration

- Corrected native Windows icon sizing in Large and Extra Large grid views.
- Improved loading of native Windows context menu entries.
- Added native Places icons and improved recognition and names for supported cloud folders. Bundled provider artwork uses a neutral cloud-folder icon.

### Workspace

- Added List and Grid layouts for Places.
- Added control over active-pane highlighting in split views.
- Refined the defaults for new setups.
- Fixed File Dock scrolling when the staged list exceeds the available panel height.

## [1.0.1]

### File operations

- Native Windows copy and move handling, with guarded deletion paths and improvements to Fast Recycle and Undo.
- Cut items stay visually dimmed while they remain on the Windows clipboard.

### Windows integration

- Right-button drag and drop offers Copy Here, Move Here and Create Shortcut Here.
- Copy Current Folder Path uses the focused pane and can be remapped.
- Windows Shell shortcut overlays and supported cloud-file status badges appear where available.

### Browsing and previews

- Large folders stay more responsive during sorting and selection updates, with better handling of folder change notifications.
- Improved thumbnail retries, animated GIF previews and support for images with mislabeled extensions.

## [1.0.0] - 2026-11-27

First FLDR 1.0 release.

### New features

- Independent windows and detachable tabs.
- Window, tab, and session restoration.
- Folder comparison with optional SHA-256 content verification.
- Compact, color-coded folder comparison labels.
- Folder-specific view and sorting preferences.
- Adaptive column layouts in split panes.
- Drag-and-drop navigation through tabs and breadcrumbs.
- Native Dropbox and Seafile folder icon recognition.
- Improved SMB server and shared-folder browsing.
- Optional Windows Win+E integration.
- Seven FLDR themes.
- Zebra-striped Details view and configurable row spacing.
- Folder-size display in Large Icons view.
- Control over file extension visibility.

### Performance

- Optimized WIC JPEG thumbnail decoding.
- Improved directory listing performance.
- Faster folder-size calculations.
- Fast Recycle for eligible local file operations.
- Deferred loading of inactive restored tabs.
- Removed unused startup navigation indexing.
- Reduced unnecessary background workers.
- Improved shell-menu worker lifecycle management.
- Reduced redundant configuration and theme writes.

### Windows integration

- Improved native Windows Shell file operations.
- Refined file-type and folder icons.
- Improved native context menu handling.
- Improved navigation between local and network locations.

### Interface

- Refined tabs, sidebar, and navigation controls.
- Improved split-pane layouts.
- Refined folder comparison indicators.
- Improved appearance consistency.

### Privacy and local-first operation

- Removed automatic commercial entitlement checks.
- Disabled automatic telemetry reporting.
- Disabled automatic cloud mounting and update checks.
- Removed unnecessary startup network discovery.
- Removed legacy and unused interface components.

### Distribution

- Standalone Windows executable.
- Portable distribution without an installer.
- No external copy manager required.

### Validation

- Fast Recycle tested with 20,000 files and hash-verified restoration.
- JPEG thumbnail and directory-listing improvements benchmarked.
- Multiple windows and restored tabs tested.
- Optimized release build verified.

---

## Upstream Atlas history

The following entries document releases of the original Atlas project.
Features described below may have been changed or removed in FLDR.

## [0.1.5] - 2026-11-05

### New

- Settings redesigned as a searchable palette, with French and more languages selectable.
- Atlas Ember theme, theme editor improvements and new interface icons.
- Local file conversion with a radial menu, including FLAC, H.264/AAC video and optional Opus.
- Quick actions ring for converting and acting on selected files.
- Atlas Free and Atlas Premium. Premium unlocks with a license key, or in-app through the Microsoft Store in regional-price markets.

### Fixed

- Crash on launch caused by some shell extensions, such as Google Drive for desktop (#1, #3).
- Opening sub-folders on SMB and other cloud connections (#2).
- Typing into the fields of the add-connection dialog.

### Stability

- Crash reports with symbolized stacks that can be sent from the app.
- Recovery from worker failures and poisoned locks instead of closing the app.

## [0.1.0] - 2026-10-11

First public alpha.

### Highlights

- Native, GPU-accelerated file manager for Windows built with Rust and GPUI.
- Grid, List, Details, Miller columns and Tree views; tabs and split panes.
- Command palette, fuzzy go-to, indexed search and previews.
- Local file conversion, archives browsed as folders, tags and profiles.
- Optional first-party extensions (icon themes, thumbnails, Pandoc, Opus, cloud drives, document previews).
- Experimental Linux packaging (Debian/Ubuntu, Fedora/openSUSE, Arch, portable); not yet a supported release.
