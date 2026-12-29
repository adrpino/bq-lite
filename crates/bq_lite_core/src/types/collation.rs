//! `und:ci`, the only collation of `BigQuery`: text without upper and lower case.
//!
//! It compares with the root order of the Unicode Collation Algorithm and ignores case (secondary
//! strength), so `É` equals `é` but not `e`.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::OnceLock;

use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::{CollatorBorrowed, CollatorPreferences};

/// The name in `COLLATE(text, 'und:ci')`.
pub const UND_CI: &str = "und:ci";

fn collator() -> Option<&'static CollatorBorrowed<'static>> {
    static COLLATOR: OnceLock<Option<CollatorBorrowed<'static>>> = OnceLock::new();
    COLLATOR
        .get_or_init(|| {
            let mut options = CollatorOptions::default();
            options.strength = Some(Strength::Secondary);
            CollatorBorrowed::try_new(CollatorPreferences::default(), options).ok()
        })
        .as_ref()
}

/// Order of two texts without upper and lower case.
#[must_use]
pub fn compare_ci(a: &str, b: &str) -> Ordering {
    collator().map_or_else(
        || a.to_lowercase().cmp(&b.to_lowercase()),
        |collator| collator.compare(a, b),
    )
}

#[must_use]
pub fn equal_ci(a: &str, b: &str) -> bool {
    a == b || compare_ci(a, b) == Ordering::Equal
}

/// Texts that are equal without upper and lower case have the same key.
#[must_use]
pub fn key_ci(text: &str) -> Vec<u8> {
    let mut key = Vec::new();
    let written = collator().map(|collator| collator.write_sort_key_to(text, &mut key));
    if written.is_none() {
        key = text.to_lowercase().into_bytes();
    }
    key
}

/// First part of `text`, from byte `from`, that equals `needle` without upper and lower case.
#[must_use]
pub fn find_ci(text: &str, needle: &str, from: usize) -> Option<Range<usize>> {
    let rest = text.get(from..)?;
    if needle.is_empty() {
        return Some(from..from);
    }
    // Accents can be separate characters, so equal texts can have different lengths.
    let longest = needle.chars().count() * 3;
    rest.char_indices().find_map(|(start, _)| {
        let tail = rest.get(start..)?;
        tail.char_indices()
            .take(longest)
            .map(|(offset, c)| offset + c.len_utf8())
            .find(|&len| {
                tail.get(..len)
                    .is_some_and(|candidate| equal_ci(candidate, needle))
            })
            .map(|len| from + start..from + start + len)
    })
}

/// A part of a `LIKE` pattern.
enum Part {
    /// `%`
    Any,
    /// `_`
    One,
    Text(String),
}

fn like_parts(pattern: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        let wildcard = match c {
            '%' => Part::Any,
            '_' => Part::One,
            '\\' => {
                text.push(chars.next().unwrap_or('\\'));
                continue;
            }
            _ => {
                text.push(c);
                continue;
            }
        };
        if !text.is_empty() {
            parts.push(Part::Text(std::mem::take(&mut text)));
        }
        parts.push(wildcard);
    }
    if !text.is_empty() {
        parts.push(Part::Text(text));
    }
    parts
}

/// Byte positions of `text` after which `part` can end when it starts at one of `starts`.
fn ends_of(text: &str, part: &Part, starts: &BTreeSet<usize>) -> BTreeSet<usize> {
    let char_ends = |start: usize| {
        text.get(start..)
            .unwrap_or_default()
            .char_indices()
            .map(move |(offset, c)| start + offset + c.len_utf8())
    };
    match part {
        Part::Any => starts
            .first()
            .map(|&first| std::iter::once(first).chain(char_ends(first)).collect())
            .unwrap_or_default(),
        Part::One => starts
            .iter()
            .filter_map(|&start| char_ends(start).next())
            .collect(),
        Part::Text(wanted) => {
            let longest = wanted.chars().count() * 3;
            starts
                .iter()
                .flat_map(|&start| {
                    char_ends(start).take(longest).filter(move |&end| {
                        text.get(start..end)
                            .is_some_and(|found| equal_ci(found, wanted))
                    })
                })
                .collect()
        }
    }
}

/// `text LIKE pattern` without upper and lower case.
#[must_use]
pub fn like_ci(text: &str, pattern: &str) -> bool {
    like_parts(pattern)
        .iter()
        .fold(BTreeSet::from([0]), |starts, part| {
            ends_of(text, part, &starts)
        })
        .contains(&text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_and_width_are_equal_but_accents_are_not() {
        for (a, b) in [("A", "a"), ("É", "é"), ("ａ", "a"), ("Σ", "ς")] {
            assert!(equal_ci(a, b), "{a} {b}");
            assert_eq!(key_ci(a), key_ci(b), "{a} {b}");
        }
        for (a, b) in [("É", "e"), ("ß", "SS"), ("İ", "i"), ("a ", "A")] {
            assert!(!equal_ci(a, b), "{a} {b}");
            assert_ne!(key_ci(a), key_ci(b), "{a} {b}");
        }
    }

    #[test]
    fn order_is_the_one_of_bigquery() {
        let mut texts = ["_", "a", "B", "1", "Z", "é", "e", "f", "-", " ", ""];
        texts.sort_by(|a, b| compare_ci(a, b));
        assert_eq!(
            texts,
            ["", " ", "_", "-", "1", "a", "B", "e", "é", "f", "Z"]
        );
    }

    #[test]
    fn finds_text_without_case() {
        assert_eq!(find_ci("aXbXc", "xc", 0), Some(3..5));
        assert_eq!(find_ci("éE", "e", 0), Some(2..3));
        assert_eq!(find_ci("AaAb", "aa", 0), Some(0..2));
        assert_eq!(find_ci("abc", "d", 0), None);
    }

    #[test]
    fn like_ignores_case() {
        for pattern in ["AB", "%", "a%B%", "__", "a_", "%b"] {
            assert!(like_ci("Ab", pattern), "{pattern}");
        }
        for pattern in ["", "___", "b%", "a"] {
            assert!(!like_ci("Ab", pattern), "{pattern}");
        }
        assert!(like_ci("a%b", "A\\%B"));
        assert!(!like_ci("axb", "A\\%B"));
    }
}
