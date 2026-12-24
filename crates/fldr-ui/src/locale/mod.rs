//! Translation strings live in the executable. Build a lookup table only for
//! languages actually used. All rendering threads share the same read-only data.
use rust_i18n::Backend;
use std::collections::HashMap;
use std::sync::OnceLock;

type Entries = &'static [(&'static str, &'static str)];
static TABLES: &[(&str, Entries)] = include!(concat!(env!("OUT_DIR"), "/translations.rs"));

struct Language {
    entries: Entries,
    index: OnceLock<HashMap<&'static str, &'static str>>,
}

pub(super) struct Catalog(HashMap<&'static str, Language>);

impl Catalog {
    pub(super) fn new() -> Self {
        Self(
            TABLES
                .iter()
                .map(|&(name, entries)| {
                    (
                        name,
                        Language {
                            entries,
                            index: OnceLock::new(),
                        },
                    )
                })
                .collect(),
        )
    }
}

impl Backend for Catalog {
    fn available_locales(&self) -> Vec<&str> {
        // load_locales returns a BTreeMap, matching SimpleBackend's sorted list.
        TABLES.iter().map(|&(name, _)| name).collect()
    }

    fn translate(&self, locale: &str, key: &str) -> Option<&str> {
        let language = self.0.get(locale)?;
        let index = language
            .index
            .get_or_init(|| language.entries.iter().copied().collect());
        index.get(key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_and_extension_labels_are_localized() {
        let catalog = Catalog::new();
        for lang in catalog
            .available_locales()
            .into_iter()
            .filter(|l| *l != "reference_keys")
        {
            let value = |key| {
                catalog
                    .translate(lang, key)
                    .unwrap_or_else(|| panic!("missing {lang}.{key}"))
            };
            assert!(value("ctx_edit_in").contains("%{app}"), "{lang}");
            assert!(
                !value("ext_marketplace_disabled").trim().is_empty(),
                "{lang}"
            );
            assert_ne!(
                value("ext_builtin_badge"),
                value("ext_local_badge"),
                "{lang}"
            );
        }
    }

    #[test]
    fn catalog_allocates_only_queried_languages() {
        let catalog = Catalog::new();
        assert!(catalog.0.values().all(|lang| lang.index.get().is_none()));
        assert_eq!(catalog.translate("unknown", "app_name"), None);
        assert_eq!(catalog.translate("en", "app_name"), Some("FLDR"));
        assert_eq!(
            catalog
                .0
                .values()
                .filter(|lang| lang.index.get().is_some())
                .count(),
            1
        );
        assert_eq!(rust_i18n::t!("app_name", locale = "unknown"), "FLDR");
    }

    #[test]
    fn catalog_matches_the_previous_backend_for_every_entry() {
        let catalog = Catalog::new();
        let mut original = rust_i18n::SimpleBackend::new();
        for &(locale, entries) in TABLES {
            original.add_translations(locale, &entries.iter().copied().collect());
        }
        assert_eq!(catalog.available_locales(), original.available_locales());
        for &(locale, entries) in TABLES {
            for &(key, _) in entries {
                assert_eq!(
                    catalog.translate(locale, key),
                    original.translate(locale, key),
                    "{locale}.{key}"
                );
            }
        }
    }
}
