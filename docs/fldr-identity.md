# FLDR identity and compatibility

The launcher package is `fldr`. Its binary target remains `FLDR`. The eight other first-party packages and their directories use `fldr-`. Rust imports use underscores. External Cargo commands and path dependencies that name the former packages need the new names. The installed application, search executable and two extension binaries retain their filenames. The development publisher is `fldr-publisher`.

## Version

`[workspace.package].version` in the root Cargo manifest supplies the application, core, model and UI versions. The other tools keep their independent versions. The CLI, About information, crash reports and Windows resource compiler use the same version. `FLDR_RELEASE_VERSION` takes precedence over the legacy `ATLAS_RELEASE_VERSION` build override. FLDR 1.4.0 has Windows version 1.4.0.0 and no prerelease flag.

## Compatibility decisions

| Area | Reason for retaining older names |
| --- | --- |
| Settings and themes | Profiles still use FLDR directories. `ATLAS_CONFIG_DIR` stays ignored. Old theme names and `atlas-themes.json` identify existing presets and backups. |
| Diagnostics | Lab and performance switches accept their previous names when the corresponding `FLDR_` variable is absent. An explicit FLDR value wins, even when empty. |
| Temporary files | Cleanup follows the owned file or directory handle. A prefix alone never establishes ownership. A disconnected transfer can retain a staging directory for reconciliation. Internal archive drags recognize both staging roots for copy-only handling. |
| Windows integration | Legacy executable names, shortcut targets, Win+E backup keys and command values help identify registrations that FLDR can safely restore. The OLE marker `AtlasInternalSource` lets different versions recognize internal drags. |
| Services and helpers | Search service registration, pipe, mutex, socket, index formats and origin IDs remain interoperable. The MFT helper retains its existing switch, pipe and message format. |
| Stored data | Private-folder and mount names, vault format identifiers, cloud object encoding, package receipts and Store product IDs are persisted or shared contracts. |
| Provenance | Original copyrights, extension authors, historical records, upstream artwork and third-party references retain their names. The extension retirement check depends on `Atlas Team`. Some test fixtures contain literal Atlas data. Renderer texture atlases are unrelated to product identity. |
