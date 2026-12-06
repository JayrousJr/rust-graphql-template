use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

pub const FALLBACK_LOCALE: &str = "en";

/// Translations loaded from `<dir>/<locale>/<namespace>.json`, the same layout
/// the NestJS template uses, so keys look like `errors.NOT_FOUND`.
#[derive(Debug, Clone)]
pub struct I18n {
    locales: BTreeMap<String, Value>,
}

#[derive(Debug, thiserror::Error)]
pub enum I18nError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: String,
        source: serde_json::Error,
    },
    #[error("no translations for the fallback locale {FALLBACK_LOCALE:?} in {0}")]
    MissingFallback(String),
}

impl I18n {
    pub fn load(dir: impl AsRef<Path>) -> Result<Self, I18nError> {
        let dir = dir.as_ref();
        let mut locales = BTreeMap::new();

        for locale_dir in read_dir(dir)? {
            if !locale_dir.is_dir() {
                continue;
            }
            let Some(locale) = locale_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            let mut namespaces = serde_json::Map::new();
            for file in read_dir(&locale_dir)? {
                if file.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let Some(namespace) = file.file_stem().and_then(|n| n.to_str()) else {
                    continue;
                };
                let path = file.display().to_string();
                let raw = std::fs::read_to_string(&file).map_err(|source| I18nError::Io {
                    path: path.clone(),
                    source,
                })?;
                let value = serde_json::from_str(&raw)
                    .map_err(|source| I18nError::Json { path, source })?;
                namespaces.insert(namespace.to_owned(), value);
            }
            locales.insert(locale.to_owned(), Value::Object(namespaces));
        }

        if !locales.contains_key(FALLBACK_LOCALE) {
            return Err(I18nError::MissingFallback(dir.display().to_string()));
        }
        Ok(Self { locales })
    }

    /// Picks the response language the way the NestJS template does: the
    /// `x-lang` header, then `Accept-Language` by preference, then English.
    pub fn negotiate(&self, x_lang: Option<&str>, accept_language: Option<&str>) -> String {
        let explicit = x_lang.into_iter().map(|l| (l, 1.0));
        let accepted = accept_language
            .map(parse_accept_language)
            .unwrap_or_default();

        explicit
            .chain(accepted)
            .find_map(|(tag, _)| self.match_locale(tag))
            .unwrap_or(FALLBACK_LOCALE)
            .to_owned()
    }

    fn match_locale(&self, tag: &str) -> Option<&str> {
        let tag = tag.trim().to_ascii_lowercase();
        let primary = tag.split(['-', '_']).next()?;
        [tag.as_str(), primary]
            .into_iter()
            .find_map(|candidate| self.locales.get_key_value(candidate))
            .map(|(locale, _)| locale.as_str())
    }

    /// True when `locale`, or its language part, has translations.
    pub fn supports(&self, locale: &str) -> bool {
        self.match_locale(locale).is_some()
    }

    pub fn supported_locales(&self) -> Vec<String> {
        self.locales.keys().cloned().collect()
    }

    /// Looks `key` up in `locale`, then in the fallback locale. Unknown keys come
    /// back unchanged, which is what nestjs-i18n does too.
    pub fn translate(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> String {
        let message = [locale, FALLBACK_LOCALE]
            .iter()
            .find_map(|l| self.lookup(l, key))
            .unwrap_or(key);

        args.iter().fold(message.to_owned(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        })
    }

    fn lookup(&self, locale: &str, key: &str) -> Option<&str> {
        key.split('.')
            .try_fold(self.locales.get(locale)?, |node, part| node.get(part))?
            .as_str()
    }
}

/// `sw-TZ, en;q=0.8, *;q=0.1` → tags ordered by weight, highest first.
fn parse_accept_language(header: &str) -> Vec<(&str, f32)> {
    let mut tags: Vec<(&str, f32)> = header
        .split(',')
        .filter_map(|part| {
            let mut pieces = part.split(';');
            let tag = pieces.next()?.trim();
            let weight = pieces
                .find_map(|p| p.trim().strip_prefix("q="))
                .map_or(Some(1.0), |q| q.trim().parse().ok())?;
            (!tag.is_empty() && tag != "*" && weight > 0.0).then_some((tag, weight))
        })
        .collect();
    tags.sort_by(|a, b| b.1.total_cmp(&a.1));
    tags
}

fn read_dir(dir: &Path) -> Result<Vec<std::path::PathBuf>, I18nError> {
    let io_error = |source| I18nError::Io {
        path: dir.display().to_string(),
        source,
    };
    let mut paths = std::fs::read_dir(dir)
        .map_err(io_error)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_error)?;
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i18n() -> I18n {
        I18n::load(concat!(env!("CARGO_MANIFEST_DIR"), "/locales")).unwrap()
    }

    #[test]
    fn lists_every_locale_folder() {
        assert_eq!(i18n().supported_locales(), ["en", "sw"]);
    }

    #[test]
    fn translates_into_the_requested_locale() {
        let i18n = i18n();
        let en = i18n.translate("en", "errors.NOT_FOUND", &[]);
        let sw = i18n.translate("sw", "errors.NOT_FOUND", &[]);

        assert_eq!(en, "The requested resource was not found.");
        assert_ne!(sw, en);
        assert_ne!(sw, "errors.NOT_FOUND");
    }

    #[test]
    fn falls_back_to_english_for_unknown_locales() {
        assert_eq!(
            i18n().translate("fr", "errors.NOT_FOUND", &[]),
            "The requested resource was not found."
        );
    }

    #[test]
    fn returns_unknown_keys_unchanged() {
        assert_eq!(
            i18n().translate("en", "errors.no_such_key", &[]),
            "errors.no_such_key"
        );
        assert_eq!(i18n().translate("en", "errors", &[]), "errors");
    }

    #[test]
    fn fills_in_placeholders() {
        let text = i18n().translate("en", "validation.isString", &[("property", "email")]);
        assert!(text.contains("email"), "{text}");
        assert!(!text.contains("{property}"), "{text}");
    }

    #[test]
    fn negotiates_the_response_language() {
        let i18n = i18n();
        assert_eq!(i18n.negotiate(None, None), "en");
        assert_eq!(i18n.negotiate(Some("sw"), Some("en")), "sw");
        assert_eq!(i18n.negotiate(Some("fr"), Some("sw-TZ")), "sw");
        assert_eq!(i18n.negotiate(None, Some("fr, en;q=0.5, sw;q=0.9")), "sw");
        assert_eq!(i18n.negotiate(None, Some("SW_tz")), "sw");
        assert_eq!(i18n.negotiate(None, Some("sw;q=0, de")), "en");
        assert_eq!(i18n.negotiate(None, Some("sw;q=abc")), "en");
    }

    #[test]
    fn requires_the_fallback_locale() {
        let empty = std::env::temp_dir().join(format!("i18n-empty-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&empty).unwrap();

        let result = I18n::load(&empty);
        std::fs::remove_dir_all(&empty).unwrap();

        assert!(matches!(result, Err(I18nError::MissingFallback(_))));
    }
}
