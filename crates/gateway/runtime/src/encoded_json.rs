//! JSON answers in the coding the client prefers. Port of
//! `encodedJsonResponse` in `gateway/runtime/src/encoded-json-response.ts` with
//! the encoders of `libs/platform/src/http-content-encoders.ts` and
//! `platforms/node/src/http-content-encoders.ts`.

use anyhow::Context as _;
use axum::body::Body;
use axum::response::Response;
use floway_platform::gzip::{deflate_bytes, gzip_bytes};
use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, VARY};
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::content_encoding::negotiate_content_encoding;
use crate::headers::header_text;

/// Ordered by compression ratio and encode latency on repetitive catalog JSON.
const ENCODINGS: &[&str] = &["zstd", "br", "gzip", "deflate"];

/// Quality 4 keeps dynamic JSON in the single-digit millisecond range while
/// staying close to Brotli's best ratio; 11 is for static assets.
const BROTLI_DYNAMIC_QUALITY: i32 = 4;

fn append_vary(headers: &mut HeaderMap, token: &str) {
    let value = match header_text(headers, VARY.as_str()) {
        Some(current) if !current.is_empty() => {
            let listed = |wanted: &str| {
                current
                    .split(',')
                    .any(|entry| entry.trim().eq_ignore_ascii_case(wanted))
            };
            if listed("*") || listed(token) {
                return;
            }
            format!("{current}, {token}")
        }
        _ => token.to_owned(),
    };
    headers.insert(
        VARY,
        HeaderValue::from_str(&value).expect("a joined header value is one"),
    );
}

fn encode(json: &[u8], coding: &str) -> std::io::Result<Vec<u8>> {
    match coding {
        "zstd" => zstd::bulk::compress(json, zstd::DEFAULT_COMPRESSION_LEVEL),
        "gzip" => gzip_bytes(json),
        "deflate" => deflate_bytes(json),
        _ => {
            let params = brotli::enc::BrotliEncoderParams {
                quality: BROTLI_DYNAMIC_QUALITY,
                size_hint: json.len(),
                ..Default::default()
            };
            let mut encoded = Vec::with_capacity(json.len() / 4);
            brotli::BrotliCompress(&mut &json[..], &mut encoded, &params)?;
            Ok(encoded)
        }
    }
}

/// `json` as an answer with `status` and `headers`, in the coding the
/// request's `Accept-Encoding` prefers. The content type is JSON unless
/// `headers` name another.
pub async fn encoded_json_response(
    request_headers: &HeaderMap,
    json: Vec<u8>,
    status: StatusCode,
    mut headers: HeaderMap,
) -> anyhow::Result<Response> {
    headers
        .entry(CONTENT_TYPE)
        .or_insert(HeaderValue::from_static("application/json"));
    append_vary(&mut headers, "Accept-Encoding");

    let accepted = header_text(request_headers, ACCEPT_ENCODING.as_str());
    let coding = if json.is_empty() {
        None
    } else {
        negotiate_content_encoding(accepted.as_deref(), ENCODINGS)
    };
    let body = match coding {
        Some(coding) => {
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static(coding));
            tokio::task::spawn_blocking(move || encode(&json, coding))
                .await
                .context("Response encoding task failed")??
        }
        None => json,
    };
    headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));

    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use floway_platform::gzip::{gunzip_bytes, inflate_bytes};
    use http_body_util::BodyExt as _;

    async fn answer(accept: Option<&str>, headers: HeaderMap) -> (HeaderMap, Vec<u8>) {
        let mut request = HeaderMap::new();
        if let Some(accept) = accept {
            request.insert(ACCEPT_ENCODING, accept.parse().unwrap());
        }
        let json = format!("[{}0]", "\"model\",".repeat(500)).into_bytes();
        let response = encoded_json_response(&request, json, StatusCode::CREATED, headers)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes().to_vec();
        assert_eq!(parts.headers[CONTENT_LENGTH], body.len().to_string());
        (parts.headers, body)
    }

    #[tokio::test]
    async fn writes_every_coding() {
        let (headers, plain) = answer(None, HeaderMap::new()).await;
        assert_eq!(headers[CONTENT_TYPE], "application/json");
        assert_eq!(headers[VARY], "Accept-Encoding");
        assert!(!headers.contains_key(CONTENT_ENCODING));

        let (headers, zstd) = answer(Some("gzip, br, zstd"), HeaderMap::new()).await;
        assert_eq!(headers[CONTENT_ENCODING], "zstd");
        assert_eq!(zstd::decode_all(&zstd[..]).unwrap(), plain);

        let (headers, br) = answer(Some("gzip, br"), HeaderMap::new()).await;
        assert_eq!(headers[CONTENT_ENCODING], "br");
        let mut decoded = Vec::new();
        brotli::BrotliDecompress(&mut &br[..], &mut decoded).unwrap();
        assert_eq!(decoded, plain);

        let (headers, gzip) = answer(Some("deflate, x-gzip"), HeaderMap::new()).await;
        assert_eq!(headers[CONTENT_ENCODING], "gzip");
        assert_eq!(gunzip_bytes(&gzip).unwrap(), plain);

        let (headers, deflate) = answer(Some("deflate"), HeaderMap::new()).await;
        assert_eq!(headers[CONTENT_ENCODING], "deflate");
        assert_eq!(inflate_bytes(&deflate).unwrap(), plain);
    }

    #[tokio::test]
    async fn keeps_the_headers_it_is_given() {
        for (vary, expected) in [
            ("Origin", "Origin, Accept-Encoding"),
            ("origin, accept-encoding", "origin, accept-encoding"),
            ("*", "*"),
        ] {
            let given = HeaderMap::from_iter([
                (VARY, vary.parse().unwrap()),
                (CONTENT_TYPE, "application/x".parse().unwrap()),
            ]);
            let (headers, _) = answer(None, given).await;
            assert_eq!(headers[VARY], expected);
            assert_eq!(headers[CONTENT_TYPE], "application/x");
        }
    }
}
