# FLDR Packaging

FLDR is distributed as a standalone Windows x64 application.

## Build

Requirements:
- Rust 1.97.1
- Microsoft C++ Build Tools
- Windows SDK

From a configured developer PowerShell:

    $env:CFLAGS = '/DNDEBUG'
    cargo +1.97.1 build --release --locked -p fldr --bin FLDR

For distribution use a clean checkout, the default features and no release version overrides. Build outside synced storage. Set RUSTFLAGS with --remap-path-prefix entries for your source root, toolchain, dependency cache, home and output directories. Use the Windows x64 MSVC host. The C release flag removes assertion paths from compiled native dependencies. The portable build seeds the runtime-tools manifest from the executable. No source directory is required at runtime.

Before rebuilding, regenerate the licensing evidence with the pinned dependencies if it changed. The program embeds legal/THIRD-PARTY-NOTICES.txt. Run python scripts/check-legal.py and python scripts/test-third-party-notices.py. For the ZIP, place FLDR.exe alongside LICENSE, NOTICE, legal/, the source availability note from docs/, startup instructions and the executable digest. Supply a matching source ZIP with vendored code and license evidence. Build identity includes Git state and build time, so a fresh compilation can have a different binary hash.

The executable is FLDR.exe in the configured Cargo release directory.

## Confirm the edition

Use a clean extraction of this release on the Windows x64 MSVC host. The following example uses an existing Rust installation and a nonsynchronized local build root. Set CARGO_HOME and RUSTUP_HOME to their actual locations if different from the user defaults.

~~~powershell
$env:CARGO_TARGET_DIR = Join-Path $env:TEMP 'fldr-release-target'
$env:CFLAGS = '/DNDEBUG'
$cache = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$HOME\.cargo" }
$tool = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { "$HOME\.rustup" }
$env:CARGO_ENCODED_RUSTFLAGS = @("--remap-path-prefix=$HOME=/home","--remap-path-prefix=$cache=/cargo","--remap-path-prefix=$tool=/rustup","--remap-path-prefix=$PWD=/fldr","--remap-path-prefix=$env:CARGO_TARGET_DIR=/target") -join [char]31
cargo +1.97.1 fetch --locked
python scripts/generate-third-party.py --verify-release
cargo +1.97.1 build --release --locked -p fldr --bin FLDR
& "$env:CARGO_TARGET_DIR\release\FLDR.exe" --version
~~~

Confirm the diagnostic edition says Public / Windows Imaging Component. Check the embedded license text and inspect both ASCII and UTF-16 paths before packaging. Build identity includes time and source state. These steps reproduce the configuration, without promising identical timestamps or binary hashes.

## Windows photo support

This public package uses the Windows Imaging Component HEIF decoder. No codec is downloaded or installed. Test supported HEIC and HEIF stills with the Windows HEIF and HEVC extensions installed, and verify the guidance on a separate machine without the codec. JPEG, PNG and WebP output uses the full image. WIC may expose only some frames or metadata. Do not use still export as a backup for sequences, depth data or HDR originals.

## Distribution

- Portable ZIP distribution.
- No installer or Microsoft Store package.
- No automatic file associations.
- Optional Win+E integration through application settings. The shared Explorer command can also affect pinned Explorer taskbar icons.
- No external copy manager required.

Publish the tested executable with applicable license notices,
matching corresponding source and SHA-256 checksums.

Official releases:
https://github.com/digart11/FLDR/releases

Source:
https://github.com/digart11/FLDR

## Windows runtime

The Windows x64 executable requires the Microsoft Visual C++ x64 runtime
when it imports `VCRUNTIME140.dll`. WinFsp is delay-loaded for features that
use it, such as mounted views. Check the final executable's imports and smoke
test on a clean Windows machine before packaging.

## Windows resources

The Windows build uses packaging/windows/fldr.rc and FLDR-icon.ico.
These are required build inputs despite the historical resource filename.

See LICENSE, NOTICE and legal/ for licensing information.
