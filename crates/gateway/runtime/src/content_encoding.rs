//! Response content-coding negotiation, ported from `negotiateContentEncoding`
//! in `gateway/runtime/src/encoded-json-response.ts`.
//! <https://www.rfc-editor.org/rfc/rfc9110.html#section-12.5.3>

use std::collections::HashMap;

/// `x-gzip` is an alias of `gzip`.
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-8.4.1.3>
fn normalize_coding(coding: &str) -> String {
    let lowered = coding.to_lowercase();
    if lowered == "x-gzip" {
        "gzip".to_owned()
    } else {
        lowered
    }
}

/// Parses a qvalue, accepting exactly the grammar of
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-12.4.2>:
/// `0[.ddd]` or `1[.000]`, where the fraction may be empty after the dot.
fn parse_qvalue(value: &str) -> Option<f64> {
    let (int, frac) = match value.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (value, None),
    };
    let frac = frac.unwrap_or("");
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match int {
        "0" => {
            let digits = if frac.is_empty() { "0" } else { frac };
            let parsed: f64 = format!("0.{digits}").parse().ok()?;
            Some(parsed)
        }
        "1" if frac.bytes().all(|b| b == b'0') => Some(1.0),
        _ => None,
    }
}

/// Picks the best of `available` for an `Accept-Encoding` header, or `None`
/// when the response should stay identity-coded.
pub fn negotiate_content_encoding<'a>(accept_encoding: Option<&str>, available: &[&'a str]) -> Option<&'a str> {
    let accept_encoding = accept_encoding.filter(|value| !value.is_empty())?;
    if available.is_empty() {
        return None;
    }

    let mut explicit: HashMap<String, f64> = HashMap::new();
    'parts: for raw_part in accept_encoding.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let mut segments = part.split(';');
        let raw_coding = segments.next().unwrap_or("").trim();
        if raw_coding.is_empty() || raw_coding.chars().any(char::is_whitespace) {
            continue;
        }

        let mut weight = 1.0;
        for segment in segments {
            let param = segment.trim();
            if param.is_empty() {
                continue;
            }
            let Some((key, value)) = param.split_once('=') else {
                continue 'parts;
            };
            if key.trim().to_lowercase() == "q" {
                match parse_qvalue(value.trim()) {
                    Some(q) => weight = q,
                    None => continue 'parts,
                }
            }
        }

        let coding = normalize_coding(raw_coding);
        match explicit.get(&coding) {
            Some(existing) if *existing >= weight => {}
            _ => {
                explicit.insert(coding, weight);
            }
        }
    }

    if explicit.is_empty() {
        return None;
    }

    let wildcard = explicit.get("*").copied();
    let mut best: Option<&'a str> = None;
    let mut best_weight = 0.0;
    for coding in available {
        let weight = explicit.get(*coding).copied().or(wildcard).unwrap_or(0.0);
        if weight > best_weight {
            best_weight = weight;
            best = Some(coding);
        }
    }

    let best = best?;
    if explicit.get("identity").is_some_and(|identity| *identity > best_weight) {
        return None;
    }
    Some(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIC: &[&str] = &["br", "gzip"];

    #[test]
    fn prefers_first_available_on_equal_weight() {
        assert_eq!(
            negotiate_content_encoding(Some("gzip, deflate, br"), STATIC),
            Some("br")
        );
    }

    #[test]
    fn honours_qvalues_and_aliases() {
        assert_eq!(
            negotiate_content_encoding(Some("br;q=0.5, x-gzip"), STATIC),
            Some("gzip")
        );
        assert_eq!(negotiate_content_encoding(Some("br;q=0"), STATIC), None);
        assert_eq!(
            negotiate_content_encoding(Some("br;q=0., gzip;q=1."), STATIC),
            Some("gzip")
        );
    }

    #[test]
    fn rejects_malformed_members() {
        assert_eq!(negotiate_content_encoding(Some("br;q=1.5"), STATIC), None);
        assert_eq!(negotiate_content_encoding(Some("br;q"), STATIC), None);
        assert_eq!(negotiate_content_encoding(Some("b r"), STATIC), None);
    }

    #[test]
    fn wildcard_and_identity() {
        assert_eq!(negotiate_content_encoding(Some("*"), STATIC), Some("br"));
        assert_eq!(negotiate_content_encoding(Some("*;q=0.2, identity"), STATIC), None);
        assert_eq!(negotiate_content_encoding(None, STATIC), None);
        assert_eq!(negotiate_content_encoding(Some(""), STATIC), None);
    }
}
