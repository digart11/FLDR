#[path = "../../scripts/winfsp-build.rs"]
mod platform;

use std::fmt::Write as _;

fn main() {
    platform::main();
    println!("cargo:rerun-if-changed=locales");
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
    // Keep the same flattening, escaping and locale handling as rust-i18n.
    let locales = rust_i18n_support::load_locales(&source.to_string_lossy(), |_| false);
    assert!(
        locales.get("en").is_some_and(|entries| !entries.is_empty()),
        "missing English translations"
    );
    let mut code = String::from("&[\n");
    for (name, entries) in locales {
        if entries.is_empty() {
            continue;
        }
        writeln!(code, "({name:?}, &[").unwrap();
        for (key, value) in entries {
            writeln!(code, "({key:?}, {value:?}),").unwrap();
        }
        code.push_str("]),\n");
    }
    code.push_str("]\n");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("translations.rs"), code).expect("write FLDR translation tables");
}
