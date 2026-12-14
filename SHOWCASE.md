# Explore FLDR

[Back to FLDR](README.md) · [Download for Windows](https://github.com/digart11/FLDR/releases/latest)

## Appearance and workspaces

Set up a photography workspace with thumbnails and a glass theme, then switch to a compact development workspace with a solid surface. Workspace profiles keep each setup’s layout, bookmarks and look together.

![FLDR’s appearance controls in a dark theme](images/fldr-settings.png)

| Feature | What you can do |
| --- | --- |
| **Workspace Profiles** | Switch between named configurations with their own tabs, panes, bookmarks, appearance and workspace preferences. |
| **Tabs, split panes and windows** | Keep related folders open side by side, detach a tab to a new window and restore a session later. |
| **Themes and theme editor** | Start from a preset, then tune the colors and glass opacity to suit your workspace. |
| **File-list styling** | Change icon styles, interface scale, spacing, alternating rows and detail separators. Adjust how the active and inactive panes stand out. |
| **Toolbar and sidebar** | Keep useful controls and locations within reach without giving every workspace the same layout. |

### Selective toolbar labels

Show labels only on the actions you want to recognize by name, and leave familiar buttons icon-only. For example, label **New Folder** and **Rename** while keeping the navigation buttons compact.

## Navigation and search

| Feature | What you can do |
| --- | --- |
| **Miller Columns** | Follow a deep path in successive columns while keeping the parent folders visible. |
| **Tree View** | Expand several levels in place to work across a hierarchy. |
| **Branch View** | Bring files from nested subfolders into one flat view without moving them. |
| **Grid, List and Details** | Browse image-heavy folders visually, or switch to a compact list with dates, types and sizes. Save view and sort preferences per folder. |
| **Finder (Go to)** | Search by an approximate name, narrow the current folder with a filter, or expand the search through subfolders. |
| **Places** | Keep bookmarks, recent locations and drives near the file view. |
| **Command Palette and drag-hover navigation** | Find actions by name, or navigate to a destination while dragging files. |

![Details view with Windows file types, folder statistics and labeled toolbar buttons](images/fldr-workspace-details.png)

*Details keeps file types, folder sizes and counts in view. The toolbar mixes labeled and icon-only controls.*

### This PC and breadcrumbs

See local drives with their native Windows icons and storage indicators. Choose **Tiles**, **List**, **Details** or **Icons** to suit the way you browse.

![This PC showing two drives with native icons and free-space bars](images/fldr-this-pc.webp)

*This PC in FLDR 1.2.0, showing native drive icons and free-space bars.*

Use the location selector to jump to a drive, pick a parent from the breadcrumb path, or go **Up** from the drive root to return to **This PC**. In a regular folder, **Details** shows native Windows file type descriptions.

## Quick Preview

Open an expanded viewer over the workspace to check a photo, PDF, design file, code or a document without opening the original application. FLDR includes support for PSD/PSB, selected camera RAW files, supported audio and video, and archive listings.

## File Information Inspector

Open the docked right-hand panel to inspect a selection without covering the browser. It can show exact bytes, location, dates, Windows properties, and available EXIF. A folder selection can show its calculated size and subfolder/file counts. Select several items for a selection summary.

The status bar also gives you a quick read on the selected file without opening the Inspector.

![FLDR status bar showing a selected NEF file, its dimensions and camera settings](images/fldr-raw-status-bar.svg)

*This NEF selection shows file size, dimensions, camera, ISO, aperture, shutter speed and focal length.*

### Docked image preview

Keep an image visible beside the file list while you browse. The docked preview is separate from the expanded Quick Preview viewer and the Inspector’s file details.

![A postcard shown in FLDR’s docked image preview beside the file list](images/fldr-docked-preview.png)

## Collect, compare and organize

| Feature | What you can do |
| --- | --- |
| **File Dock** | Park files and folders from different locations, then copy or move them from the temporary shelf when the destination is ready. |
| **Folder Compare** | See immediate-folder matches, differences and one-sided entries; optionally verify eligible file pairs with SHA-256. |
| **Folder Statistics** | Calculate recursive file and folder counts and total size. Results can appear in Details and the Inspector. |
| **Batch Rename** | Edit a selection together, insert counters, or renumber a sequence without renaming files one at a time. |
| **Tags** | Group and filter related files using labels in FLDR, even when the files live in different folders. |
| **Archive browsing** | Open supported ZIP, RAR, 7z and TAR archives as browsable locations. Create ZIP archives from a selection. |

<img src="images/fldr-file-dock-scrolling.png" width="219" alt="Corrected File Dock showing the scrollbar for a long staged list">

*Scroll through staged items without leaving the current folder. Item names are hidden in this capture.*

![Details view showing calculated folder sizes and file and folder counts](images/fldr-folder-statistics.png)

*Folder Statistics shows size, subfolder count and file count together. This detail crop omits folder names, paths and timestamps.*

[See Folder Compare in action in the README](README.md#folder-compare).

## Performance and Windows integration

- **Fast Recycle** for eligible local items, plus native Windows file operations for everyday transfers.
- **Native Shell menus**, supported right-button drag-and-drop actions, shortcut overlays and supported Cloud Files badges.
- **Network and cloud navigation** for SMB shares and mounted locations, with recognition of supported local sync folders.
- **Optional default file manager and Win+E integration.** Open supported folder requests in FLDR and activate an existing window. Folder associations can be reversed; repair portable registration after moving the executable if needed.
- **Portable and local-first:** no installer, mandatory account or automatic telemetry reporting. Configuration is stored separately from the executable.

<details>
<summary>Compatibility and behavior notes</summary>

Folder Compare is read-only and non-recursive. Metadata matches are not content verification; unreadable files and online-only placeholders can remain unverified. Folder statistics can be cached or incomplete and automatic calculation follows the configured storage policy.

Previews, native properties and archive capabilities vary by format, codec and provider. Some cloud files need to be made available locally before FLDR can preview their contents. Finder searches supported scopes rather than indexing every location on the PC. Content search has separate file and result limits. FLDR tags are not a promise to edit embedded metadata.

Default file manager integration does not intercept every Explorer request. Windows may still use Explorer for requests that explicitly target it. Win+E uses a shared Explorer command, so enabling it may also redirect pinned Explorer shortcuts. Turn it off in FLDR to restore the previous handler.

See [LICENSE](LICENSE), [NOTICE](NOTICE) and [third-party notices](legal) for source and licensing.

</details>
