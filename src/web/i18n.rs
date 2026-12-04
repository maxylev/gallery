//! Message catalogs, plural rules, number formatting and language negotiation.
//!
//! Catalogs are TOML files embedded from `locales/`. A message is a string, or a
//! table of CLDR plural categories (`zero`, `one`, `two`, `few`, `many`, `other`).
//! Placeholders are written `{name}`. A theme can override or add messages with
//! `theme_dir/locales/<lang>.toml`; missing messages fall back to the default
//! language, then to English.

use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context, Result, bail};

use crate::config::LANGUAGES;

const CATALOGS: [(&str, &str); 7] = [
    ("en", include_str!("locales/en.toml")),
    ("es", include_str!("locales/es.toml")),
    ("hi", include_str!("locales/hi.toml")),
    ("ar", include_str!("locales/ar.toml")),
    ("ja", include_str!("locales/ja.toml")),
    ("ko", include_str!("locales/ko.toml")),
    ("ru", include_str!("locales/ru.toml")),
];

const CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// A message: plain text or plural forms by CLDR category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Plural(HashMap<String, String>),
}

impl Message {
    /// Every form of the message.
    pub fn forms(&self) -> Vec<&str> {
        match self {
            Self::Text(text) => vec![text],
            Self::Plural(forms) => forms.values().map(String::as_str).collect(),
        }
    }
}

/// The messages of one language.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub messages: HashMap<String, Message>,
}

/// The plural categories a language uses; `other` is always among them.
pub fn categories(lang: &str) -> &'static [&'static str] {
    match lang {
        "ar" => &["zero", "one", "two", "few", "many", "other"],
        "ru" => &["one", "few", "many", "other"],
        "ja" | "ko" => &["other"],
        _ => &["one", "other"],
    }
}

/// The CLDR plural category of the whole number `n` in `lang`.
pub fn plural_category(lang: &str, n: u64) -> &'static str {
    match lang {
        "ja" | "ko" => "other",
        "hi" => {
            if n <= 1 {
                "one"
            } else {
                "other"
            }
        }
        "es" => {
            if n == 1 {
                "one"
            } else if n != 0 && n.is_multiple_of(1_000_000) {
                "many"
            } else {
                "other"
            }
        }
        "ar" => match n {
            0 => "zero",
            1 => "one",
            2 => "two",
            _ => match n % 100 {
                3..=10 => "few",
                11..=99 => "many",
                _ => "other",
            },
        },
        "ru" => {
            let (m10, m100) = (n % 10, n % 100);
            if m10 == 1 && m100 != 11 {
                "one"
            } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
                "few"
            } else {
                "many"
            }
        }
        _ => {
            if n == 1 {
                "one"
            } else {
                "other"
            }
        }
    }
}

/// `n` with the digit grouping of `lang`.
pub fn format_number(lang: &str, n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let (separator, indian) = match lang {
        "es" => ('.', false),
        "ru" => ('\u{a0}', false),
        "hi" => (',', true),
        _ => (',', false),
    };
    let mut groups: Vec<&str> = Vec::new();
    let mut rest = digits.as_str();
    let mut size = 3;
    while rest.len() > size {
        let (head, tail) = rest.split_at(rest.len() - size);
        groups.push(tail);
        rest = head;
        if indian {
            size = 2;
        }
    }
    groups.push(rest);
    // Spanish writes four-digit numbers without a separator.
    if lang == "es" && digits.len() == 4 {
        return format!("{}{digits}", if n < 0 { "-" } else { "" });
    }
    groups.reverse();
    let body = groups.join(&separator.to_string());
    if n < 0 { format!("-{body}") } else { body }
}

/// Replace `{name}` in `text` with the matching value; unknown names stay.
pub fn fill(text: &str, args: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        match tail.find('}') {
            Some(end) => {
                let name = &tail[..end];
                match args.iter().find(|(key, _)| *key == name) {
                    Some((_, value)) => out.push_str(value),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &tail[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// The names between braces in `text`.
pub fn placeholders(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let tail = &rest[start + 1..];
        let Some(end) = tail.find('}') else { break };
        names.push(tail[..end].to_owned());
        rest = &tail[end + 1..];
    }
    names.sort();
    names.dedup();
    names
}

fn flatten(prefix: &str, table: &toml::Table, out: &mut HashMap<String, Message>) -> Result<()> {
    let plural = !table.is_empty() && table.keys().all(|key| CATEGORIES.contains(&key.as_str()));
    if plural && !prefix.is_empty() {
        let mut forms = HashMap::new();
        for (key, value) in table {
            let Some(text) = value.as_str() else {
                bail!("{prefix}.{key} must be a string");
            };
            forms.insert(key.clone(), text.to_owned());
        }
        out.insert(prefix.to_owned(), Message::Plural(forms));
        return Ok(());
    }
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::String(text) => {
                out.insert(path, Message::Text(text.clone()));
            }
            toml::Value::Table(inner) => flatten(&path, inner, out)?,
            _ => bail!("{path} must be a string or a table"),
        }
    }
    Ok(())
}

impl Catalog {
    /// Parse a catalog from TOML text.
    pub fn parse(text: &str) -> Result<Self> {
        let table: toml::Table = text.parse().context("invalid TOML")?;
        let mut messages = HashMap::new();
        flatten("", &table, &mut messages)?;
        Ok(Self { messages })
    }
}

/// All catalogs, with theme overrides applied.
#[derive(Debug, Clone)]
pub struct Catalogs {
    catalogs: HashMap<&'static str, Catalog>,
    default: &'static str,
}

impl Catalogs {
    /// The embedded catalogs, with `theme_dir/locales/<lang>.toml` merged over them.
    pub fn load(default_language: &str, theme_dir: Option<&Path>) -> Result<Self> {
        let mut catalogs = HashMap::new();
        for (lang, text) in CATALOGS {
            let mut catalog = Catalog::parse(text).with_context(|| format!("locale {lang}"))?;
            if let Some(dir) = theme_dir {
                let path = dir.join("locales").join(format!("{lang}.toml"));
                if path.is_file() {
                    let text = fs::read_to_string(&path)
                        .with_context(|| format!("read {}", path.display()))?;
                    let theme = Catalog::parse(&text)
                        .with_context(|| format!("theme locale {}", path.display()))?;
                    catalog.messages.extend(theme.messages);
                }
            }
            catalogs.insert(lang, catalog);
        }
        let default = LANGUAGES
            .iter()
            .copied()
            .find(|lang| *lang == default_language)
            .unwrap_or("en");
        Ok(Self { catalogs, default })
    }

    fn find(&self, lang: &str, key: &str) -> Option<&Message> {
        [lang, self.default, "en"]
            .into_iter()
            .find_map(|l| self.catalogs.get(l)?.messages.get(key))
    }

    /// The message `key` in `lang`, with `args` filled in. A plural message uses
    /// the `count` argument to pick its form. An unknown key returns the key.
    pub fn t(&self, lang: &str, key: &str, args: &[(&str, String)]) -> String {
        self.t_count(lang, key, None, args)
    }

    /// Like [`Catalogs::t`] with a count that selects the plural form and
    /// fills `{count}` (formatted for the language).
    pub fn t_count(
        &self,
        lang: &str,
        key: &str,
        count: Option<i64>,
        args: &[(&str, String)],
    ) -> String {
        let Some(message) = self.find(lang, key) else {
            return key.to_owned();
        };
        let mut all: Vec<(&str, String)> = args.to_vec();
        if let Some(n) = count {
            all.push(("count", format_number(lang, n)));
        }
        let text = match message {
            Message::Text(text) => text,
            Message::Plural(forms) => {
                let n = count.map_or(0, i64::unsigned_abs);
                let category = plural_category(lang, n);
                forms
                    .get(category)
                    .or_else(|| forms.get("other"))
                    .or_else(|| forms.values().next())
                    .map_or("", String::as_str)
            }
        };
        fill(text, &all)
    }

    /// The catalog of `lang`, for tests and tools.
    pub fn catalog(&self, lang: &str) -> Option<&Catalog> {
        self.catalogs.get(lang)
    }
}

/// Whether `lang` is written right to left.
pub fn is_rtl(lang: &str) -> bool {
    matches!(lang, "ar")
}

/// The native name of a language, for the language switcher.
pub fn native_name(lang: &str) -> &'static str {
    match lang {
        "en" => "English",
        "es" => "Español",
        "hi" => "हिन्दी",
        "ar" => "العربية",
        "ja" => "日本語",
        "ko" => "한국어",
        "ru" => "Русский",
        _ => "",
    }
}

/// The OpenGraph locale of a language.
pub fn og_locale(lang: &str) -> &'static str {
    match lang {
        "en" => "en_US",
        "es" => "es_ES",
        "hi" => "hi_IN",
        "ar" => "ar_AR",
        "ja" => "ja_JP",
        "ko" => "ko_KR",
        "ru" => "ru_RU",
        _ => "en_US",
    }
}

/// The best enabled language for an `Accept-Language` header, honoring q-values.
/// Regional tags match their primary language (`es-MX` → `es`).
pub fn negotiate<'a>(header: &str, enabled: &'a [String]) -> Option<&'a str> {
    let mut wanted: Vec<(f32, usize, &str)> = Vec::new();
    for (index, part) in header.split(',').enumerate().take(32) {
        let mut pieces = part.split(';');
        let tag = pieces.next().unwrap_or("").trim();
        if tag.is_empty() || tag == "*" {
            continue;
        }
        let mut q = 1.0_f32;
        for parameter in pieces {
            if let Some(value) = parameter.trim().strip_prefix("q=") {
                q = value.trim().parse().unwrap_or(0.0);
            }
        }
        if q > 0.0 {
            wanted.push((q, index, tag));
        }
    }
    wanted.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    wanted.iter().find_map(|(_, _, tag)| {
        let primary = tag.split('-').next().unwrap_or("").to_ascii_lowercase();
        enabled
            .iter()
            .find(|lang| lang.as_str() == primary)
            .map(String::as_str)
    })
}

/// A UTC calendar date `YYYY-MM-DD` of a unix timestamp.
pub fn iso_date(timestamp: i64) -> String {
    let days = timestamp.div_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

/// The RFC 3339 timestamp (UTC) of a unix time.
pub fn rfc3339(timestamp: i64) -> String {
    let secs = timestamp.rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        iso_date(timestamp),
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalogs() -> Catalogs {
        Catalogs::load("en", None).unwrap()
    }

    #[test]
    fn every_catalog_has_the_keys_and_placeholders_of_english() {
        let all = catalogs();
        let english = all.catalog("en").unwrap();
        let union = |message: &Message| {
            let mut names: Vec<String> =
                message.forms().into_iter().flat_map(placeholders).collect();
            names.sort();
            names.dedup();
            names
        };
        for lang in LANGUAGES {
            let catalog = all.catalog(lang).unwrap();
            let mut keys: Vec<_> = catalog.messages.keys().collect();
            let mut want: Vec<_> = english.messages.keys().collect();
            keys.sort();
            want.sort();
            assert_eq!(keys, want, "{lang}: keys differ from en.toml");
            for (key, message) in &catalog.messages {
                assert_eq!(
                    union(message),
                    union(&english.messages[key]),
                    "{lang}: placeholders of {key}"
                );
                if let Message::Plural(forms) = message {
                    for category in categories(lang) {
                        assert!(forms.contains_key(*category), "{lang}: {key}.{category}");
                    }
                    assert!(forms.contains_key("other"), "{lang}: {key}.other");
                    assert!(
                        forms.keys().all(|c| categories(lang).contains(&c.as_str())),
                        "{lang}: {key} has a category the language does not use"
                    );
                }
                assert!(
                    matches!(
                        (message, &english.messages[key]),
                        (Message::Text(_), Message::Text(_))
                            | (Message::Plural(_), Message::Plural(_))
                    ),
                    "{lang}: {key} changes between text and plural"
                );
            }
        }
    }

    #[test]
    fn translations_are_not_left_in_english() {
        let all = catalogs();
        let english = all.catalog("en").unwrap();
        // Words that legitimately match in several languages.
        let shared = [
            "© {year} {site}",
            "{title} – {site}",
            "{width} × {height} px",
        ];
        for lang in LANGUAGES.iter().filter(|l| **l != "en") {
            let catalog = all.catalog(lang).unwrap();
            for (key, message) in &catalog.messages {
                if let (Message::Text(text), Message::Text(en)) = (message, &english.messages[key])
                    && text == en
                {
                    assert!(
                        shared.contains(&text.as_str()) || *lang == "es" && text.len() < 12,
                        "{lang}: {key} is still English: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn plural_rules_follow_cldr() {
        let cases = [
            ("en", 1, "one"),
            ("en", 0, "other"),
            ("es", 1, "one"),
            ("es", 5, "other"),
            ("es", 1_000_000, "many"),
            ("hi", 0, "one"),
            ("hi", 1, "one"),
            ("hi", 2, "other"),
            ("ar", 0, "zero"),
            ("ar", 1, "one"),
            ("ar", 2, "two"),
            ("ar", 3, "few"),
            ("ar", 10, "few"),
            ("ar", 11, "many"),
            ("ar", 99, "many"),
            ("ar", 100, "other"),
            ("ar", 102, "other"),
            ("ar", 103, "few"),
            ("ru", 1, "one"),
            ("ru", 21, "one"),
            ("ru", 11, "many"),
            ("ru", 2, "few"),
            ("ru", 24, "few"),
            ("ru", 12, "many"),
            ("ru", 5, "many"),
            ("ru", 100, "many"),
            ("ja", 1, "other"),
            ("ko", 7, "other"),
        ];
        for (lang, n, want) in cases {
            assert_eq!(plural_category(lang, n), want, "{lang} {n}");
        }
    }

    #[test]
    fn counts_pick_the_form_and_format_the_number() {
        let all = catalogs();
        assert_eq!(all.t_count("en", "card.images", Some(1), &[]), "1 image");
        assert_eq!(
            all.t_count("en", "card.images", Some(1234), &[]),
            "1,234 images"
        );
        assert_eq!(
            all.t_count("ru", "card.images", Some(3), &[]),
            "3 изображения"
        );
        assert_eq!(
            all.t_count("ru", "card.images", Some(5), &[]),
            "5 изображений"
        );
        assert_eq!(all.t_count("ar", "card.images", Some(2), &[]), "صورتان");
        assert_eq!(all.t_count("ja", "card.images", Some(9), &[]), "9枚の画像");
        assert_eq!(
            all.t(
                "en",
                "meta.title_with_site",
                &[("title", "A".into()), ("site", "B".into())]
            ),
            "A – B"
        );
        assert_eq!(all.t("en", "no.such.key", &[]), "no.such.key");
    }

    #[test]
    fn numbers_are_grouped_per_language() {
        assert_eq!(format_number("en", 1_234_567), "1,234,567");
        assert_eq!(format_number("hi", 1_234_567), "12,34,567");
        assert_eq!(format_number("es", 1_234), "1234");
        assert_eq!(format_number("es", 12_345), "12.345");
        assert_eq!(format_number("ru", 12_345), "12\u{a0}345");
        assert_eq!(format_number("en", -5), "-5");
        assert_eq!(format_number("en", 0), "0");
    }

    #[test]
    fn negotiation_honors_quality_and_enabled_languages() {
        let enabled: Vec<String> = ["en", "es", "ru"].map(String::from).to_vec();
        assert_eq!(negotiate("es-MX,es;q=0.9,en;q=0.8", &enabled), Some("es"));
        assert_eq!(negotiate("fr, ru;q=0.4, en;q=0.9", &enabled), Some("en"));
        assert_eq!(negotiate("ja,fr;q=0.5", &enabled), None);
        assert_eq!(negotiate("ru;q=0, en;q=0.1", &enabled), Some("en"));
        assert_eq!(negotiate("*", &enabled), None);
        assert_eq!(negotiate("", &enabled), None);
    }

    #[test]
    fn theme_locales_override_and_extend() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("locales")).unwrap();
        fs::write(
            dir.path().join("locales/en.toml"),
            "[nav]\nhome = \"Start\"\n[custom]\nhello = \"Hi {name}\"\n",
        )
        .unwrap();
        let all = Catalogs::load("en", Some(dir.path())).unwrap();
        assert_eq!(all.t("en", "nav.home", &[]), "Start");
        assert_eq!(all.t("en", "nav.galleries", &[]), "Galleries");
        assert_eq!(
            all.t("en", "custom.hello", &[("name", "Bo".into())]),
            "Hi Bo"
        );
        // Other languages fall back to the default language for new keys.
        assert_eq!(
            all.t("ru", "custom.hello", &[("name", "Bo".into())]),
            "Hi Bo"
        );
    }

    #[test]
    fn dates_are_iso() {
        assert_eq!(iso_date(0), "1970-01-01");
        assert_eq!(iso_date(1_709_164_800), "2024-02-29");
        assert_eq!(rfc3339(1_709_164_800 + 3_661), "2024-02-29T01:01:01Z");
    }
}
