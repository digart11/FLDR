# FLDR 1.4.0 for Windows x64

## Install and upgrade

Download FLDR-1.4.0-Windows-x64.zip and SHA256SUMS.txt from the [same release](https://github.com/digart11/FLDR/releases/tag/v1.4.0). In PowerShell, run `Get-FileHash .\FLDR-1.4.0-Windows-x64.zip -Algorithm SHA256` and compare the entire hash with the ZIP entry before extracting.

Finish transfers and close FLDR before replacing an earlier copy. Extract the complete package to a permanent folder and open FLDR.exe. Existing preferences are retained. Reset Settings restores the new defaults and replaces custom settings.

If Windows reports a missing VCRUNTIME140.dll, install the Microsoft Visual C++ x64 runtime. Optional mounted views may require WinFsp. Win+E and folder registration are optional. Repair registration in Settings after moving a registered copy. Requests explicitly targeting Explorer can still open Explorer.

Check [Releases](https://github.com/digart11/FLDR/releases) manually. Version 1.4.0 does not poll for updates.

## Work across folders

Open the command palette with Ctrl+Shift+P and choose **Split Horizontal**. Navigate each pane to a folder and select **Compare folders**. Matching metadata determines Same by default. Right-click the comparison button to toggle SHA-256 content checks. An unbadged item is unverified.

Use **Calculate Folder Size** (Ctrl+Alt+3) for an on-demand calculation. Settings lets you choose automatic calculations separately for SSDs, hard disks and network locations. The header's immediate file total can differ from recursive folder sizes.

## Previews and conversion

Media playback depends on installed codecs. Supported RAW files can use embedded JPEG previews. Photoshop previews use an available composite.

For HEIC and HEIF stills, FLDR uses Windows Imaging Component. Check HEIF Image Extensions and HEVC Video Extensions in Microsoft Store if decoding fails. FLDR does not install codecs.

Conversion uses the primary still, with a 128 MiB input limit and an 80-megapixel decode limit. Output is SDR with an sRGB profile. Selected readable EXIF camera, lens, exposure and capture fields can carry over. GPS fields are omitted.
