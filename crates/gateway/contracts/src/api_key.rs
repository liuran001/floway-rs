//! API key ordering. Port of `gateway/contracts/src/api-key.ts`.

use std::cmp::Ordering;
use std::sync::LazyLock;

use floway_json::string::compare_code_units;
use icu_collator::CollatorPreferences;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed};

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

/// `left.localeCompare(right)`. JavaScript uses the host's default locale;
/// this is always `en`, the default in the Floway container image.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    LOCALE_COLLATOR.compare(left, right)
}

/// `compareApiKeyNames`: the collator, then code units to break ties.
pub fn compare_api_key_names(left: &str, right: &str) -> Ordering {
    API_KEY_NAME_COLLATOR
        .compare(left, right)
        .then_with(|| compare_code_units(left, right))
}

/// `compareApiKeysByName`: by name, then by id in code unit order.
pub fn compare_api_keys_by_name(left_name: &str, left_id: &str, right_name: &str, right_id: &str) -> Ordering {
    compare_api_key_names(left_name, right_name).then_with(|| compare_code_units(left_id, right_id))
}
