<p align="center">
  <img src="FLDR-logo.png" width="108" alt="FLDR logo">
</p>

# FLDR

**Your files. Your workspace.**

FLDR is a portable, open-source file manager for Windows 11. Browse in tabs, choose a view that suits each folder, and preview files without opening another app. Use split panes when you need two locations side by side, compare their contents without changing either, and pick up your workspace where you left it.

**[Download for Windows](https://github.com/digart11/FLDR/releases/latest)** · [Changelog](CHANGELOG.md) · [License](LICENSE)

![FLDR split view: a detailed file list on the left and a grid of photo thumbnails on the right](images/fldr-split.png)

## Get started

1. Download the **Windows x64 ZIP** under **Assets** on the [latest release page](https://github.com/digart11/FLDR/releases/latest).
2. Extract the **entire ZIP** into a folder of your choice and run **`FLDR.exe`**. There’s no FLDR installer.
3. If Windows reports a missing Visual C++ runtime, install the [Microsoft Visual C++ Redistributable for x64](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist).

**Requires Windows 11 x64 and the Microsoft Visual C++ x64 runtime.** Settings and profiles are stored separately from the executable. FLDR can run alongside File Explorer; assigning it to `Win+E` is optional. The setting uses a shared Explorer command, so it can also redirect pinned Explorer taskbar shortcuts. Turn it off in FLDR to restore the previous handler.

## Work the way you organize

| When you want to… | Use FLDR to… |
| --- | --- |
| Keep the source and destination in sight | Split the window, open more folders in tabs, or pull a tab into a separate window. Restore your windows, tabs and layouts when you return. Park files in the File Dock while you navigate to their destination. |
| Find a file without retracing your steps | Use indexed fuzzy search in Finder, jump to a folder, follow breadcrumbs, or use the command palette and drag-and-drop navigation. |
| See the details that matter in each folder | Switch between Grid, List, Details, Miller columns and Tree. Save folder-specific views and sorting, and tune themes, icon packs, alternating rows, spacing and layouts. |
| Work with Windows files and shared folders | Use Windows copy, move, delete and context menus, plus Fast Recycle for eligible files. Browse SMB servers and shares; FLDR recognizes Dropbox and Seafile folders for their icons. |
| Look inside an archive | Browse supported ZIP, RAR, 7z and TAR files without leaving the workspace. |

## Compare folders without changing them

See what matches, what differs, and what’s present on only one side. Compare metadata, or enable SHA-256 to check file contents. Comparison is non-recursive and doesn’t sync or modify either folder.

![FLDR folder comparison showing matching, different and one-sided items](images/fldr-compare.png)

## Preview before you open

Press **Space** on a selected file to preview supported images, media, documents, code and archives. For photo and design work, FLDR also handles PSD thumbnails and previews and selected camera RAW formats, including CR2 and CR3 where supported.

![FLDR displaying a full-size photo preview over the file browser](images/fldr-preview.png)

<details>
<summary>More screenshots: main view, Details, Large Icons and appearance</summary>

### Main view
![FLDR’s main file-browser window](images/fldr-main.png)

### Details view
![Details view with alternating row colors](images/fldr-details.png)

### Large Icons
![Large Icons view with folder sizes beneath the icons](images/fldr-large-icons.png)

### Appearance
![FLDR appearance settings for themes and file-list styling](images/fldr-settings.png)

</details>

## Local-first and built for everyday folders

There’s no telemetry, commercial entitlement check, automatic updater or automatic cloud mounting. FLDR doesn’t require cloud sync or replacement of File Explorer. Native Windows file operations are available without another tool.

FLDR uses Windows Imaging Component (WIC) for optimized JPEG thumbnails and defers loading inactive restored tabs. It also reduces startup indexing, background work and unnecessary settings writes, with improvements to directory listings, folder-size calculations and recycling eligible files.

<details>
<summary>Development benchmark context</summary>

| Development workload | Before | After |
| --- | ---: | ---: |
| 24 MP JPEG thumbnail | 240 ms | 42 ms |
| EXIF portrait JPEG thumbnail | 342 ms | 43 ms |
| Screenshot thumbnail | 56 ms | 9 ms |
| Directory listing, 20,000 entries | 107 ms | 100 ms |

The project also tested a 20,000-file Fast Recycle run and verified the restored files by hash. These are specific development tests, not guarantees for other hardware, storage, folder contents or file types.

</details>

## Keyboard shortcuts

Change shortcuts in Settings.

| Shortcut | Action |
| --- | --- |
| `Space` | Preview the selected file |
| `Ctrl+Shift+P` | Open the command palette |
| `Ctrl+K` | Jump to a folder |
| `Ctrl+T` / `Ctrl+W` | Open / close a tab |
| `Ctrl+Shift+T` | Reopen a closed tab |
| `Ctrl+Tab` | Switch tabs |
| `Ctrl+1` through `Ctrl+9` | Switch to a numbered tab |
| `Ctrl+Shift+S` | Split horizontally |
| `Ctrl+Alt+S` | Split vertically |

## Source, license and credits

FLDR is an independent project based on [Atlas](https://github.com/neondeex/atlas-filemanager), written in Rust and distributed under the **GNU Affero General Public License v3.0 or later**. It is not an official Atlas release.

- The original project is credited to the Atlas contributors.
- Earlier modifications are credited to **LW** as documented in [NOTICE](NOTICE).
- FLDR modifications and branding are credited to **digART**.
- Third-party fonts, icons, libraries and bundled utilities retain their respective licenses. See [NOTICE](NOTICE), [LICENSE](LICENSE) and [third-party legal notices](legal).

[Architecture](ARCHITECTURE.md) · [Security](SECURITY.md) · [Report an issue](https://github.com/digart11/FLDR/issues)
