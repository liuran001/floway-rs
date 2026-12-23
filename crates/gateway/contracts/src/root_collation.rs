//! Collation data without the rules of single languages, which take a megabyte.
//! English has none: it sorts by the root collation.

use icu_collator::provider::{
    Baked, CollationDiacriticsV1, CollationJamoV1, CollationMetadataV1, CollationReorderingV1, CollationRootV1,
    CollationSpecialPrimariesV1, CollationTailoringV1,
};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_normalizer::provider::{Baked as NormalizerBaked, NormalizerNfdDataV1, NormalizerNfdTablesV1};
use icu_provider::{DataError, DataErrorKind, DataMarker, DataProvider, DataRequest, DataResponse};

struct RootCollation;

macro_rules! forward {
    ($baked:expr => $($marker:ty),+) => {
        $(impl DataProvider<$marker> for RootCollation {
            fn load(&self, request: DataRequest) -> Result<DataResponse<$marker>, DataError> {
                $baked.load(request)
            }
        })+
    };
}

forward!(Baked => CollationDiacriticsV1, CollationJamoV1, CollationMetadataV1, CollationReorderingV1, CollationRootV1, CollationSpecialPrimariesV1);
forward!(NormalizerBaked => NormalizerNfdDataV1, NormalizerNfdTablesV1);

impl DataProvider<CollationTailoringV1> for RootCollation {
    fn load(&self, request: DataRequest) -> Result<DataResponse<CollationTailoringV1>, DataError> {
        Err(DataErrorKind::IdentifierNotFound.with_req(CollationTailoringV1::INFO, request))
    }
}

/// The collator of a language that has no rules of its own, for as long as the
/// process runs.
///
/// # Panics
/// If the language has rules.
pub(crate) fn collator(preferences: CollatorPreferences) -> CollatorBorrowed<'static> {
    let collator = Collator::try_new_unstable(&RootCollation, preferences, Default::default())
        .expect("a language that sorts by the root collation");
    Box::leak(Box::new(collator)).as_borrowed()
}

#[cfg(test)]
mod tests {
    use icu_collator::preferences::CollationNumericOrdering;

    use super::*;

    /// The same order as with the data of all languages.
    #[test]
    fn sorts_as_the_whole_data_does() {
        let mut texts: Vec<String> = (0..0x3_0000u32)
            .step_by(7)
            .filter_map(char::from_u32)
            .map(String::from)
            .collect();
        texts.extend(
            [
                "a\u{301}",
                "\u{e1}",
                "a 10",
                "a 9",
                "A 9",
                "\u{ac00}\u{11a8}",
                "\u{ac01}",
                "z\u{327}\u{301}",
                "co-op",
                "coop",
            ]
            .map(String::from),
        );
        for numeric in [CollationNumericOrdering::False, CollationNumericOrdering::True] {
            let mut preferences = CollatorPreferences::from(&icu_locale::locale!("en"));
            preferences.numeric_ordering = Some(numeric);
            let whole = Collator::try_new(preferences, Default::default()).unwrap();
            let ours = collator(preferences);
            let mut sorted = texts.clone();
            sorted.sort_by(|left, right| whole.compare(left, right));
            for pair in sorted.windows(2) {
                assert_eq!(
                    ours.compare(&pair[0], &pair[1]),
                    whole.compare(&pair[0], &pair[1]),
                    "{pair:?}"
                );
            }
        }
    }
}
