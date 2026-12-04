//! Unicode-aware URL slugs.
//!
//! A slug keeps the letters, digits and combining marks of every script,
//! normalized to NFKC and lowercased. Everything else (spaces, punctuation,
//! symbols, emoji) separates words, which are joined by `-`.

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// The longest slug, in bytes.
pub const MAX_SLUG_BYTES: usize = 80;

/// Turn free text into a slug of at most [`MAX_SLUG_BYTES`] bytes.
///
/// The result may be empty when the text has no letters or digits; callers
/// supply their own fallback.
pub fn slugify(text: &str) -> String {
    slugify_max(text, MAX_SLUG_BYTES)
}

/// Like [`slugify`] with a custom byte limit.
pub fn slugify_max(text: &str, max_bytes: usize) -> String {
    let mut slug = String::new();
    let mut pending_separator = false;
    for c in text.nfkc().flat_map(char::to_lowercase) {
        // A mark only belongs to the word it follows, never starts one.
        let keep =
            c.is_alphanumeric() || (is_combining_mark(c) && !slug.is_empty() && !pending_separator);
        if !keep {
            pending_separator = true;
            continue;
        }
        let separator = usize::from(pending_separator && !slug.is_empty());
        if slug.len() + separator + c.len_utf8() > max_bytes {
            break;
        }
        if separator == 1 {
            slug.push('-');
        }
        pending_separator = false;
        slug.push(c);
    }
    slug
}

/// A slug derived from `text` that `taken` does not report as in use.
///
/// Collisions append `-2`, `-3`, …, shortening the base so the result still
/// fits the byte limit. `fallback` is used when `text` has no usable letters.
pub fn unique_slug(text: &str, fallback: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    let mut base = slugify(text);
    if base.is_empty() {
        base = slugify(fallback);
    }
    if base.is_empty() {
        base = "item".into();
    }
    if !taken(&base) {
        return base;
    }
    for n in 2u64.. {
        let suffix = format!("-{n}");
        let room = MAX_SLUG_BYTES - suffix.len();
        let mut end = base.len().min(room);
        while !base.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = format!("{}{suffix}", base[..end].trim_end_matches('-'));
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unbounded counter always finds a free slug")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_words_are_lowercased_and_joined() {
        assert_eq!(
            slugify("  Red Fox -- in the SNOW!  "),
            "red-fox-in-the-snow"
        );
        assert_eq!(slugify("Crème brûlée"), "crème-brûlée");
        // NFKC folds full-width letters; the fraction slash in "½" is a separator.
        assert_eq!(slugify("ＦＵＬＬＷＩＤＴＨ ½"), "fullwidth-1-2");
    }

    #[test]
    fn cyrillic_cjk_arabic_and_devanagari_are_kept() {
        assert_eq!(slugify("Красная Лиса зимой"), "красная-лиса-зимой");
        assert_eq!(slugify("东京 夜景"), "东京-夜景");
        assert_eq!(slugify("こんにちは世界"), "こんにちは世界");
        assert_eq!(slugify("صورة القطة"), "صورة-القطة");
        // Vowel signs and the virama are combining marks and must stay attached.
        assert_eq!(slugify("नमस्ते दुनिया"), "नमस्ते-दुनिया");
        assert_eq!(slugify("한국어 사진"), "한국어-사진");
    }

    #[test]
    fn punctuation_symbols_and_emoji_are_stripped() {
        assert_eq!(slugify("🦊 Fox!!! 🦊"), "fox");
        assert_eq!(slugify("a_b/c.d"), "a-b-c-d");
        assert_eq!(slugify("!!! ??? 🦊"), "");
        assert_eq!(slugify(""), "");
        // A combining mark with no base letter is dropped.
        assert_eq!(slugify("\u{0301}a"), "a");
    }

    #[test]
    fn digits_are_words() {
        assert_eq!(slugify("Top 10 of 2026"), "top-10-of-2026");
    }

    #[test]
    fn length_is_capped_at_a_char_boundary() {
        let long = "word ".repeat(50);
        let slug = slugify(&long);
        assert!(slug.len() <= MAX_SLUG_BYTES);
        assert!(!slug.ends_with('-'));
        let cyrillic = slugify(&"ж".repeat(100));
        assert_eq!(cyrillic.len(), MAX_SLUG_BYTES);
        assert_eq!(cyrillic.chars().count(), MAX_SLUG_BYTES / 2);
        let cjk = slugify(&"字".repeat(100));
        assert_eq!(cjk.len(), 78);
        assert_eq!(slugify_max("abc def", 5), "abc-d");
        assert_eq!(slugify_max("abc def", 4), "abc");
    }

    #[test]
    fn collisions_get_numeric_suffixes_within_the_limit() {
        let mut used = vec!["fox".to_owned()];
        let second = unique_slug("Fox", "gallery", |s| used.iter().any(|u| u == s));
        assert_eq!(second, "fox-2");
        used.push(second);
        assert_eq!(
            unique_slug("Fox", "gallery", |s| used.iter().any(|u| u == s)),
            "fox-3"
        );

        let long = "a".repeat(100);
        let first = slugify(&long);
        let next = unique_slug(&long, "x", |s| s == first);
        assert_eq!(next.len(), MAX_SLUG_BYTES);
        assert!(next.ends_with("-2"));

        assert_eq!(
            unique_slug("🦊", "Untitled gallery", |_| false),
            "untitled-gallery"
        );
        assert_eq!(unique_slug("🦊", "🦊", |_| false), "item");
    }
}
