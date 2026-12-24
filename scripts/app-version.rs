// Shared by the model and the launcher resource compiler. Cargo tracks
// option_env! changes, including overrides from older build environments.
pub const VERSION: &str = match option_env!("FLDR_RELEASE_VERSION") {
    Some(version) => version,
    None => match option_env!("ATLAS_RELEASE_VERSION") {
        Some(version) => version,
        None => env!("CARGO_PKG_VERSION"),
    },
};
