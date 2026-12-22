//! Request header values as the Node target reads them.

use http::HeaderMap;

/// `Headers.get(name)`: every line of the header joined with `, `, each byte
/// one Latin-1 character. `None` when the header is absent.
pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut lines = headers.get_all(name).iter();
    let mut text = latin1(lines.next()?.as_bytes());
    for line in lines {
        text.push_str(", ");
        text.push_str(&latin1(line.as_bytes()));
    }
    Some(text)
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn joins_lines_and_reads_latin1() {
        let mut headers = HeaderMap::new();
        assert_eq!(header_text(&headers, "x-a"), None);
        headers.append("x-a", HeaderValue::from_static(""));
        assert_eq!(header_text(&headers, "x-a").as_deref(), Some(""));
        headers.append("x-a", HeaderValue::from_bytes(&[0xc3, 0xa9]).unwrap());
        assert_eq!(header_text(&headers, "x-a").as_deref(), Some(", Ã©"));
    }
}
