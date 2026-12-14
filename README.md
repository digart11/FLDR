<p align="center">
  <img src="FLDR-logo.png" width="108" alt="FLDR logo">
</p>

# FLDR

**Your files. Your workspace.**

A Windows file manager that adapts to the work in front of you. Keep a project open across tabs and panes, give each folder the view it needs, and switch between saved workspaces with their own layouts, bookmarks and appearance.

**[Download for Windows](https://github.com/digart11/FLDR/releases/latest)** · [Screenshots](#windows-integration-and-navigation-in-120) · [Changelog](CHANGELOG.md) · [Features](#features-at-a-glance)

**Portable · Open source · No account required**

![FLDR workspace in Grid view with project folders, photo thumbnails and folder sizes](images/fldr-workspace-grid.png)

## Features at a glance

| Feature | What it helps you do |
| --- | --- |
| **Workspace profiles** | Switch between saved layouts, tabs, panes, bookmarks and appearance. |
| **Tabs, split panes and windows** | Keep related folders side by side, detach tabs and restore previous sessions. |
| **Themes and visual customization** | Tune colors, glass opacity, icons, spacing and pane emphasis. |
| **Toolbar and labels** | Show text on individual toolbar buttons and leave the rest icon-only. |
| **This PC** | See drives, native icons and storage capacity in Tiles, List, Details or Icons. |
| **Breadcrumbs and location selector** | Jump back through a path, switch locations or go Up from a drive root to This PC. |
| **Flexible folder views** | Browse in Grid, List or Details; follow paths in Miller Columns, expand a Tree or flatten subfolders with Branch View. |
| **Quick Preview** | Open a larger preview of supported photos, design files and documents without launching an editor. |
| **File Information Inspector** | Keep sizes, dates, paths and available photo metadata in a docked panel. |
| **File conversion and image tools** | Convert supported formats or batch resize, rotate, compress and strip metadata from eligible images. |
| **Finder and Command Palette** | Find files by partial name or look up a command without hunting through menus. |
| **File Dock** | Stage files from several locations before copying or moving them together. |
| **Folder Compare and Folder Statistics** | Inspect folder differences, optionally verify contents with SHA-256, and see folder sizes and item counts. |
| **Batch Rename and Tags** | Rename selections together or group related files across folders. |
| **Archives, network and cloud folders** | Browse supported archives, SMB shares and local sync folders with supported status badges. |
| **Native Windows file handling** | Use Windows file type descriptions, use native Shell menus and optionally send supported folder opens to FLDR. |
| **Fast Recycle** | Recycle eligible local items using an optimized path. |

## Windows integration and navigation in 1.2.0

Make FLDR your default file manager for **supported Windows folder opens**, if you want. Incoming folder requests can activate your existing FLDR window. Folder associations are reversible, and portable registration can be repaired if you move FLDR. Requests that explicitly require File Explorer may still open it.

Start from **This PC** to see your drives and free space, navigate through the improved breadcrumbs, or go **Up** from a drive root to get back to the overview. In **Details**, the Type column uses Windows file type descriptions. Context menus are cleaner, with **View** first when you right-click the background. Toolbar labels can be set one button at a time.

![This PC showing two drives with native icons and free-space bars](images/fldr-this-pc.webp)

*This PC shows native drive icons and available space.*

## Your Workspace. Your Way.

Keep research, assets and deliverables together in one window. Split it when two locations need to stay in view, or pull a tab into its own window. Save a workspace for each project and return to the layout you left.

Choose **Miller Columns** to follow a folder path without losing sight of its parents, **Tree** to expand a hierarchy in place, or **Grid, List and Details** to suit what’s in the folder. FLDR can remember a folder’s view and sort order.

![Details view with Windows file types, folder statistics and labeled toolbar buttons](images/fldr-workspace-details.png)

*Details shows native file types and folder counts. The toolbar mixes labeled and icon-only controls.*

## Extensive Visual Customization

Build a bright, compact workspace for dense lists, a quiet solid-dark layout for everyday browsing, or a colored glass theme for visual projects. Adjust themes, transparency, icons, spacing, row stripes, separators and pane emphasis. Save different looks with different workspace profiles.

| Glass and large icons | Dark Details with alternating rows |
| :---: | :---: |
| ![FLDR Large Icons on a colored glass surface](images/fldr-large-icons.png) | ![FLDR Details view with alternating rows](images/fldr-details.png) |

![FLDR’s appearance controls in a dark theme](images/fldr-settings.png)

## Quick Preview

Open an expanded preview of supported photos, design files and documents without launching their editors. Inspect a PSD or supported camera RAW, check a document, or choose the right shot before opening it. For a preview that stays beside the file list, use the docked image preview.

![A postcard shown in FLDR’s docked image preview beside the file list](images/fldr-docked-preview.png)

*Docked image preview, separate from the expanded Quick Preview.*

## File Information Inspector

Keep the right-hand Inspector open while you browse. See exact file size, location and dates alongside the file list. Supported photos can show camera metadata, and folders can show calculated sizes and item counts.

For a quick read without opening the Inspector, the **status bar** can show file size, image dimensions and camera settings.

![FLDR status bar showing a selected NEF file, its dimensions and camera settings](images/fldr-raw-status-bar.svg)

*Status bar detail for a selected NEF file.*

## File Conversion & Image Tools

Convert a design into a PNG, resize photos for delivery or strip supported metadata before sharing. Select one file or a batch and use FLDR’s **Convert** and **Actions** menus without opening an editor. Outputs are written as new files; the originals stay intact.

![FLDR conversion wheel with JPEG selected and output settings visible](images/fldr-convert-png-to-jpeg.png)

*Convert a PNG to JPEG and choose the quality, maximum size and destination before exporting.*

- **Convert formats:** use built-in routes such as PSD to PNG or supported conversions among PNG, JPEG, WebP and BMP.
- **Process images in batches:** resize or rotate supported still images; compress or remove metadata from eligible JPEG and PNG files.
- **Optional tools:** the core image tools work without a separate converter. Other routes depend on installed tools or Windows codecs; for example, optional Opus encoding uses `opusenc`, and PDF compression uses Ghostscript.

<details>
<summary>Supported image actions and formats</summary>

| Action | Supported inputs |
| --- | --- |
| Resize by longest edge or rotate left/right | Supported still JPEG, PNG, WebP and BMP images |
| Compress or remove metadata | Supported JPEG and PNG images |

</details>

## Advanced File Management

### File Dock

Collect files from several locations in a temporary sidebar shelf. Navigate to the destination first, then copy or move the set when you’re ready. Parking files leaves the originals where they are.

<img src="images/fldr-file-dock-scrolling.png" width="219" alt="File Dock showing the scrollbar for a long staged list">

### Folder Compare

See what differs and what exists on only one side without changing either folder. Use SHA-256 when you need to distinguish a metadata match from identical file contents.

![Folder Compare marks matching files and items present on only one side](images/fldr-folder-compare-120.png)

### Folder Statistics

Check how much space a folder uses and how many files and subfolders it contains before you move or archive it.

![Details view showing calculated folder sizes and file and folder counts](images/fldr-folder-statistics.png)

### Find and organize

- **Finder:** look up a file from a fragment of its name, filter the current folder, or search through subfolders.
- **Batch Rename:** rename a selection together or add numbered sequences.
- **Tags:** group and find related files even when they live in different folders.
- **Archives:** browse supported ZIP, RAR, 7z and TAR archives as folders, or create a ZIP from a selection.

## Performance

**Fast Recycle** uses an optimized path for eligible local operations. FLDR also defers loading inactive restored tabs and uses Windows imaging for optimized JPEG thumbnails, so opening a saved workspace doesn’t require loading every folder at once.

## Native Windows Integration

Use Windows Shell context menus and native file handling, with no separate copy manager required. Browse SMB shares and local cloud folders, and see supported Windows shortcut and cloud status badges. Default file manager and Win+E integration are optional. File Explorer remains available.

## Download and run

Download the **Windows x64 ZIP** under **Assets**, extract the entire archive, and run **FLDR.exe**. No installer, mandatory account or automatic telemetry reporting. Settings stay separate from the executable.

**Requires Windows 11 x64 and the Microsoft Visual C++ x64 runtime.**

## Source and credits

FLDR is developed by digART and based on [Atlas](https://github.com/neondeex/atlas-filemanager). It is licensed under **GNU AGPL v3.0 or later**. See [LICENSE](LICENSE), [NOTICE](NOTICE) and the [legal notices](legal) for full credits and third-party license information.
