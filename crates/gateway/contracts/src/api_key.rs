//! API key ordering. Port of `gateway/contracts/src/api-key.ts`.

use std::cmp::Ordering;
use std::sync::LazyLock;

use icu_collator::CollatorPreferences;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed};

// `new Intl.Collator('en', { numeric: true })`: locale and numeric collation
// are pinned so the order never depends on the host locale.
static API_KEY_NAME_COLLATOR: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    let mut prefs = CollatorPreferences::from(&icu_locale::locale!("en"));
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    Collator::try_new(prefs, Default::default()).expect("compiled collation data for `en`")
});

/// JavaScript's `<` on strings: UTF-16 code unit order.
pub fn compare_strings_code_unit(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// `compareApiKeyNames`: the collator, then code units to break ties.
pub fn compare_api_key_names(left: &str, right: &str) -> Ordering {
    API_KEY_NAME_COLLATOR
        .compare(left, right)
        .then_with(|| compare_strings_code_unit(left, right))
}

/// `compareApiKeysByName`: by name, then by id in code unit order.
pub fn compare_api_keys_by_name(left_name: &str, left_id: &str, right_name: &str, right_id: &str) -> Ordering {
    compare_api_key_names(left_name, right_name).then_with(|| compare_strings_code_unit(left_id, right_id))
}
