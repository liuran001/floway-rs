//! The file of everything that went over the wire for one request: a JSON
//! document in which a large body is the name of a file of its own. Port of
//! `dumpStoredCaptureSchema` in `gateway/contracts/src/dump-schemas.ts` and of
//! what `dump-store.ts` and `record-wire.ts` make of it.

use std::io::Write;

use anyhow::anyhow;
use bytes::Bytes;
use floway_platform::FileStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::record::{HeaderLines, WriteBody, WriteCapture, WriteUpstream};
use crate::spill::CapturedBody;
use crate::store::{Blobs, open_body};
use crate::wire::{Encoding, content_type_of, redact_sensitive_headers, render_body, write_json};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InlineBody {
    encoding: Encoding,
    data: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BlobBody {
    file_key: String,
    encoding: Encoding,
}

/// `storedCaptureBodySchema`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum StoredBody {
    Inline(InlineBody),
    Blob(BlobBody),
}

impl StoredBody {
    /// `encodeInlineDumpBody`.
    pub(crate) fn inline(body: Bytes, encoding: Encoding) -> Self {
        let data = match encoding {
            Encoding::Utf8 => String::from_utf8(body.into()).expect("the bytes are text"),
            Encoding::Base64 => floway_json::encode_base64(&body),
        };
        Self::Inline(InlineBody { encoding, data })
    }

    pub(crate) fn blob(file_key: String, encoding: Encoding) -> Self {
        Self::Blob(BlobBody { file_key, encoding })
    }

    /// The JSON of a `DumpBody`.
    fn render(&self, out: &mut dyn Write, files: &FileStore) -> anyhow::Result<()> {
        match self {
            Self::Inline(body) => write_json(out, body),
            Self::Blob(body) => render_body(out, body.encoding, &mut *open_body(files, &body.file_key)?),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRequest {
    url: String,
    method: String,
    headers: HeaderLines,
    body: StoredBody,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredResponse {
    body: StoredBody,
    complete: bool,
    error: Option<String>,
    status: i64,
    headers: HeaderLines,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredExchange {
    upstream_id: String,
    request: StoredRequest,
    response: Option<StoredResponse>,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRawResponse {
    body: StoredBody,
    complete: bool,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCapture {
    exchanges: Vec<StoredExchange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response: Option<StoredRawResponse>,
}

/// serde's own tagged enums do not keep the numbers of `events`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypedBody {
    #[serde(rename = "type")]
    kind: String,
    events: Option<Vec<Value>>,
    body: Option<StoredBody>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "TypedBody")]
enum StoredUpstreamBody {
    Stream(Vec<Value>),
    Bytes(StoredBody),
    None,
}

impl TryFrom<TypedBody> for StoredUpstreamBody {
    type Error = String;

    fn try_from(body: TypedBody) -> Result<Self, String> {
        match (body.kind.as_str(), body.events, body.body) {
            ("stream", Some(events), None) => Ok(Self::Stream(events)),
            ("bytes", None, Some(body)) => Ok(Self::Bytes(body)),
            ("none", None, None) => Ok(Self::None),
            _ => Err(format!("no upstream body of type {} is like this", body.kind)),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredUpstream {
    status: Option<i64>,
    headers: HeaderLines,
    body: StoredUpstreamBody,
}

enum EncodedBody {
    Events(Vec<String>),
    Bytes(StoredBody),
    None,
}

struct EncodedUpstream {
    status: Option<u16>,
    headers: HeaderLines,
    body: EncodedBody,
}

/// A capture whose large bodies are in their files.
pub(crate) struct EncodedCapture {
    capture: StoredCapture,
    upstream: Option<EncodedUpstream>,
}

impl EncodedCapture {
    pub(crate) fn new(
        capture: WriteCapture,
        response_content_type: &str,
        upstream: Option<WriteUpstream>,
        files: &FileStore,
        blobs: &mut Blobs<'_>,
    ) -> anyhow::Result<Self> {
        let mut exchanges = Vec::with_capacity(capture.exchanges.len());
        for exchange in capture.exchanges {
            let request = StoredRequest {
                url: exchange.url,
                method: exchange.method,
                body: blobs.store(exchange.body, content_type_of(&exchange.headers))?,
                headers: exchange.headers,
            };
            let response = match exchange.response {
                Some(response) => Some(StoredResponse {
                    body: blobs.store(response.body, content_type_of(&response.headers))?,
                    complete: response.complete,
                    error: response.error,
                    status: response.status.into(),
                    headers: response.headers,
                }),
                None => None,
            };
            exchanges.push(StoredExchange {
                upstream_id: exchange.upstream_id,
                request,
                response,
                error: exchange.error,
            });
        }
        let response = match capture.response {
            Some(response) => Some(StoredRawResponse {
                body: blobs.store(CapturedBody::Bytes(response.body), response_content_type)?,
                complete: response.complete,
                error: response.error,
            }),
            None => None,
        };
        let upstream = match upstream {
            Some(upstream) => Some(EncodedUpstream {
                status: upstream.status,
                body: match upstream.body {
                    WriteBody::Stream(events) => EncodedBody::Events(events.into_json(files)?),
                    WriteBody::Bytes(body) => {
                        EncodedBody::Bytes(blobs.store(body, content_type_of(&upstream.headers))?)
                    }
                    WriteBody::None => EncodedBody::None,
                },
                headers: upstream.headers,
            }),
            None => None,
        };
        Ok(Self {
            capture: StoredCapture { exchanges, response },
            upstream,
        })
    }

    pub(crate) fn write(&self, out: &mut dyn Write) -> anyhow::Result<()> {
        out.write_all(br#"{"capture":"#)?;
        write_json(out, &self.capture)?;
        if let Some(upstream) = &self.upstream {
            out.write_all(br#","upstream":{"status":"#)?;
            write_json(out, &upstream.status)?;
            out.write_all(br#","headers":"#)?;
            write_json(out, &upstream.headers)?;
            out.write_all(br#","body":"#)?;
            match &upstream.body {
                EncodedBody::Events(texts) => {
                    out.write_all(br#"{"type":"stream","events":"#)?;
                    for text in texts {
                        out.write_all(text.as_bytes())?;
                    }
                }
                EncodedBody::Bytes(body) => {
                    out.write_all(br#"{"type":"bytes","body":"#)?;
                    write_json(out, body)?;
                }
                EncodedBody::None => out.write_all(br#"{"type":"none""#)?,
            }
            out.write_all(b"}}")?;
        }
        out.write_all(b"}")?;
        Ok(())
    }
}

/// `dumpStoredCaptureSchema`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CaptureFile {
    capture: StoredCapture,
    #[serde(default)]
    upstream: Option<StoredUpstream>,
}

fn redacted(headers: &HeaderLines) -> HeaderLines {
    let mut headers = headers.clone();
    redact_sensitive_headers(&mut headers);
    headers
}

impl CaptureFile {
    /// `decodeStoredCapture`.
    pub(crate) fn parse(text: &str, context: &str) -> anyhow::Result<Self> {
        floway_json::parse_as_js(text)
            .and_then(serde_json::from_value)
            .map_err(|error| {
                let detail = format!("Invalid {context}: {error}");
                anyhow!(error).context(detail)
            })
    }

    /// Leaves out the exchanges with upstreams that are not among `seen`, and
    /// the view of the one that served the request unless `is_server_seen`.
    pub(crate) fn hide_others(&mut self, seen: &[String], is_server_seen: bool) {
        let is_seen = |exchange: &StoredExchange| seen.contains(&exchange.upstream_id);
        self.capture.exchanges.retain(is_seen);
        if !is_server_seen {
            self.upstream = None;
        }
    }

    pub(crate) fn upstream(&self) -> Option<&StoredUpstream> {
        self.upstream.as_ref()
    }

    /// The JSON of `DumpCapture`.
    pub(crate) fn render_capture(&self, out: &mut dyn Write, files: &FileStore) -> anyhow::Result<()> {
        out.write_all(br#"{"exchanges":["#)?;
        for (at, exchange) in self.capture.exchanges.iter().enumerate() {
            if at > 0 {
                out.write_all(b",")?;
            }
            let StoredRequest {
                url,
                method,
                headers,
                body,
            } = &exchange.request;
            out.write_all(br#"{"upstreamId":"#)?;
            write_json(out, &exchange.upstream_id)?;
            out.write_all(br#","request":{"url":"#)?;
            write_json(out, url)?;
            out.write_all(br#","method":"#)?;
            write_json(out, method)?;
            out.write_all(br#","headers":"#)?;
            write_json(out, &redacted(headers))?;
            out.write_all(br#","body":"#)?;
            body.render(out, files)?;
            out.write_all(br#"},"response":"#)?;
            match &exchange.response {
                None => out.write_all(b"null")?,
                Some(response) => {
                    out.write_all(br#"{"status":"#)?;
                    write_json(out, &response.status)?;
                    out.write_all(br#","headers":"#)?;
                    write_json(out, &redacted(&response.headers))?;
                    out.write_all(br#","body":"#)?;
                    response.body.render(out, files)?;
                    Self::ending(out, response.complete, response.error.as_deref())?;
                }
            }
            out.write_all(br#","error":"#)?;
            write_json(out, &exchange.error)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"]")?;
        if let Some(response) = &self.capture.response {
            out.write_all(br#","response":{"body":"#)?;
            response.body.render(out, files)?;
            Self::ending(out, response.complete, response.error.as_deref())?;
        }
        out.write_all(b"}")?;
        Ok(())
    }

    fn ending(out: &mut dyn Write, complete: bool, error: Option<&str>) -> anyhow::Result<()> {
        out.write_all(br#","complete":"#)?;
        write_json(out, &complete)?;
        out.write_all(br#","error":"#)?;
        write_json(out, &error)?;
        out.write_all(b"}")?;
        Ok(())
    }
}

impl StoredUpstream {
    /// The JSON of `DumpUpstreamResponse`.
    pub(crate) fn render(&self, out: &mut dyn Write, files: &FileStore) -> anyhow::Result<()> {
        out.write_all(br#"{"status":"#)?;
        write_json(out, &self.status)?;
        out.write_all(br#","headers":"#)?;
        write_json(out, &redacted(&self.headers))?;
        out.write_all(br#","body":"#)?;
        match &self.body {
            StoredUpstreamBody::Stream(events) => {
                out.write_all(br#"{"type":"stream","events":"#)?;
                write_json(out, events)?;
            }
            StoredUpstreamBody::Bytes(body) => {
                out.write_all(br#"{"type":"bytes","body":"#)?;
                body.render(out, files)?;
            }
            StoredUpstreamBody::None => out.write_all(br#"{"type":"none""#)?,
        }
        out.write_all(b"}}")?;
        Ok(())
    }
}
