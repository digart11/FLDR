//! Windows-only integration binary with a private data directory and no other tests.
//! Reuse shipped packages. No extension code or download is executed.
#![cfg(all(windows, target_arch = "x86_64"))]

use fldr_core::ext::{self, install, registry, Registry};
use std::{collections::HashMap, fs, io::Write};

#[test]
fn installed_refresh_preserves_local_packages_and_optional_engines() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    std::env::set_var("FLDR_BENCHMARK_DIR", root.path());
    assert_eq!(ext::extensions_dir(), root.path().join("data/extensions"));
    install::ensure_bundled("conversion-opus", registry::CONVERSION_OPUS_MANIFEST)?;

    let folder = root.path().join("Local package");
    fs::create_dir(&folder)?;
    let manifest = format!("{}\n# local version\n", registry::MEDIA_THUMBS_MANIFEST);
    fs::write(folder.join("extension.toml"), &manifest)?;
    assert_eq!(install::install_folder(&folder)?, "media-thumbs");

    let package = root.path().join("local.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&package)?);
    zip.start_file("extension.toml", zip::write::SimpleFileOptions::default())?;
    write!(zip, "{}\n# local version\n", registry::ICON_MANAGER_MANIFEST)?;
    drop(zip.finish()?);
    assert_eq!(install::install_zip(&package)?, "icon-manager");

    let enabled = HashMap::from([("media-thumbs".to_string(), false)]);
    let registry = Registry::load(&enabled);
    assert!(registry.get("conversion-opus").unwrap().builtin);
    assert!(registry.install_request_for_tool("opusenc").is_some());
    assert!(registry.managed_tools().is_empty());
    assert!(!registry.get("media-thumbs").unwrap().builtin);
    assert!(!registry.is_enabled("media-thumbs"));
    assert!(!registry.get("icon-manager").unwrap().builtin);
    install::uninstall("icon-manager")?;
    let refreshed = Registry::load(&enabled);
    assert!(refreshed.get("icon-manager").is_none());
    assert_eq!(refreshed.extensions.len(), 2);
    assert!(!refreshed.is_enabled("media-thumbs"));
    assert_eq!(fs::read_to_string(folder.join("extension.toml"))?, manifest);
    Ok(())
}
