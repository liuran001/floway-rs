//! `multipart/form-data` whose files are slices of the request's body. Port of
//! `gateway/data-plane/src/hosts/multipart.ts`.
//! <https://www.rfc-editor.org/rfc/rfc7578>
//! <https://fetch.spec.whatwg.org/#body-mixin>

use bytes::Bytes;
use floway_json::string::{is_js_whitespace, trim};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{FileContent, HttpMultipartPart, PartValue, UploadedFile};
use memchr::{memchr, memmem};

/// `text` without a byte order mark, invalid bytes replaced.
pub fn decode_lossy(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// `text` without a byte order mark, if it is valid.
pub fn decode_strict(bytes: &[u8]) -> Option<&str> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    std::str::from_utf8(bytes).ok()
}

/// The backslash escapes of a quoted string up to its closing quote, and what
/// follows that.
fn quoted_string(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        match char {
            '"' => return Some((value, chars.as_str())),
            '\\' => value.push(chars.next()?),
            char => value.push(char),
        }
    }
    None
}

fn boundary(content_type: &str) -> Option<String> {
    let value = content_type.match_indices(';').find_map(|(at, _)| {
        const NAME: &str = "boundary=";
        let parameter = content_type[at + 1..].trim_start_matches(is_js_whitespace);
        let name = parameter.get(..NAME.len())?;
        let value = &parameter[NAME.len()..];
        if !name.eq_ignore_ascii_case(NAME) {
            return None;
        }
        if let Some((value, _)) = value.strip_prefix('"').and_then(quoted_string) {
            return Some(value);
        }
        let end = value.find(|c| c == ';' || is_js_whitespace(c)).unwrap_or(value.len());
        (end > 0).then(|| value[..end].to_owned())
    })?;
    let value = value.trim_end_matches(is_js_whitespace);
    (!value.is_empty()).then(|| value.to_owned())
}

/// `decodeDispositionValue`.
fn disposition_value(raw: String) -> String {
    if !raw.contains('%') {
        return raw;
    }
    let value = raw.replace("%0D", "\r").replace("%0d", "\r");
    let value = value.replace("%0A", "\n").replace("%0a", "\n");
    value.replace("%22", "\"")
}

/// The value of `filename*=UTF-8''…`, which the runtime's own parser reads for
/// the TS code. <https://www.rfc-editor.org/rfc/rfc5987>
fn extended_value(raw: &str) -> Option<String> {
    let (charset, rest) = raw.split_once('\'')?;
    let (_language, value) = rest.split_once('\'')?;
    if !charset.eq_ignore_ascii_case("utf-8") {
        return None;
    }
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let digits = [bytes.next()?, bytes.next()?];
            let digits = std::str::from_utf8(&digits).ok()?;
            decoded.push(u8::from_str_radix(digits, 16).ok()?);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

struct Disposition {
    name: String,
    filename: Option<String>,
}

/// `parseContentDisposition`.
fn parse_disposition(value: &str) -> Option<Disposition> {
    let (kind, mut rest) = value.split_once(';')?;
    if !trim(kind).eq_ignore_ascii_case("form-data") {
        return None;
    }
    let (mut name, mut filename, mut extended_filename) = (None, None, None);
    loop {
        rest = rest.trim_start_matches([' ', '\t', ';']);
        let Some((parameter, after)) = rest.split_once('=') else {
            break;
        };
        let parameter = trim(parameter).to_lowercase();
        let raw;
        if let Some(quoted) = after.strip_prefix('"') {
            (raw, rest) = quoted_string(quoted)?;
        } else {
            let end = after.find(';').unwrap_or(after.len());
            raw = trim(&after[..end]).to_owned();
            rest = &after[end..];
        }
        match parameter.as_str() {
            "name" => name = Some(disposition_value(raw)),
            "filename" => filename = Some(disposition_value(raw)),
            "name*" => name = Some(extended_value(&raw)?),
            "filename*" => extended_filename = Some(extended_value(&raw)?),
            _ => {}
        }
    }
    Some(Disposition {
        name: name?,
        filename: extended_filename.or(filename),
    })
}

/// Whether a delimiter that ends at `at` is one, not the start of a longer
/// line.
fn ends_delimiter(bytes: &[u8], at: usize) -> bool {
    let rest = &bytes[at..];
    if rest.starts_with(b"--") {
        return true;
    }
    let padding = rest.iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count();
    let rest = &rest[padding..];
    rest.is_empty() || rest.starts_with(b"\n") || rest.starts_with(b"\r\n")
}

/// Where the body from `from` ends, and its delimiter.
fn next_delimiter(bytes: &[u8], delimiter: &memmem::Finder<'_>, from: usize) -> Option<(usize, usize)> {
    let mut cursor = from;
    loop {
        let hit = cursor + delimiter.find(bytes.get(cursor..)?)?;
        let after = hit + delimiter.needle().len();
        if hit > from && bytes[hit - 1] == b'\n' && ends_delimiter(bytes, after) {
            let has_cr = hit - 1 > from && bytes[hit - 2] == b'\r';
            return Some((if has_cr { hit - 2 } else { hit - 1 }, after));
        }
        cursor = hit + 1;
    }
}

fn first_delimiter(bytes: &[u8], delimiter: &memmem::Finder<'_>) -> Option<usize> {
    let mut hits = delimiter.find_iter(bytes);
    hits.find_map(|hit| {
        let after = hit + delimiter.needle().len();
        let starts_line = hit == 0 || bytes[hit - 1] == b'\n';
        (starts_line && ends_delimiter(bytes, after)).then_some(after)
    })
}

/// `parseMultipartZeroCopy`; `None` if the body is not what its type says.
pub fn parse_multipart(bytes: &Bytes, content_type: &str) -> Option<Vec<HttpMultipartPart>> {
    let delimiter = format!("--{}", boundary(content_type)?);
    let delimiter = memmem::Finder::new(&delimiter);
    let mut at = first_delimiter(bytes, &delimiter)?;
    let mut parts = Vec::new();
    while at < bytes.len() {
        if bytes[at..].starts_with(b"--") {
            return Some(parts);
        }
        // RFC 2046 allows padding between a delimiter and the end of its line.
        at += bytes[at..]
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        at += match &bytes[at..] {
            [b'\r', b'\n', ..] => 2,
            [b'\n', ..] => 1,
            _ => return None,
        };

        let (mut disposition, mut content_type) = (None, None);
        loop {
            let line = &bytes[at..at + memchr(b'\n', &bytes[at..])?];
            at += line.len() + 1;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                break;
            }
            let line = decode_lossy(line);
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = Some(trim(value).to_owned());
            match trim(name).to_lowercase().as_str() {
                "content-disposition" => disposition = value,
                "content-type" => content_type = value,
                _ => {}
            }
        }
        let Disposition { name, filename } = parse_disposition(&disposition?)?;
        let (end, after) = next_delimiter(bytes, &delimiter, at)?;
        let body = at..end;
        at = after;

        let file = |name: String, media_type: String| {
            PartValue::File(UploadedFile {
                name,
                media_type,
                content: FileContent::Bytes(bytes.slice(body.clone())),
            })
        };
        let is_textual = |kind: &String| MediaType::parse(kind).is_some_and(|kind| kind.is_textual());
        let value = match (filename, &content_type) {
            (Some(filename), kind) => file(filename, kind.clone().unwrap_or_else(|| "text/plain".to_owned())),
            (None, Some(kind)) if !is_textual(kind) => file(String::new(), kind.clone()),
            (None, kind) => match decode_strict(&bytes[body.clone()]) {
                Some(text) => PartValue::Text(text.to_owned()),
                None => file(
                    String::new(),
                    kind.clone().unwrap_or_else(|| "application/octet-stream".to_owned()),
                ),
            },
        };
        parts.push(HttpMultipartPart {
            name,
            value,
            content_type,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn describe(body: &str, content_type: &str) -> Option<Vec<String>> {
        let parts = parse_multipart(&Bytes::copy_from_slice(body.as_bytes()), content_type)?;
        let describe = |part: HttpMultipartPart| match part.value {
            PartValue::Text(text) => format!("{}={text}", part.name),
            PartValue::File(UploadedFile {
                name,
                media_type,
                content: FileContent::Bytes(bytes),
            }) => format!("{}=[{name}|{media_type}|{}]", part.name, decode_lossy(&bytes)),
            PartValue::File(_) => unreachable!("parsed files are slices"),
        };
        Some(parts.into_iter().map(describe).collect())
    }

    #[test]
    fn reads_fields_and_files() {
        let body = "preamble\r\n--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n--b  \r\n\
            content-disposition: form-data; name=image; filename=\"a%22\\\"b.png\"\r\nContent-Type: image/png\r\n\r\n\
            x\r\n--bc\r\n\r\n--b\r\nContent-Disposition: form-data; name=\"f\"; filename=old; filename*=UTF-8''%e4%bd%a0\r\n\r\n\
            \r\n--b\r\nContent-Disposition: form-data; name=blob\r\nContent-Type: audio/wav\r\n\r\nw\r\n--b--";
        let parts = describe(body, "multipart/form-data; Boundary=\"b\"").expect("a form");
        assert_eq!(
            parts,
            [
                "model=m",
                "image=[a\"\"b.png|image/png|x\r\n--bc\r\n]",
                "f=[你|text/plain|]",
                "blob=[|audio/wav|w]"
            ]
        );
    }

    #[test]
    fn refuses_what_is_no_form() {
        let kind = "multipart/form-data; boundary=b";
        assert_eq!(describe("--b--", kind), Some(Vec::new()));
        for body in [
            "",
            "--b",
            "--b\r\n\r\nx\r\n--b--",
            "--b\r\nContent-Disposition: form-data; name=a\r\n\r\nx",
            "--b\r\nContent-Disposition: form-data; name=\"a\r\n\r\nx\r\n--b--",
            "--b\r\nContent-Disposition: attachment; name=a\r\n\r\nx\r\n--b--",
            "--b\r\nContent-Disposition: form-data; name*=latin1''a\r\n\r\nx\r\n--b--",
        ] {
            assert_eq!(describe(body, kind), None, "{body}");
        }
        assert_eq!(describe("--b--", "multipart/form-data"), None);
    }
}
