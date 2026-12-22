//! API key ordering. Port of `gateway/contracts/src/api-key.ts`.

use std::cmp::Ordering;
use std::sync::LazyLock;

use floway_json::string::compare_code_units;
use icu_collator::CollatorPreferences;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed};

use crate::ascii_collation::AsciiCollation;

/// `KEY_SOURCES`: whether a create or rotate makes a fresh key or takes the one
/// in `custom_key`. Not stored.
pub const KEY_SOURCES: [&str; 2] = ["generate", "custom"];

pub const CUSTOM_API_KEY_MAX_LENGTH: usize = 4096;

// `new Intl.Collator('en', { numeric: true })`: locale and numeric collation
// are pinned so the order never depends on the host locale.
static API_KEY_NAME_COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    let mut prefs = CollatorPreferences::from(&icu_locale::locale!("en"));
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    Collator::try_new(prefs, Default::default()).expect("compiled collation data for `en`")
});

static LOCALE_COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    let prefs = CollatorPreferences::from(&icu_locale::locale!("en"));
    Collator::try_new(prefs, Default::default()).expect("compiled collation data for `en`")
});

static ASCII: LazyLock<AsciiCollation> = LazyLock::new(|| AsciiCollation::of(&LOCALE_COLLATOR));

/// `left.localeCompare(right)`. JavaScript uses the host's default locale;
/// this is always `en`, the default in the Floway container image.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    ASCII
        .compare(left, right, false)
        .unwrap_or_else(|| LOCALE_COLLATOR.compare(left, right))
}

/// `compareApiKeyNames`: the collator, then code units to break ties.
pub fn compare_api_key_names(left: &str, right: &str) -> Ordering {
    ASCII
        .compare(left, right, true)
        .unwrap_or_else(|| API_KEY_NAME_COLLATOR.compare(left, right))
        .then_with(|| compare_code_units(left, right))
}

/// `compareApiKeysByName`: by name, then by id in code unit order.
pub fn compare_api_keys_by_name(left_name: &str, left_id: &str, right_name: &str, right_id: &str) -> Ordering {
    compare_api_key_names(left_name, right_name).then_with(|| compare_code_units(left_id, right_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shortcut agrees with the collators, which it stands in for.
    #[test]
    fn printable_ascii_compares_as_the_collators_do() {
        let mut state = 7u64;
        let mut next = |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % below
        };
        let alphabets = ["aAbB01-_ ", "0012 9aZ", "", "key K.1", "a\u{301}bé1\t"];
        let mut shortcuts = 0;
        for _ in 0..200_000 {
            let alphabet: Vec<char> = match alphabets[next(alphabets.len())] {
                "" => (' '..='~').collect(),
                some => some.chars().collect(),
            };
            let mut text = || -> String { (0..next(7)).map(|_| alphabet[next(alphabet.len())]).collect() };
            let (left, right) = (text(), text());
            for (is_numeric, collator) in [(false, &LOCALE_COLLATOR), (true, &API_KEY_NAME_COLLATOR)] {
                if let Some(order) = ASCII.compare(&left, &right, is_numeric) {
                    shortcuts += 1;
                    assert_eq!(
                        order,
                        collator.compare(&left, &right),
                        "{left:?} {right:?} {is_numeric}"
                    );
                }
            }
        }
        assert!(shortcuts > 200_000);
    }
}
