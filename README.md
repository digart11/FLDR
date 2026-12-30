<p align="center"><img src="FLDR-logo.png" width="66" alt="FLDR"></p>
<h1 align="center">FLDR</h1>
<p align="center"><strong>Windows file manager · 1.6.0 · x64</strong><br>Find files by name or path, see folder sizes sooner and keep a search index across restarts.</p>
<p align="center"><a href="https://github.com/digart11/FLDR/releases/tag/v1.6.0"><strong>Download for Windows</strong></a> · <a href="#installation">Install</a> · <a href="SHOWCASE.md">Gallery</a> · <a href="CHANGELOG.md">Changelog</a> · <a href="LICENSE">AGPL-3.0-or-later</a></p>

<a href="images/guide/workspace.png"><img src="images/guide/workspace.png" alt="Northline in Details view with a guide to tabs, navigation, toolbar, sidebar, filters and folder tools"></a>

## Quick Search

Open **Go To** with <kbd>Ctrl</kbd> + <kbd>K</kbd> and type a file name, folder name or part of a path. Switch search scope with <kbd>Ctrl</kbd> + <kbd>Space</kbd>. Press <kbd>Ctrl</kbd> + <kbd>R</kbd> to show the selected result in its folder.

**Persistent indexing is optional.** In **Settings → Performance**, choose **Index current folder** or **Index current drive**. FLDR saves your index between sessions and updates affected folders as files change. [Search scopes and limits](docs/guide.md#quick-search-and-indexing)

### Faster folder sizes

**Details** shows available totals together for the folders in view. FLDR reuses earlier calculations and updates affected branches when files change. First visits to large folders can still take time.

Use **Calculate Folder Size** on demand or enable automatic totals by storage type. Neither requires a saved search index. Hover over a size to check whether the total is partial or awaiting an update.

<a href="images/guide/totals.png"><img src="images/guide/totals.png" alt="Details shows Camera originals at 18.7 GB, Brand kit at 488 MB and folder and file counts."></a>

### Less background work

Automatic folder calculations pause when you minimize FLDR. **Eco Mode** limits background work and releases unused image and listing memory. Saved indexes skip unnecessary writes to unchanged records.

## Two folders, one workspace

Split the window to browse independently on each side. Turn on **Compare folders** to see which files match, differ or appear on only one side.

<a href="images/guide/compare.png"><img src="images/guide/compare.png" alt="Print proofs and Delivery compared side by side. Edition 01 matches, Edition 02 differs and Project brief appears only on the left."></a>

## From selection to delivery

**File Dock** holds selections from different folders while you browse. Copy or move the collection when you reach its destination.

<a href="images/guide/collection.png"><img src="images/guide/collection.png" alt="File Dock with three Northline prints and controls for copying or moving the collection"></a>

Press <kbd>Space</kbd> for **Quick View**, then use the arrow keys to browse. Preview images, text, PDFs and supported audio and video.

<a href="images/guide/preview.png"><img src="images/guide/preview.png" alt="Afterglow in Quick View with zoom and navigation controls"></a>

**Convert files** exports supported still images to JPEG, PNG or lossless WebP. Set a maximum size and choose where to save the result.

<a href="images/guide/export.png"><img src="images/guide/export.png" alt="Convert files with a Northline HEIC print selected for JPEG export"></a>

## Bring photos in from your phone

Unlock your Android phone and choose **File transfer** over USB. Open it under **This PC**. Navigate folders from the keyboard in Details or Grid, press <kbd>Space</kbd> to preview a photo and use the arrow keys to step through pictures. FLDR gives the current preview priority over thumbnails.

Copy selected photos to a local folder. Check the copies before deleting anything on the device. [Phone transfers and limits](docs/guide.md#portable-devices)

## Appearance

Choose a theme, adjust glass opacity and scale the interface independently of file text. New profiles start with Evergreen Bloom Glass.

<a href="images/guide/appearance.png"><img src="images/guide/appearance.png" alt="Appearance settings with Evergreen Bloom Glass, Windows icons and Segoe UI selected"></a>

## More tools

- **Organize** with tabs, saved profiles, tags, content search and batch rename.
- **Connect** to FTP, FTPS and SFTP servers or open SMB shares through Windows.
- **Browse large folders** in Flat View. Start with a preview, follow the scan count or cancel to return to the folder.

## Installation

Download the Windows x64 ZIP, verify its checksum and extract the whole folder. Run **FLDR.exe**. Settings stay in your Windows profile.

[Setup, upgrades and format limits](docs/guide.md) · [Build instructions](packaging/README.md) · [Notices](NOTICE) · [Third-party licenses](legal/THIRD-PARTY-NOTICES.txt) · [Source availability](docs/fileop-source-availability.txt)

Based on [Atlas](https://github.com/neondeex/atlas-filemanager) by the Atlas contributors. FLDR modifications © 2026 LW. [AGPL-3.0-or-later](LICENSE). Fonts, artwork and UnRAR retain their own terms.
