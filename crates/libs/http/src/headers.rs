//! Header lists in wire order whose credentials stay out of logs and dumps.
//! Port of `libs/pipeline/src/headers.ts` and `secret.ts`.

use std::fmt;

use http::HeaderMap;

#[derive(Clone, PartialEq, Eq)]
pub struct HeaderEntry {
    pub name: String,
    value: String,
    secret: bool,
}

impl HeaderEntry {
    /// The value, or `None` when it is a credential.
    pub fn plain_value(&self) -> Option<&str> {
        (!self.secret).then_some(&self.value)
    }
}

impl fmt::Debug for HeaderEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.plain_value().unwrap_or("[redacted]"))
    }
}

/// `HttpHeaders`. Names compare without case; repeated names stay separate
/// lines.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HttpHeaders(Vec<HeaderEntry>);

impl fmt::Debug for HttpHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.0).finish()
    }
}

impl HttpHeaders {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn iter(&self) -> impl Iterator<Item = &HeaderEntry> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn named(&self, name: &str) -> impl Iterator<Item = &HeaderEntry> {
        self.0.iter().filter(move |entry| entry.name.eq_ignore_ascii_case(name))
    }

    /// `getHeader`: the first value. Credentials read as absent.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.named(name).next()?.plain_value()
    }

    /// `getHeaders`.
    pub fn get_all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.named(name).filter_map(HeaderEntry::plain_value)
    }

    pub fn has(&self, name: &str) -> bool {
        self.named(name).next().is_some()
    }

    /// Adds a line behind the others.
    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.push(HeaderEntry {
            name: name.into(),
            value: value.into(),
            secret: false,
        });
    }

    /// `setHeader`: replaces the first line of that name and drops the rest.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.put(name.into(), value.into(), false);
    }

    /// [`HttpHeaders::set`] for a credential.
    pub fn set_secret(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.put(name.into(), value.into(), true);
    }

    fn put(&mut self, name: String, value: String, secret: bool) {
        let at = self.0.iter().position(|entry| entry.name.eq_ignore_ascii_case(&name));
        let mut index = 0;
        self.0.retain(|entry| {
            let keep = at.is_none_or(|at| index <= at) || !entry.name.eq_ignore_ascii_case(&name);
            index += 1;
            keep
        });
        let entry = HeaderEntry { name, value, secret };
        match at {
            Some(at) => self.0[at] = entry,
            None => self.0.push(entry),
        }
    }

    /// `deleteHeader`.
    pub fn remove(&mut self, name: &str) {
        self.0.retain(|entry| !entry.name.eq_ignore_ascii_case(name));
    }

    /// `filterHeaders`.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.0.retain(|entry| keep(&entry.name));
    }

    /// The lines as they go over the wire, credentials included.
    pub fn to_wire(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .map(|entry| (entry.name.clone(), entry.value.clone()))
            .collect()
    }

    /// [`HttpHeaders::to_wire`] of a request. As a `Headers` object does, it
    /// drops the blanks around values, such as those of a pasted key.
    /// <https://fetch.spec.whatwg.org/#concept-header-value-normalize>
    pub fn to_request(&self) -> Vec<(String, String)> {
        let blanks = [' ', '\t', '\r', '\n'];
        let line = |entry: &HeaderEntry| (entry.name.clone(), entry.value.trim_matches(blanks).to_owned());
        self.0.iter().map(line).collect()
    }

    /// `headersFromWebHeaders`: a response's headers as iterating a `Headers`
    /// object lists them, by name with repeated ones joined, and the cookies
    /// as separate lines behind them.
    /// <https://fetch.spec.whatwg.org/#concept-header-list-sort-and-combine>
    pub fn from_response(map: &HeaderMap) -> Self {
        let text = |value: &http::HeaderValue| -> String { value.as_bytes().iter().map(|&b| char::from(b)).collect() };
        let mut names: Vec<&str> = map.keys().map(http::HeaderName::as_str).collect();
        names.sort_unstable();
        let mut out = Self::new();
        for name in names.into_iter().filter(|name| *name != "set-cookie") {
            let values: Vec<String> = map.get_all(name).iter().map(text).collect();
            out.append(name, values.join(", "));
        }
        for cookie in map.get_all("set-cookie") {
            out.append("set-cookie", text(cookie));
        }
        out
    }
}

impl<N: Into<String>, V: Into<String>> FromIterator<(N, V)> for HttpHeaders {
    fn from_iter<I: IntoIterator<Item = (N, V)>>(entries: I) -> Self {
        let mut out = Self::new();
        for (name, value) in entries {
            out.append(name, value);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(headers: &HttpHeaders) -> Vec<(String, String)> {
        headers.to_wire()
    }

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect()
    }

    #[test]
    fn set_replaces_the_first_line_in_place() {
        let mut headers = HttpHeaders::from_iter([("A", "1"), ("x-b", "2"), ("a", "3"), ("c", "4")]);
        headers.set("a", "5");
        assert_eq!(lines(&headers), pairs(&[("a", "5"), ("x-b", "2"), ("c", "4")]));
        headers.set("D", "6");
        assert_eq!(headers.get("d"), Some("6"));
        headers.set("X-B", "7");
        assert_eq!(
            lines(&headers),
            pairs(&[("a", "5"), ("X-B", "7"), ("c", "4"), ("D", "6")])
        );
        headers.remove("C");
        assert!(!headers.has("c"));
    }

    #[test]
    fn credentials_are_neither_read_nor_shown() {
        let mut headers = HttpHeaders::new();
        headers.set_secret("authorization", "Bearer key");
        assert_eq!(headers.get("Authorization"), None);
        assert_eq!(headers.get_all("authorization").count(), 0);
        assert!(headers.has("authorization"));
        assert_eq!(format!("{headers:?}"), "[authorization: [redacted]]");
        assert_eq!(lines(&headers), pairs(&[("authorization", "Bearer key")]));
    }

    #[test]
    fn response_headers_are_sorted_and_joined() {
        let mut map = HeaderMap::new();
        for (name, value) in [
            ("x-b", "1"),
            ("set-cookie", "c=1"),
            ("a", "2"),
            ("x-b", "3"),
            ("set-cookie", "d=2"),
        ] {
            map.append(
                http::HeaderName::from_static(name),
                http::HeaderValue::from_static(value),
            );
        }
        map.append("latin", http::HeaderValue::from_bytes(b"caf\xe9").unwrap());
        assert_eq!(
            lines(&HttpHeaders::from_response(&map)),
            pairs(&[
                ("a", "2"),
                ("latin", "caf\u{e9}"),
                ("x-b", "1, 3"),
                ("set-cookie", "c=1"),
                ("set-cookie", "d=2")
            ])
        );
    }
}
