<p align="center">
  <img src="FLDR-logo.png" width="108" alt="FLDR logo">
</p>

# FLDR

**Your files. Your workspace.**

A Windows file manager that adapts to the work in front of you. Keep a project open across tabs and panes, give each folder the view it needs, and switch between saved workspaces with their own layouts, bookmarks and appearance.

**[Download for Windows](https://github.com/digart11/FLDR/releases/latest)** · [Explore the showcase](SHOWCASE.md) · [Changelog](CHANGELOG.md) · [Features](#features-at-a-glance)

**Portable · Open source · No account required**

![FLDR showing project folders beside a grid of photo thumbnails](images/fldr-split.png)

## Features at a glance

| Feature | What it helps you do |
| --- | --- |
| **Workspace Profiles** | Switch between saved layouts, tabs, panes, bookmarks, and appearance. |
| **Themes and visual customization** | Tune colors, glass opacity, icons, spacing, and how split panes stand out. |
| **Miller Columns, Tree, and Branch View** | Follow a deep path, expand a hierarchy, or see files from nested folders in one flat view. |
| **Quick Preview** | View supported photos, design files, and documents without opening their editors. |
| **File Information Inspector** | See exact sizes, dates, paths, and available photo metadata in a docked panel. |
| **Finder and Folder Statistics** | Find files by partial name and check a folder’s size and item counts. |
| **File Dock** | Stage files from different folders before copying or moving them together. |
| **Folder Compare** | Spot different or missing files without changing either folder. Optionally verify file contents with SHA-256. |
| **Batch Rename and Tags** | Rename a selection together or group related files across folders. |
| **Native Windows integration** | Use Windows Shell menus and native file handling, browse SMB shares, and see supported cloud status badges. |

## Your Workspace. Your Way.

Keep research, assets and deliverables together in one window. Split it when two locations need to stay in view, or pull a tab into its own window. Save a workspace for each project and return to the layout you left.

Choose **Miller Columns** to follow a folder path without losing sight of its parents, **Tree** to expand a hierarchy in place, or **Grid, List and Details** to suit what’s in the folder. FLDR can remember a folder’s view and sort order.

## Extensive Visual Customization

Build a bright, compact workspace for dense lists, a quiet solid-dark layout for everyday browsing, or a colored glass theme for visual projects. Adjust themes, transparency, icons, spacing, row stripes, separators and pane emphasis. Save different looks with different workspace profiles.

| Glass and large icons | Dark Details with alternating rows |
| :---: | :---: |
| ![FLDR Large Icons on a colored glass surface](images/fldr-large-icons.png) | ![FLDR Details view with alternating rows](images/fldr-details.png) |

[See the appearance controls](SHOWCASE.md#appearance-and-workspaces)

## Quick Preview

Open an expanded preview of supported photos, design files and documents without launching their editors. Inspect a PSD or supported camera RAW, check a document, or choose the right shot before opening it.

## File Information Inspector

Keep the right-hand Inspector open while you browse. See exact file size, location and dates alongside the file list. Supported photos can show camera metadata, and folders can show calculated sizes and item counts.

![Docked File Information Inspector beside the file list](images/fldr-preview.png)

*The docked Inspector follows your selection without covering the file list.*

## Advanced File Management

### File Dock

Collect files from several locations in a temporary sidebar shelf. Navigate to the destination first, then copy or move the set when you’re ready. Parking files leaves the originals where they are.

### Folder Compare

See what differs and what exists on only one side without changing either folder. Use SHA-256 when you need to distinguish a metadata match from identical file contents.

![FLDR showing matching, different and one-sided entries in Folder Compare](images/fldr-compare.png)

### Finder and Folder Statistics

Find a file from a fragment of its name. Check how much space a folder uses and how many files and subfolders it contains before you move or archive it. [See Folder Statistics in the showcase](SHOWCASE.md#collect-compare-and-organize).

[Explore Branch View, Batch Rename, Tags, archive browsing and more](SHOWCASE.md)

## Performance

**Fast Recycle** uses an optimized path for eligible local operations. FLDR also defers loading inactive restored tabs and uses Windows imaging for optimized JPEG thumbnails, so opening a saved workspace doesn’t require loading every folder at once.

## Native Windows Integration

Use Windows Shell context menus and native file handling, with no separate copy manager required. Browse SMB shares and local cloud folders, and see supported Windows shortcut and cloud status badges. FLDR runs alongside File Explorer; Win+E integration is optional.

## Download and run

Download the **Windows x64 ZIP** under **Assets**, extract the entire archive, and run **FLDR.exe**. No installer, mandatory account or automatic telemetry reporting. Settings stay separate from the executable.

**Requires Windows 11 x64 and the Microsoft Visual C++ x64 runtime.**

## Source and credits

FLDR is an independent project based on [Atlas](https://github.com/neondeex/atlas-filemanager), licensed under **GNU AGPL v3.0 or later**. Original Atlas contributors, LW’s earlier modifications, digART’s FLDR modifications and branding, and third-party licenses are credited in [NOTICE](NOTICE), [LICENSE](LICENSE) and the [legal notices](legal).
