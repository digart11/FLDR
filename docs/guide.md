# FLDR 1.6.0 for Windows x64

## Install and upgrade

Download FLDR-1.6.0-Windows-x64.zip and SHA256SUMS.txt from the [same release](https://github.com/digart11/FLDR/releases/tag/v1.6.0). In PowerShell, run `Get-FileHash .\FLDR-1.6.0-Windows-x64.zip -Algorithm SHA256` and compare the entire hash with the ZIP entry before extracting.

Finish transfers and close FLDR before replacing an earlier copy. Extract the complete package to a permanent folder and open FLDR.exe. Existing preferences are retained. Reset Settings restores the new defaults and replaces custom settings.

If Windows reports a missing VCRUNTIME140.dll, install the Microsoft Visual C++ x64 runtime. Optional mounted views may require WinFsp. Win+E and folder registration are optional. Repair registration in Settings after moving a registered copy. Requests explicitly targeting Explorer can still open Explorer.

Check [Releases](https://github.com/digart11/FLDR/releases) manually. Version 1.6.0 does not poll for updates.

## Quick Search and indexing

Press Ctrl+K for **Go To** and type a name or path. Ctrl+Space switches between **Here** and a broader **Quick** or **Indexed** search. Press Ctrl+R to open the selected result's folder and highlight the match. For text inside files, use content search.

Without a saved index, suggestions are limited. **Here** searches up to six levels and 50,000 entries. Quick suggestions can use up to 10,000 nearby files. **Search all drives in Go To** is a separate temporary option.

To keep an index between sessions, open a local folder and choose **Settings → Performance → Index current folder** or **Index current drive**. Allow time for the first scan. Use **Pause index updates**, **Refresh search index** or **Clear search index** to manage saved results. A root can include up to 500,000 directories counting itself. If coverage is incomplete, check access and refresh the index or choose a smaller folder.

After a restart FLDR checks for changes in the locations you use. Windows can supply change records on supported NTFS volumes. Other locations may need a fresh scan. Automatic folder sizes and persistent indexing are independent.

## Work across folders

Open the command palette with Ctrl+Shift+P and choose **Split Horizontal**. Navigate each pane to a folder and select **Compare folders**. Matching metadata determines Same by default. Right-click the comparison button to toggle SHA-256 content checks. An unbadged item is unverified.

Use **Calculate Folder Size** (Ctrl+Alt+F3) for an on-demand calculation. Settings lets you choose automatic calculations separately for SSDs, hard disks and network locations. The header's immediate file total can differ from recursive folder sizes.

Details reuses available totals for visible folders. Hover over a size to check freshness and coverage. Restricted folders, recursive links and unavailable cloud content can prevent a complete total. A blank value can mean there is no usable total yet.

Minimizing FLDR pauses automatic folder calculations. **Eco Mode** also limits background work and trims inactive caches. New tabs open **This PC** with Ctrl+T or the plus button.

## Previews and conversion

Media playback depends on installed codecs. Supported RAW files can use embedded JPEG previews. Photoshop previews use an available composite.

For HEIC and HEIF stills, FLDR uses Windows Imaging Component. Check HEIF Image Extensions and HEVC Video Extensions in Microsoft Store if decoding fails. FLDR does not install codecs.

Conversion uses the primary still, with a 128 MiB input limit and an 80-megapixel decode limit. Output is SDR with an sRGB profile. Selected readable EXIF camera, lens, exposure and capture fields can carry over. GPS fields are omitted.

## Portable devices

Connect a compatible Android device by USB, unlock it and choose **File transfer**. Open **This PC**, select the device and open its storage. Refresh if the phone was still connecting. Use the breadcrumbs or Back to return to a folder. Portable tabs return to This PC after a restart.

In Details or Grid, use the arrow keys to select an item, Enter to open it and Backspace to go up. Press Space for Quick View. Use the arrow keys to move between supported photos. F5 refreshes the listing.

Drag from empty space to select a rectangle. Hold Ctrl or Shift to add to the selection. Escape restores the selection you started with. Dragging a file starts a copy. Grid requests thumbnails as needed. Quick View supports compatible files up to 128 MiB.

Open a local folder in a second pane. Drag files or folders between panes in the same window, or use Copy and Paste. Keep the upload tab open. FLDR keeps the original and avoids overwriting a destination. Uploads are read back for comparison. Downloads are checked against the reported length when available. Use local storage between phones or before copying to a network share.

Windows may show a progress dialog for longer copies. An animated bar can mean that FLDR is checking the result or the total is unknown. You can also cancel from the pane. After cancellation or disconnection, refresh and check both locations before retrying. Completed files may remain.

**Device deletion is permanent.** Check the selection count before clicking Delete permanently. Escape or Cancel dismisses the prompt. You can delete selected files or one empty folder. Stop remaining cannot undo a submitted group. Check any reported failures and refresh before a new attempt.

## Windows transfers

Compatible Copy Manager installations can handle eligible filesystem transfers. Windows handles local moves that include a folder crossing drives. When dragging to Explorer, hold Ctrl to copy or Shift to move. The destination decides which actions it accepts. Phone copies use Windows Portable Devices directly.
