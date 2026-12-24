// Resolve WinFsp only on first mount so FLDR still starts without its driver.
#[path = "app-version.rs"]
mod app_version;

pub(crate) fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if std::env::var("CARGO_PKG_NAME").as_deref() == Ok("fldr") {
        embed_fldr_resources();
    }
    // The 1 MiB default main-thread stack overflows inside deep gpui layout
    // recursion (debug builds reliably, release builds on big trees). The
    // reservation is virtual; only touched pages are committed. This script is
    // shared with lib-only crates, where `-bins` link args are rejected.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("CARGO_PKG_NAME").as_deref() == Ok("fldr")
    {
        println!("cargo:rustc-link-arg-bins=/STACK:16777216");
        // Embed only the PDB's file name, not the build machine's path.
        println!("cargo:rustc-link-arg-bins=/PDBALTPATH:%_PDB%");
    }
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let dll = match arch.as_str() {
        "x86_64" => "winfsp-x64.dll",
        "aarch64" => "winfsp-a64.dll",
        "x86" => "winfsp-x86.dll",
        _ => return,
    };
    println!("cargo:rustc-link-lib=dylib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
}

// Only the launcher embeds application resources. This build script is also
// used by library/sidecar crates, which must keep their existing link behavior.
fn embed_fldr_resources() {
    use std::{env, path::PathBuf};
    for path in ["packaging/windows/fldr.rc", "FLDR-icon.ico"] {
        println!("cargo:rerun-if-changed={path}");
    }
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let dir = PathBuf::from(env::var_os("OUT_DIR").expect("build output directory"));
    let output = dir.join("fldr.res");
    let script = dir.join("fldr.rc");
    let version = app_version::VERSION;
    assert!(version.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
        "Invalid FLDR release version");
    let semver = version.trim_start_matches('v').split('+').next().unwrap();
    let (base, pre) = semver.split_once('-').unwrap_or((semver, ""));
    let parts: Vec<u16> = base.split('.').map(|v| v.parse().expect("version component")).collect();
    assert_eq!(parts.len(), 3, "Expected major.minor.patch");
    // Windows stores four 16-bit integers. Retain the full SemVer in both strings.
    let revision = pre.strip_prefix("rc").and_then(|s| s.trim_start_matches('.').parse::<u16>().ok()).unwrap_or(0);
    let numbers = format!("{},{},{},{}", parts[0], parts[1], parts[2], revision);
    let rc = std::fs::read_to_string(root.join("packaging/windows/fldr.rc")).unwrap()
        .replace("FLDR_VERSION_NUMBERS", &numbers)
        .replace("FLDR_VERSION_FLAGS", if pre.is_empty() { "0" } else { "VS_FF_PRERELEASE" })
        .replace("FLDR_VERSION_TEXT", version);
    std::fs::write(&script, rc).expect("write FLDR resource script");
    let status = resource_compiler()
        .current_dir(&root)
        .arg("/nologo")
        .arg("/fo")
        .arg(&output)
        .arg(&script)
        .status()
        .expect("Cannot start rc.exe. Install Windows SDK tools or set WindowsSdkDir");
    assert!(status.success(), "FLDR resource compilation failed");
    println!("cargo:rustc-link-arg-bin=FLDR={}", output.display());
}

// A developer shell has already chosen a matching compiler and INCLUDE.
// Ordinary PowerShell may have neither. Use the host tool (even for a
// cross-target build) and headers from the same installed SDK version.
fn resource_compiler() -> std::process::Command {
    use std::{env, path::PathBuf, process::Command};
    for var in ["WindowsSdkDir", "WindowsSDKVersion", "INCLUDE", "PATH"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let on_path = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .map(|p| p.join("rc.exe"))
        .find(|p| p.is_file());
    if let Some(rc) = &on_path {
        if env::var_os("INCLUDE").is_some_and(|v| !v.is_empty()) {
            return Command::new(rc);
        }
    }
    let mut roots = Vec::new();
    if let Some(dir) = env::var_os("WindowsSdkDir") {
        roots.push(PathBuf::from(dir));
    }
    for name in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(dir) = env::var_os(name) {
            roots.push(PathBuf::from(dir).join("Windows Kits/10"));
        }
    }
    let host = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let requested = env::var("WindowsSDKVersion").unwrap_or_default();
    for root in roots.into_iter().filter(|p| p.is_absolute()) {
        let Ok(bin) = std::fs::read_dir(root.join("bin")) else { continue };
        let mut versions: Vec<_> = bin.flatten().filter_map(|item| {
            let name = item.file_name().into_string().ok()?;
            let numbers = name.split('.').map(str::parse::<u32>).collect::<Result<Vec<_>, _>>().ok()?;
            let preferred = name == requested.trim_end_matches(['/', '\\']);
            Some((preferred, numbers, name))
        }).collect();
        versions.sort_unstable();
        for (_, _, version) in versions.into_iter().rev() {
            let rc = root.join("bin").join(&version).join(host).join("rc.exe");
            let headers = root.join("Include").join(version);
            if rc.is_file() && headers.join("um/winver.h").is_file()
                && headers.join("shared/winapifamily.h").is_file()
            {
                let mut command = Command::new(rc);
                command.arg("/i").arg(headers.join("um")).arg("/i").arg(headers.join("shared"));
                return command;
            }
        }
    }
    Command::new(on_path.unwrap_or_else(|| PathBuf::from("rc.exe")))
}
