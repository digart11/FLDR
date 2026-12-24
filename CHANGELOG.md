# Changelog

## [1.4.0]

Changes since the public 1.2.0 release.

### First run and Reset Settings

- Start in Evergreen Bloom Glass with Segoe UI 13, 90% Global Zoom and a Details layout with alternating rows.
- Use separate labels for the new-folder, text-file and terminal actions. Show the folder header and calculate local disk statistics automatically. Network calculation remains off.
- Keep saved preferences on upgrade. Reset Settings restores the new appearance and behavior.

### Photos and Quick View

- Use Windows Imaging Component and installed Windows HEIF and HEVC extensions for supported HEIC and HEIF files in Grid, Quick View and Convert files. JPEG, PNG and lossless WebP exports use the primary image, with resizing and JPEG quality controls.
- Show a small embedded preview when available while a larger image loads in the background. Reuse thumbnail work during navigation and release unused Grid textures after the last view finishes using them.
- Apply image orientation and export in SDR with an sRGB profile. Retain selected camera, lens, exposure and capture-time fields for readable EXIF blocks. Do not copy GPS metadata. This is a still-image workflow, with a 128 MiB input limit and an 80-megapixel decode limit.
- Extended Quick View with animated images, native media playback, selectable text, Photoshop composites and more file metadata.

### Archives and transfers

- Stream solid 7z blocks without starting the same block over for each member. Show preparation, measured file and byte progress, the current item when available, waiting states and actionable failures.
- Keep cancellation available during archive inspection and while skipping members. Preserve completed output and clean up incomplete output on cancellation or failure.
- Added FTP, explicit and implicit FTPS and SFTP connections and transfer recovery. Unavailable sessions no longer leave the previous connection's rows visible.
- Resolve mapped drives and UNC paths consistently for supported Copy Manager requests, overlap checks and recovery. Recognize preparation in single and batch transfers. Avoid duplicate execution when the receiver may already own the operation.
- Check for batch rename collisions, improve Windows name handling during moves and Undo, and respect cancellation before committing transfers.

### Folder navigation and performance

- Added the optional Folder Intelligence Header. Each pane has its own counts, category filters and hidden-item toggle. Category widths reflect item counts. Exact cached size totals are distinguished from immediate file sizes.
- Reduced work at startup and when opening large folders. Avoid unnecessary network checks for local statistics and improve discovery of registered sync folders.
- Keep selections, filters, directory watchers and provider listings separate across split panes. Reject stale previews, search results and errors after navigation. Handle moves across folder boundaries.
- Keep reveal requests tied to the requested file through startup and refresh when Windows supplies a filename. Improve tab reuse during Shell callbacks.

### Readability and menus

- Adjust selection text contrast for row stripes, accent opacity and focus. Apply the same contrast to names and metadata.
- Scale file text and interface controls independently. Align row height, scrolling and selection with the chosen font. Improve small text on translucent backgrounds and resolve Segoe UI Variable more reliably.
- Give the active tab a continuous open-bottom outline and improve inactive label contrast and weight.
- Stabilize right-click menus while Shell handlers load. Offer relevant image editors, archive commands, text editing and terminal actions when available. Show common actions for mixed selections. Load the classic Shell menu under **More options** and scroll long menus within the window.

## [1.2.0]

### Windows integration

- Added optional default Windows file manager integration for supported folder opens. Direct Explorer-specific requests may still open File Explorer.
- Handle incoming folder requests and activate an existing FLDR window where applicable.
- Make Windows folder associations reversible and add a way to repair portable registration after moving FLDR.
- Show native Windows file type descriptions in Details, with readable fallbacks where needed.
- Fix shortcut creation when dragging with the right mouse button from FLDR into Windows Explorer or onto the desktop.

### Navigation and workspace

- Add a native **This PC** overview with **Tiles**, **List**, **Details** and **Icons**, native drive icons and capacity indicators.
- Improve breadcrumb navigation and the location selector. From a drive root, **Up** now returns to **This PC**.
- Let users show or hide labels on individual toolbar buttons.
- Refine Settings navigation buttons with clearer styling and larger click targets.
- Make **Ctrl+H** the default shortcut for toggling hidden files. Existing custom bindings and disabled shortcuts are preserved.
- Separate scrollbar behavior for file panes and the sidebar. The sidebar shows scrollbars automatically on hover or while scrolling.

### Context menus

- Remove the embedded search field for a cleaner menu.
- Put **View** at the top of the background context menu.
- Improve Shell menu preparation and caching for eligible selections, reducing redundant Shell queries.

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
