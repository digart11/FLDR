# Show a downloaded file in FLDR

## Native Show in Folder

When this copy of FLDR owns both Windows folder and drive associations,
choose **Show in Folder** on a completed Firefox download. No browser
extension, shortcut, background service or additional registration step is
needed. The Win+E setting is independent. Keep the browser and FLDR at the
same privilege level. Testing a different copy of FLDR requires that copy
to own the associations.

[Firefox on Windows](https://github.com/mozilla-firefox/firefox/blob/main/xpcom/io/nsLocalFileWin.cpp)
passes a folder and item to
[SHOpenFolderAndSelectItems](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shopenfolderandselectitems).
The Shell can use an existing Explorer window. When it instead starts FLDR’s
folder verb, the command line contains only the directory. The Shell can then
look up a view of that directory and send the selected item separately.

FLDR temporarily advertises that one local folder to the Shell. It resolves
an immediate child against the registered folder. An early selection uses
the usual exact-file route. A late selection can arrive while the folder
is already opening. FLDR continues to use its existing tab, profile and
single-instance handling. The temporary view closes shortly after selection
or after five seconds of inactivity. It never guesses the latest file.

### Limits

- Windows may choose an existing Explorer view or use another launch route.
  Delivery through a third-party view is a compatibility behavior and is
  not guaranteed by the Shell API. If no item arrives, FLDR opens the folder.
- The adapter handles local filesystem folders. Network paths, inactive or
  partially replaced associations and private mounts do not use it. A request
  for multiple items reveals the first. A new independent request can replace it.
- Firefox’s current Windows implementation declines file paths longer than
  MAX_PATH before it calls the Shell. Direct FLDR selection supports longer
  paths. Normal access and hidden-item restrictions still apply.
- With FLDR folder integration disabled there is no temporary registration.

## Optional fallback

Drag one completed, available download from the Firefox Downloads panel onto
**Show in FLDR**. The shortcut asks FLDR to open the parent and select that
file. Drop on the shortcut itself. Dropping on a folder can move or copy the
download. Keep Windows and Firefox at the same privilege level.

## Create the optional shortcut

Open PowerShell in the extracted portable folder and run
`.\FLDR.exe --create-reveal-shortcut`. This creates **Show in FLDR.lnk**
next to FLDR.exe and refuses to overwrite an existing link. Recreate the
shortcut after moving FLDR.

You can also choose New > Shortcut in Windows. Enter the full location of
your FLDR executable in quotes and append a space and `--select`, for example
`"C:\Apps\FLDR\FLDR.exe" --select`. Name it **Show in FLDR**.

Keep a copy in a convenient location. You can also copy it to the folder
opened by `shell:sendto` in Windows Run. Then in Explorer, right-click a
single selected file and choose Show more options > Send to > Show in FLDR.
Deleting the shortcut removes this option. No background service or registry
entry is needed.

## Calling FLDR from other applications

Pass the absolute file path as one argument after `--select`. FLDR also
understands Explorer-style `/select,"C:\Downloads\Zażółć, 1.css"`. A compatible
caller can use this command whether FLDR is open or closed. Prefer the direct
command for long paths, as browsers and Shell shortcuts can have their own
length limits. The destination must be accessible and visible under the
current filesystem and hidden-item settings.

## Implementation references

The FLDR adapter was independently implemented using the Windows interfaces.
The compatibility approach was informed by
[Arke](https://github.com/Koimsurai/Arke/blob/main/crates/platform/src/windows/openinfolder.rs)
(AGPL-3.0), [Glint](https://github.com/shadijhade/glint/blob/master/crates/glint-win/src/shell_windows.rs)
and its [integration notes](https://github.com/shadijhade/glint/blob/master/docs/explorer-integration.md)
(MIT), and the Files Community [launcher](https://github.com/files-community/Files/blob/main/src/Files.App.Launcher/FilesLauncher.cpp)
and [folder adapter](https://github.com/files-community/Files/blob/main/src/Files.App.Launcher/OpenInFolder.cpp)
(MIT). The registration lifecycle uses
[RegisterPending](https://learn.microsoft.com/en-us/windows/win32/api/exdisp/nf-exdisp-ishellwindows-registerpending),
[Register](https://learn.microsoft.com/en-us/windows/win32/api/exdisp/nf-exdisp-ishellwindows-register),
[OnNavigate](https://learn.microsoft.com/en-us/windows/win32/api/exdisp/nf-exdisp-ishellwindows-onnavigate),
[SelectItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ishellview-selectitem)
and [Revoke](https://learn.microsoft.com/en-us/windows/win32/api/exdisp/nf-exdisp-ishellwindows-revoke).
