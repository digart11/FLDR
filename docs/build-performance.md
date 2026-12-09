# Build profiles

Use the stable Rust toolchain pinned in `rust-toolchain.toml`.

| Command | Use |
| --- | --- |
| `cargo devfast` | Fast edit/run loop without default features. |
| `cargo devfull` | Development build with the default features. |
| `cargo rel` | Optimized release build of FLDR. |

The development commands share `target/debug`. See [FLDR Packaging](../packaging/README.md) for Windows requirements, release files and matching source.
