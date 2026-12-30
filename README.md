<p align="center"><img src="FLDR-logo.png" width="66" alt="FLDR"></p>
<h1 align="center">FLDR</h1>
<p align="center"><strong>Windows file manager · 1.6.0 · x64</strong><br>Browse local drives, network shares and Android devices in a tabbed, split-pane workspace.</p>
<p align="center"><a href="https://github.com/digart11/FLDR/releases/tag/v1.6.0"><strong>Download for Windows</strong></a> · <a href="#installation">Install</a> · <a href="SHOWCASE.md">Gallery</a> · <a href="CHANGELOG.md">Changelog</a> · <a href="LICENSE">AGPL-3.0-or-later</a></p>

## Feature overview

| Find and browse | Work with files | Configure and connect |
| --- | --- | --- |
| [Quick Search & Persistent Indexing](#quick-search--persistent-indexing) | [File Dock](#file-dock) | [Android Integration](#android-integration) |
| [Folder Sizes & Statistics](#folder-sizes--statistics) | [Quick View](#quick-view) | [Network Connectivity](#network-connectivity) |
| [File Management & Navigation](#file-management--navigation) | [Image Conversion](#image-conversion) | [Appearance & Customization](#appearance--customization) |
| [Tabs & Session Restoration](#tabs--session-restoration) | [Flat View](#flat-view) | [Performance & Eco Mode](#performance--eco-mode) |
| [Dual-Pane Workspace & Folder Comparison](#dual-pane-workspace--folder-comparison) | [Archives & Private Folders](#archives--private-folders) | [Windows Integration](#windows-integration) |

[Additional Productivity Tools](#additional-productivity-tools) · [Installation](#installation) · [User guide](docs/guide.md)

Shortcuts below are the Windows defaults. Open the **Command Palette** with **Ctrl+Shift+P** to find actions by name. Available commands depend on the current location and selection.

## Quick Search & Persistent Indexing

Use **Go To** to find a file or folder by name, part of a name or path. Save an index for locations you search frequently, or search nearby folders without one.

- **Ctrl+K** opens Go To. **Ctrl+Space** switches between **Here** and a broader **Quick** or **Indexed** search. Use the arrow keys to select a result and **Ctrl+R** to reveal it in its folder.
- **Here** searches up to six levels and 50,000 entries. Quick suggestions can draw on up to 10,000 nearby files. **Search all drives in Go To** is a separate temporary option.
- Under **Settings → Performance**, choose **Index current folder** or **Index current drive**. Each indexed location supports up to 500,000 directories, including its root.
- Pause updates, refresh incomplete coverage, remove one location or clear the index. Saved indexes survive restarts. On supported NTFS volumes, FLDR can use change records to catch up after time away.
- Access restrictions and online-only content can limit results. See [search scopes and recovery](docs/guide.md#quick-search-and-indexing).

## Folder Sizes & Statistics

The **Size** column in Details shows recursive logical sizes for folders. The optional **Folder Intelligence Header** summarizes the current listing, so its immediate file total can differ from a recursive total.

- Select a folder and use **Calculate Folder Size** (**Ctrl+Alt+F3**) on demand. Automatic calculations have separate switches for SSDs, hard disks and network drives.
- FLDR retrieves available totals together for visible folders, reuses cached results and updates affected branches. Neither mode requires a persistent search index.
- Hover over a size to check freshness and coverage. Restricted folders, recursive links and unavailable cloud files can leave a total partial. A blank value can mean no usable total is available yet.
- Use the header to inspect file and folder counts, filter by category or toggle hidden items within a pane.

<a href="images/guide/totals.png"><img src="images/guide/totals.png" alt="Details shows Camera originals at 18.7 GB, Brand kit at 488 MB and folder and file counts."></a>

## File Management & Navigation

Browse by path, bookmark or drive. Choose **Details** for sortable metadata, **Grid** for thumbnails, or **List**, **Columns (Miller)** and **Tree** for other ways to navigate a hierarchy.

- Use breadcrumb segments to jump to an ancestor. **Alt+Left/Right** follows history, **Alt+Up** opens the parent and **F5** refreshes.
- **Ctrl+F** filters the current folder. **Ctrl+Shift+F** toggles expanded search through subfolders. Use content search to find text inside files.
- Filter by type or size, show files or folders separately, and group by name, type, size or date. **Ctrl+H** toggles hidden items.
- Drag a selection rectangle in Details or Grid. Use **Shift** to extend a range, **Ctrl+A** to select all and **Ctrl+Shift+I** to invert the selection.
- **Ctrl+Shift+N** creates a folder, **F2** renames, **Ctrl+Shift+C** copies paths and **Alt+Enter** opens properties. Right-click for selection-specific commands, view options and sorting.

<a href="images/guide/workspace.png"><img src="images/guide/workspace.png" alt="Northline in Details view with a guide to tabs, navigation, toolbar, sidebar, filters and folder tools"></a>

## Tabs & Session Restoration

Keep several locations open in one window. Session autosave restores tabs and pane layouts when you return.

- **Ctrl+T** or **+** opens **This PC**. **Ctrl+Enter** opens selected folders in tabs. Restored tabs and explicit launch paths take precedence over the fresh-session location.
- **Ctrl+Tab** and **Ctrl+Shift+Tab** cycle through tabs. **Ctrl+1** through **Ctrl+9** select a tab directly.
- Reorder tabs with **Ctrl+Shift+Page Up/Down**, or detach a tab into its own window. **Ctrl+F4** closes a tab and **Ctrl+Shift+T** reopens a closed tab.
- Use **Save Session** to write the current settings, pane layout and profiles immediately. Portable-device tabs reopen at This PC.

## Dual-Pane Workspace & Folder Comparison

Browse two locations side by side with independent selections and filters. Compare a working folder with a delivery folder before copying changes.

- **Ctrl+Shift+S** toggles split view. Choose **Split Horizontal** for side-by-side panes or press **Ctrl+Alt+S** to stack them.
- **Ctrl+Shift+Enter** opens a folder in a right-hand split. **F6** moves focus to the next pane. **Ctrl+Shift+W** closes a pane.
- **Compare folders** marks matches, differences and entries present on only one side. The default comparison uses metadata.
- Right-click the comparison button to enable SHA-256 content checks. An item without a badge is unverified.

<a href="images/guide/compare.png"><img src="images/guide/compare.png" alt="Print proofs and Delivery compared side by side. Edition 01 matches, Edition 02 differs and Project brief appears only on the left."></a>

## File Dock

Collect files from several folders before choosing a destination. Parking items keeps the originals in place while you continue browsing.

- Select items and choose **Park in File Dock**, or drag them to the dock.
- Collapse the dock while navigating, then expand it to review the collection.
- Copy or move the collection to the destination in one operation.

<a href="images/guide/collection.png"><img src="images/guide/collection.png" alt="File Dock with three Northline prints and controls for copying or moving the collection"></a>

## Quick View

Press **Space** to preview a selection without opening its associated application. Use the arrow keys to browse adjacent items, or keep the **Inspector** open beside the listing with **Ctrl+I**.

- Preview images, text, PDFs and supported audio or video. DOCX text previews work without extensions.
- Zoom into images. Supported RAW files can use embedded JPEG previews, and Photoshop files can use an available composite.
- HEIC and HEIF support uses Windows Imaging Component. Decoding may require the Windows HEIF and HEVC extensions. Media playback also depends on installed codecs.
- Place the Inspector at window level or give each tab its own panel.

<a href="images/guide/preview.png"><img src="images/guide/preview.png" alt="Afterglow in Quick View with zoom and navigation controls"></a>

## Image Conversion

Select one or more supported still images and open **Convert files** with **Ctrl+Alt+C**. Choose the output format and destination before starting the batch.

- Export **JPEG**, **PNG** or **lossless WebP**. Set a maximum image size and adjust JPEG quality. The quality control does not affect lossless WebP.
- Conversion uses the primary still image and produces SDR output with an sRGB profile. Input is limited to 128 MiB and decoding to 80 megapixels.
- Selected readable EXIF camera, lens, exposure and capture fields can carry over. GPS fields are omitted.

<a href="images/guide/export.png"><img src="images/guide/export.png" alt="Convert files with a Northline HEIC print selected for JPEG export"></a>

## Flat View

Use **Ctrl+B** to show files from nested folders in one listing without changing the directory structure. This is useful for reviewing or selecting files scattered across subfolders.

- Toggle **Branch / Flatten View** from the toolbar or command palette.
- Review early results while scanning continues and track live file and folder counts.
- Sort the combined listing or cancel the scan to return to the folder.

## Android Integration

Connect a compatible Android phone by USB, unlock it and choose **File transfer (MTP)**. Open the device under **This PC** and select its storage.

- Navigate Details or Grid with the arrow keys, **Enter** and **Backspace**. **F5** refreshes the listing. Use **Space** and the arrow keys to review supported photos up to 128 MiB.
- Copy files and folders between the phone and local storage with **Ctrl+C / Ctrl+V** or drag between panes in one window. Keep the upload tab open.
- Copies preserve originals and avoid overwriting destinations. FLDR reads uploads back for comparison and checks download lengths when the device reports them.
- Create folders and rename items where the device permits. **Device deletion is permanent** and requires confirmation. Deletion supports selected files or one empty folder.
- Device capabilities and Windows drivers vary. Use local storage between phones or before copying to a network share. [Transfer limits and cancellation](docs/guide.md#portable-devices)

## Network Connectivity

Open Windows shares or connect to a remote server through the Network view. Saved connection profiles let you return to frequently used hosts.

- Browse **SMB** shares through Windows using UNC paths or mapped drives.
- Connect over **FTP**, **FTPS** with explicit or implicit TLS, or **SFTP**. Plain FTP does not encrypt traffic.
- Use an SSH key file for supported SFTP connections. FLDR stores remembered credentials and SSH trust records using Windows data protection.

## Appearance & Customization

Adjust the workspace for the display and the type of files you browse. **Settings** opens with <kbd>Ctrl</kbd> + <kbd>,</kbd>.

- Choose a theme, adjust glass opacity and toggle interface animations. New profiles start with **Evergreen Bloom Glass**.
- Preview installed fonts, change file and panel text size, and scale the interface separately. **Ctrl+0** resets interface zoom.
- Use native Windows icons or an optional downloadable icon pack.
- Reorder or hide toolbar actions, show individual labels and restore the default toolbar. **Ctrl+Alt+B** collapses the sidebar.

<a href="images/guide/appearance.png"><img src="images/guide/appearance.png" alt="Appearance settings with Evergreen Bloom Glass, Windows icons and Segoe UI selected"></a>

## Performance & Eco Mode

**Eco Mode** limits background concurrency and trims inactive image and listing caches. It retains the same search coverage and folder-size options.

- Automatic folder calculations pause while FLDR is minimized. Large folders can still take time on the first visit.
- Saved indexes reuse unchanged records and reconcile affected locations after restart. Locations without usable change records may need a fresh scan.
- For slower storage, leave automatic statistics off for that drive type and request totals as needed.

## Windows Integration

FLDR uses Windows Shell operations for local file management. An external transfer manager is optional.

- Copy, cut and paste with **Ctrl+C**, **Ctrl+X** and **Ctrl+V**. When dragging to Explorer, hold **Ctrl** to copy or **Shift** to move. The destination determines which operations it accepts.
- Compatible **Copy Manager** installations can handle eligible transfers. Windows handles local moves that include a folder crossing drives. Phone transfers use Windows Portable Devices directly.
- **Shift+F10** opens the context menu. Use available Shell actions, create shortcuts, open a terminal or restore items from the Recycle Bin.
- Optionally register FLDR for folders and drives or enable **Win+E**. The latter can also affect pinned Explorer icons. Repair registration after moving FLDR. [Windows integration details](docs/windows-reveal.md)

## Archives & Private Folders

Browse supported archives as read-only folders, or protect a local directory with a passphrase. These are separate workflows with different access requirements.

- Browse and extract ZIP, 7z and supported TAR archives, including gzip, bzip2 and xz variants. RAR support depends on the UnRAR component. Use **Compress to ZIP** to package a selection.
- Choose **Protect with password** on one local folder and select the profiles allowed to access it. Unlock from the Inspector or context menu.
- Windows filesystem mounting requires optional **WinFsp**. Read the [private folder guide](docs/private-folders.md) before moving or modifying a protected container.

## Additional Productivity Tools

Use the command palette to find tools that are not pinned to the toolbar. Assign shortcuts to frequently used commands in Settings.

- **Batch Rename** applies a naming pattern to selected files and checks for collisions. **Ctrl+Z** and **Ctrl+Shift+Z** undo and redo supported operations.
- **Tags and bookmarks** organize files and frequently used locations. Profiles keep separate preferences and shortcuts.
- **Extension Manager** (**Ctrl+Shift+X**) installs local packages from a ZIP or folder. Online marketplace browsing is disabled. Optional tools such as Pandoc and Opus may require separate downloads. [Extension guide](docs/extensions.md)
- **F1** opens the built-in guide. The [screenshot gallery](SHOWCASE.md) shows the fictional Northline print studio in Grid, Details, Quick View, conversion and File Dock.

## Installation

Download the Windows x64 ZIP, verify its checksum and extract the whole folder. Run **FLDR.exe**. Settings stay in your Windows profile.

[Setup, upgrades and format limits](docs/guide.md) · [Build instructions](packaging/README.md) · [Notices](NOTICE) · [Third-party licenses](legal/THIRD-PARTY-NOTICES.txt) · [Source availability](docs/fileop-source-availability.txt)

Based on [Atlas](https://github.com/neondeex/atlas-filemanager) by the Atlas contributors. FLDR modifications © 2026 LW. [AGPL-3.0-or-later](LICENSE). Fonts, artwork and UnRAR retain their own terms.
