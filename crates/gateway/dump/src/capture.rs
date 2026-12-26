//! The file of everything that went over the wire for one request. Port of
//! `gateway/dump/src/capture-frame.ts`: a line of JSON that describes the
//! capture, then the bytes of every body it mentions, in the order
//! [`CaptureFile::render_capture`] and [`CaptureFile::render_upstream`] read
//! them. Neither side holds more than a slice of a body.

use std::io::{self, BufRead, BufReader, Read, Write};

use anyhow::{Context as _, bail};
use floway_platform::FileStore;
use serde::{Deserialize, Serialize};

use crate::record::{HeaderLines, WriteBody, WriteCapture, WriteUpstream};
use crate::wire::{
    Encoding, choose_encoding, content_type_of, read_request_body, redact_sensitive_headers, render_body, write_json,
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FrameBody {
    encoding: Encoding,
    byte_length: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameRequest {
    url: String,
    method: String,
    headers: HeaderLines,
    body: FrameBody,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameResponse {
    body: FrameBody,
    complete: bool,
    error: Option<String>,
    status: i64,
    headers: HeaderLines,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FrameExchange {
    upstream_id: String,
    request: FrameRequest,
    response: Option<FrameResponse>,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameRawResponse {
    body: FrameBody,
    complete: bool,
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameCapture {
    exchanges: Vec<FrameExchange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    response: Option<FrameRawResponse>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum FrameUpstreamBody {
    #[serde(rename_all = "camelCase")]
    Stream {
        byte_length: u64,
    },
    Bytes {
        body: FrameBody,
    },
    None,
}

#[derive(Debug, Serialize, Deserialize)]
struct FrameUpstream {
    status: Option<i64>,
    headers: HeaderLines,
    body: FrameUpstreamBody,
}

/// `dumpCaptureFrameSchema`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    capture: FrameCapture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream: Option<FrameUpstream>,
}

/// The bodies of a frame, in the order of their descriptions.
#[derive(Default)]
struct Sections(Vec<(Box<dyn Read + Send>, u64)>);

impl Sections {
    fn add(&mut self, body: bytes::Bytes, content_type: &str) -> io::Result<FrameBody> {
        let byte_length = body.len() as u64;
        let encoding = choose_encoding(&mut &body[..], content_type)?;
        self.0.push((Box::new(io::Cursor::new(body)), byte_length));
        Ok(FrameBody { encoding, byte_length })
    }
}

/// `encodeCaptureFrame`.
pub(crate) fn write_capture(
    out: &mut dyn Write,
    capture: WriteCapture,
    response_content_type: &str,
    upstream: Option<WriteUpstream>,
    files: &FileStore,
) -> anyhow::Result<()> {
    let mut sections = Sections::default();

    let mut exchanges = Vec::with_capacity(capture.exchanges.len());
    for mut exchange in capture.exchanges {
        // A request body in files may have become unreadable since; the rest
        // of the exchange is still worth keeping.
        let content_type = content_type_of(&exchange.headers);
        let mut body = read_request_body(&exchange.body);
        let encoding = choose_encoding(&mut *body, content_type)
            .and_then(|encoding| io::copy(&mut body, &mut io::sink()).map(|_| encoding));
        let body = match encoding {
            Ok(encoding) => {
                let byte_length = exchange.body.content_length();
                sections.0.push((read_request_body(&exchange.body), byte_length));
                FrameBody { encoding, byte_length }
            }
            Err(error) => {
                exchange.error.get_or_insert_with(|| error.to_string());
                sections.add(bytes::Bytes::new(), content_type)?
            }
        };
        let request = FrameRequest {
            url: exchange.url,
            method: exchange.method,
            headers: exchange.headers,
            body,
        };
        let response = match exchange.response {
            Some(response) => Some(FrameResponse {
                body: sections.add(response.body, content_type_of(&response.headers))?,
                complete: response.complete,
                error: response.error,
                status: response.status.into(),
                headers: response.headers,
            }),
            None => None,
        };
        exchanges.push(FrameExchange {
            upstream_id: exchange.upstream_id,
            request,
            response,
            error: exchange.error,
        });
    }
    let response = match capture.response {
        Some(response) => Some(FrameRawResponse {
            body: sections.add(response.body, response_content_type)?,
            complete: response.complete,
            error: response.error,
        }),
        None => None,
    };

    let mut events = Vec::new();
    let upstream = match upstream {
        Some(upstream) => Some(FrameUpstream {
            body: match upstream.body {
                WriteBody::Stream(stream) => {
                    events = stream.into_json(files)?;
                    FrameUpstreamBody::Stream {
                        byte_length: events.iter().map(|text| text.len() as u64).sum(),
                    }
                }
                WriteBody::Bytes(body) => FrameUpstreamBody::Bytes {
                    body: sections.add(body, content_type_of(&upstream.headers))?,
                },
                WriteBody::None => FrameUpstreamBody::None,
            },
            status: upstream.status.map(i64::from),
            headers: upstream.headers,
        }),
        None => None,
    };

    let frame = Frame {
        capture: FrameCapture { exchanges, response },
        upstream,
    };
    write_json(out, &frame)?;
    out.write_all(b"\n")?;
    for (mut body, declared) in sections.0 {
        let written = io::copy(&mut body, out)?;
        if written != declared {
            bail!("dump capture body is {written} bytes but its header declares {declared}");
        }
    }
    for text in events {
        out.write_all(text.as_bytes())?;
    }
    Ok(())
}

/// A stored capture whose description was read.
pub(crate) struct CaptureFile {
    frame: Frame,
    bodies: BufReader<Box<dyn Read + Send>>,
    /// The only upstreams whose exchanges are shown; `None` for all.
    seen_upstreams: Option<Vec<String>>,
}

fn redacted(headers: &HeaderLines) -> HeaderLines {
    let mut headers = headers.clone();
    redact_sensitive_headers(&mut headers);
    headers
}

impl CaptureFile {
    /// `openCaptureFrame`.
    pub(crate) fn open(file: Box<dyn Read + Send>) -> anyhow::Result<Self> {
        let mut bodies = BufReader::with_capacity(64 * 1024, file);
        let mut line = Vec::new();
        bodies.read_until(b'\n', &mut line)?;
        if line.pop() != Some(b'\n') {
            bail!("dump capture frame is truncated");
        }
        let frame = serde_json::from_slice(&line).context("Invalid dump capture frame")?;
        Ok(Self {
            frame,
            bodies,
            seen_upstreams: None,
        })
    }

    /// Leaves out the exchanges with upstreams that are not among `seen`, and
    /// the view of the one that served the request unless `is_server_seen`.
    pub(crate) fn hide_others(&mut self, seen: &[String], is_server_seen: bool) {
        self.seen_upstreams = Some(seen.to_vec());
        if !is_server_seen {
            // Its bodies come last.
            self.frame.upstream = None;
        }
    }

    pub(crate) fn has_upstream(&self) -> bool {
        self.frame.upstream.is_some()
    }

    fn body(bodies: &mut impl Read, out: &mut dyn Write, body: FrameBody) -> anyhow::Result<()> {
        let mut section = bodies.take(body.byte_length);
        render_body(out, body.encoding, &mut section)?;
        if section.limit() > 0 {
            bail!("dump capture frame is truncated");
        }
        Ok(())
    }

    /// The JSON of `DumpCapture`.
    pub(crate) fn render_capture(&mut self, out: &mut dyn Write) -> anyhow::Result<()> {
        let Self {
            frame,
            bodies,
            seen_upstreams,
        } = self;
        out.write_all(br#"{"exchanges":["#)?;
        let mut is_first = true;
        for exchange in &frame.capture.exchanges {
            let is_seen = |seen: &Vec<String>| seen.contains(&exchange.upstream_id);
            if !seen_upstreams.as_ref().is_none_or(is_seen) {
                let answered = exchange.response.as_ref().map_or(0, |answer| answer.body.byte_length);
                let length = exchange.request.body.byte_length + answered;
                if io::copy(&mut bodies.take(length), &mut io::sink())? < length {
                    bail!("dump capture frame is truncated");
                }
                continue;
            }
            if !std::mem::take(&mut is_first) {
                out.write_all(b",")?;
            }
            let FrameRequest {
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
            Self::body(bodies, out, *body)?;
            out.write_all(br#"},"response":"#)?;
            match &exchange.response {
                None => out.write_all(b"null")?,
                Some(response) => {
                    out.write_all(br#"{"status":"#)?;
                    write_json(out, &response.status)?;
                    out.write_all(br#","headers":"#)?;
                    write_json(out, &redacted(&response.headers))?;
                    out.write_all(br#","body":"#)?;
                    Self::body(bodies, out, response.body)?;
                    Self::ending(out, response.complete, response.error.as_deref())?;
                }
            }
            out.write_all(br#","error":"#)?;
            write_json(out, &exchange.error)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"]")?;
        if let Some(response) = &frame.capture.response {
            out.write_all(br#","response":{"body":"#)?;
            Self::body(bodies, out, response.body)?;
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

    /// The JSON of `DumpUpstreamResponse`, after the capture.
    pub(crate) fn render_upstream(&mut self, out: &mut dyn Write) -> anyhow::Result<()> {
        let Self { frame, bodies, .. } = self;
        let upstream = frame
            .upstream
            .as_ref()
            .context("dump capture frame has no upstream view")?;
        out.write_all(br#"{"status":"#)?;
        write_json(out, &upstream.status)?;
        out.write_all(br#","headers":"#)?;
        write_json(out, &redacted(&upstream.headers))?;
        out.write_all(br#","body":"#)?;
        match &upstream.body {
            FrameUpstreamBody::Stream { byte_length } => {
                out.write_all(br#"{"type":"stream","events":"#)?;
                if io::copy(&mut bodies.take(*byte_length), out)? < *byte_length {
                    bail!("dump capture frame is truncated");
                }
                out.write_all(b"}")?;
            }
            FrameUpstreamBody::Bytes { body } => {
                out.write_all(br#"{"type":"bytes","body":"#)?;
                Self::body(bodies, out, *body)?;
                out.write_all(b"}")?;
            }
            FrameUpstreamBody::None => out.write_all(br#"{"type":"none"}"#)?,
        }
        out.write_all(b"}")?;
        Ok(())
    }
}
