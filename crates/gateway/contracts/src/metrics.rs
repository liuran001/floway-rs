//! Port of `gateway/contracts/src/metrics.ts` and the hour arithmetic of
//! `metrics-time.ts`.

use serde::{Deserialize, Serialize};

/// `PerformanceOperation`. `chat`, `text_completion` and `embeddings` are
/// OpenTelemetry `gen_ai.operation.name` values; the rest are gateway-defined
/// for endpoints OpenTelemetry does not cover.
/// <https://github.com/open-telemetry/semantic-conventions/blob/v1.37.0/docs/gen-ai/gen-ai-spans.md#gen_aioperationname>
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerformanceOperation {
    Chat,
    TextCompletion,
    Embeddings,
    ImageGeneration,
    ImageEdit,
    Rerank,
    AudioTranscription,
    Decision,
}

impl PerformanceOperation {
    pub const ALL: [Self; 8] = [
        Self::Chat,
        Self::TextCompletion,
        Self::Embeddings,
        Self::ImageGeneration,
        Self::ImageEdit,
        Self::Rerank,
        Self::AudioTranscription,
        Self::Decision,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::TextCompletion => "text_completion",
            Self::Embeddings => "embeddings",
            Self::ImageGeneration => "image_generation",
            Self::ImageEdit => "image_edit",
            Self::Rerank => "rerank",
            Self::AudioTranscription => "audio_transcription",
            Self::Decision => "decision",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid performance operation: {}", serde_json::Value::from(.0.as_str()))]
pub struct InvalidPerformanceOperation(pub String);

/// `parsePerformanceOperation`.
impl std::str::FromStr for PerformanceOperation {
    type Err = InvalidPerformanceOperation;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|operation| operation.as_str() == value)
            .ok_or_else(|| InvalidPerformanceOperation(value.to_owned()))
    }
}

pub const METRICS_HOUR_MS: i64 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MetricsHourError {
    #[error("Metrics timestamps must be UTC hours")]
    Format,
    #[error("Invalid metrics UTC hour")]
    Invalid,
}

/// `parseMetricsHour`: epoch milliseconds of a `YYYY-MM-DDTHH` UTC hour.
pub fn parse_metrics_hour(hour: &str) -> Result<i64, MetricsHourError> {
    let bytes = hour.as_bytes();
    let well_formed = bytes.len() == 13
        && bytes.iter().enumerate().all(|(at, byte)| match at {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            _ => byte.is_ascii_digit(),
        });
    if !well_formed {
        return Err(MetricsHourError::Format);
    }
    let field = |range: std::ops::Range<usize>| hour[range].parse::<i64>().expect("digits");
    let (year, month, day, hour_of_day) = (field(0..4), field(5..7), field(8..10), field(11..13));
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        4 | 6 | 9 | 11 => 30,
        2 => 28 + i64::from(leap),
        1..=12 => 31,
        _ => 0,
    };
    if !(1..=days_in_month).contains(&day) || hour_of_day > 23 {
        return Err(MetricsHourError::Invalid);
    }
    Ok((days_from_civil(year, month, day) * 24 + hour_of_day) * METRICS_HOUR_MS)
}

/// Howard Hinnant's `days_from_civil`: (y, m, d) to days since 1970-01-01.
/// <https://howardhinnant.github.io/date_algorithms.html#days_from_civil>
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
