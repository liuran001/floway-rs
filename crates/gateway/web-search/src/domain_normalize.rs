//! Entries of allowed and blocked domain lists, read the same way by the URL
//! filter and every backend. Port of `gateway/web-search/src/domain-normalize.ts`.

use floway_json::string::trim;
use url::Url;

/// A host name in lower case with at least one dot, without scheme, port or
/// path. Conservative on purpose; not RFC 1035.
pub fn normalize_domain_entry(raw: &str) -> Option<String> {
    let name = trim(raw).to_lowercase();
    let is_label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    (name.contains('.') && name.split('.').all(is_label)).then_some(name)
}

/// `normalizeDomainList`: invalid entries are left out.
pub(crate) fn normalize_domain_list(raw: Option<&[String]>) -> Vec<String> {
    let raw = raw.unwrap_or_default();
    raw.iter().filter_map(|entry| normalize_domain_entry(entry)).collect()
}

pub fn extract_url_hostname(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    url.host_str().filter(|host| !host.is_empty()).map(str::to_owned)
}
