//! Times as JavaScript's `Date` reads and prints them.

/// Days since the epoch of a date in the proleptic Gregorian calendar.
/// <https://howardhinnant.github.io/date_algorithms.html#days_from_civil>
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The next `width` digits of `text`.
fn digits(text: &mut &str, width: usize) -> Option<i64> {
    let (number, rest) = text.split_at_checked(width)?;
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    *text = rest;
    number.parse().ok()
}

fn skip(text: &mut &str, separators: &[char]) -> Option<()> {
    *text = text.strip_prefix(separators)?;
    Some(())
}

/// `Date.parse` of a time in ISO 8601, or of a date alone, in milliseconds
/// since the epoch. Without an offset it is in UTC, the zone Floway runs in. As in V8, a day that its
/// month does not have is one of the next.
pub fn parse(mut text: &str) -> Option<i64> {
    let text = &mut text;
    let year = digits(text, 4)?;
    let (mut month, mut day) = (1, 1);
    if !text.is_empty() {
        skip(text, &['-'])?;
        month = digits(text, 2)?;
    }
    if !text.is_empty() {
        skip(text, &['-'])?;
        day = digits(text, 2)?;
    }
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if text.is_empty() {
        return Some(days * 86_400_000);
    }
    skip(text, &['T', 't', ' '])?;
    let hour = digits(text, 2)?;
    skip(text, &[':'])?;
    let minute = digits(text, 2)?;
    let (mut second, mut millisecond) = (0, 0);
    if skip(text, &[':']).is_some() {
        second = digits(text, 2)?;
        if skip(text, &['.']).is_some() {
            let length = text.bytes().take_while(u8::is_ascii_digit).count();
            let (fraction, rest) = text.split_at(length);
            *text = rest;
            millisecond = format!("{:0<3}", fraction.get(..3).unwrap_or(fraction)).parse().ok()?;
            if length == 0 {
                return None;
            }
        }
    }
    let is_midnight = hour == 24 && (minute, second, millisecond) == (0, 0, 0);
    if !(hour < 24 || is_midnight) || minute > 59 || second > 59 {
        return None;
    }
    let mut offset = 0;
    if skip(text, &['Z', 'z']).is_none() && !text.is_empty() {
        let sign = if text.starts_with('-') { -1 } else { 1 };
        skip(text, &['+', '-'])?;
        let hours = digits(text, 2)?;
        let _ = skip(text, &[':']);
        let minutes = digits(text, 2)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        offset = sign * (hours * 60 + minutes);
    }
    let minutes = (days * 24 + hour) * 60 + minute - offset;
    text.is_empty().then_some((minutes * 60 + second) * 1000 + millisecond)
}

/// `new Date(ms).toISOString()` for years 0000–9999 (`YYYY-MM-DDTHH:mm:ss.sssZ`).
pub fn iso_string(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    assert!(
        (0..=9999).contains(&year),
        "timestamp {ms} is outside the four-digit-year range"
    );
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1000 % 60,
        in_day % 1000
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 to (y, m, d).
/// <https://howardhinnant.github.io/date_algorithms.html#civil_from_days>
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_times() {
        let known = [
            ("2024-01-01T00:00:00Z", 1_704_067_200_000),
            ("2024-01-01", 1_704_067_200_000),
            ("2024-01-01T10:00", 1_704_103_200_000),
            ("2024-02-31T00:00:00Z", 1_709_337_600_000),
            ("2024-01-01T24:00:00Z", 1_704_153_600_000),
            ("2024-01-01t00:00:00.1234567z", 1_704_067_200_123),
            ("2024-01-01 00:00:00.5+08:00", 1_704_038_400_500),
            ("2024-01-01T00:00:00-0130", 1_704_072_600_000),
            ("1969-12-31T23:59:59.999Z", -1),
            ("0000-03-01T00:00:00Z", -62_162_035_200_000),
        ];
        for (text, time) in known {
            assert_eq!(parse(text), Some(time), "{text}");
        }
        for text in [
            "",
            "x",
            "2024-13-01",
            "2024-01-32",
            "2024-01-01T10Z",
            "2024-01-01T1:00:00Z",
            "2024-01-01T00:00:60Z",
            "2024-01-01T24:00:01Z",
            "2024-01-01T00:00:00.Z",
            "2024-01-01T00:00:00,5Z",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00 +08:00",
            "2024-01-01T00:00:00Zx",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn formats_like_to_iso_string() {
        assert_eq!(iso_string(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_string(1_767_323_045_678), "2026-01-02T03:04:05.678Z");
        assert_eq!(iso_string(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_string(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(iso_string(253_402_300_799_999), "9999-12-31T23:59:59.999Z");
    }
}
