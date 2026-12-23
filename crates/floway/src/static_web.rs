//! One origin for the gateway and the dashboard, ported from
//! `platforms/node/src/static-web.ts`. Gateway paths and every non-GET/HEAD
//! request reach the gateway router, including its 404s; everything else is a
//! dashboard asset or the SPA history fallback.
//!
//! Assets come from the bundle compiled into the binary, or from
//! `FLOWAY_WEB_DIST_DIR` on disk when the operator sets it, as on Node.
//!
//! Departures from the Node target, neither of which a browser can observe as
//! a functional difference:
//! - embedded assets have no modification time, so their entity-tag is derived
//!   from the content hash and no `Last-Modified` is sent;
//! - the 503 text for a binary built without the dashboard names this binary.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::response::{IntoResponse as _, Response};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use tower::ServiceExt as _;

use floway_gateway_contracts::is_gateway_path;
use floway_gateway_runtime::negotiate_content_encoding;
use floway_http::decode_uri_component;

pub(crate) struct EmbeddedAsset {
    pub path: &'static str,
    pub sha256: &'static str,
    pub len: usize,
    pub bytes: EmbeddedBytes,
}

#[allow(dead_code, reason = "a build without the dashboard embeds nothing")]
pub(crate) enum EmbeddedBytes {
    Raw(&'static [u8]),
    Brotli(&'static [u8]),
}

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

pub const STATIC_ASSET_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
const MIN_COMPRESS_BYTES: usize = 1024;
const STATIC_CONTENT_ENCODINGS: &[&str] = &["br", "gzip"];
/// Quality 5 balances ratio and latency for on-the-fly compression of disk
/// assets; embedded assets are kept as brotli of quality 11 by `build.rs`.
const BROTLI_STATIC_QUALITY: u32 = 5;
const BLOCKED_METADATA_FILES: &[&str] = &["_headers", "_redirects"];
const UNAVAILABLE: &str = "Dashboard assets are unavailable; this Floway binary was built without the web dashboard.";

struct FileType {
    content_type: &'static str,
    compressible: bool,
}

fn file_type_for(rel: &str) -> FileType {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    if base == "LICENSE" {
        return FileType {
            content_type: "text/plain; charset=utf-8",
            compressible: true,
        };
    }
    let ext = base
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    let (content_type, compressible) = match ext.as_str() {
        "css" => ("text/css; charset=utf-8", true),
        "html" => ("text/html; charset=utf-8", true),
        "ico" => ("image/x-icon", false),
        "js" => ("text/javascript; charset=utf-8", true),
        "json" | "map" => ("application/json; charset=utf-8", true),
        "png" => ("image/png", false),
        "svg" => ("image/svg+xml", true),
        "ttf" => ("font/ttf", true),
        "txt" => ("text/plain; charset=utf-8", true),
        "webp" => ("image/webp", false),
        "woff" => ("font/woff", false),
        "woff2" => ("font/woff2", false),
        _ => ("application/octet-stream", false),
    };
    FileType {
        content_type,
        compressible,
    }
}

/// Where dashboard files come from.
#[derive(Clone)]
pub enum AssetSource {
    Embedded,
    Directory(Arc<PathBuf>),
}

impl AssetSource {
    pub fn embedded_count() -> usize {
        WEB_ASSETS.len()
    }
}

struct Asset {
    len: usize,
    raw: Option<Bytes>,
    /// All there is of an embedded asset that compresses.
    br: Option<Bytes>,
    etag_basis: String,
    modified: Option<SystemTime>,
}

impl Asset {
    async fn unpacked(self) -> anyhow::Result<Bytes> {
        if let Some(raw) = self.raw {
            return Ok(raw);
        }
        let br = self.br.context("an asset without its bytes")?;
        Ok(tokio::task::spawn_blocking(move || -> std::io::Result<Bytes> {
            use std::io::Read as _;
            let mut raw = Vec::with_capacity(self.len);
            brotli::Decompressor::new(&br[..], 64 * 1024).read_to_end(&mut raw)?;
            Ok(Bytes::from(raw))
        })
        .await??)
    }
}

impl AssetSource {
    async fn get(&self, rel: &str) -> std::io::Result<Option<Asset>> {
        match self {
            Self::Embedded => Ok(WEB_ASSETS.binary_search_by(|asset| asset.path.cmp(rel)).ok().map(|i| {
                let asset = &WEB_ASSETS[i];
                let (raw, br) = match asset.bytes {
                    EmbeddedBytes::Raw(raw) => (Some(Bytes::from_static(raw)), None),
                    EmbeddedBytes::Brotli(br) => (None, Some(Bytes::from_static(br))),
                };
                Asset {
                    len: asset.len,
                    raw,
                    br,
                    etag_basis: format!("{:x}-{}", asset.len, &asset.sha256[..16]),
                    modified: None,
                }
            })),
            Self::Directory(root) => {
                // `rel` is POSIX-normalized; a backslash or drive colon would
                // let a Windows host resolve it outside the root.
                if rel.contains(['\\', ':']) {
                    return Ok(None);
                }
                let path = root.join(rel);
                let meta = match tokio::fs::metadata(&path).await {
                    Ok(meta) if meta.is_file() => meta,
                    Ok(_) => return Ok(None),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => return Err(err),
                };
                let raw = match tokio::fs::read(&path).await {
                    Ok(raw) => Bytes::from(raw),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => return Err(err),
                };
                let modified = meta.modified()?;
                let modified_ms = modified.duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                Ok(Some(Asset {
                    len: raw.len(),
                    raw: Some(raw),
                    br: None,
                    etag_basis: format!("{:x}-{:x}", meta.len(), modified_ms),
                    modified: Some(modified),
                }))
            }
        }
    }
}

/// Wraps the gateway router with dashboard serving.
pub fn with_static_web(gateway: Router, source: AssetSource) -> Router {
    Router::new().fallback(move |request: Request| {
        let gateway = gateway.clone();
        let source = source.clone();
        async move {
            let path = request.uri().path().to_owned();
            if is_gateway_path(&path) || (request.method() != Method::GET && request.method() != Method::HEAD) {
                return gateway.oneshot(request).await.into_response();
            }
            match serve(&source, &path, request.method(), request.headers()).await {
                Ok(response) => response,
                Err(err) => {
                    tracing::error!(error = ?err, path, "serving dashboard asset failed");
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:?}")).into_response()
                }
            }
        }
    })
}

fn text(status: StatusCode, body: &'static str) -> Response {
    // `new Response(string)` in the Node target.
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain;charset=UTF-8"),
    );
    response
}

/// A refusal that nothing between here and the browser may keep: the file can
/// be there after the next deployment.
fn uncached(status: StatusCode, body: &'static str) -> Response {
    let mut response = text(status, body);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn serve(source: &AssetSource, pathname: &str, method: &Method, headers: &HeaderMap) -> anyhow::Result<Response> {
    let Some(decoded) = decode_uri_component(pathname) else {
        return Ok(uncached(StatusCode::BAD_REQUEST, "Malformed URL path"));
    };
    let Some(rel) = resolve_relative(&decoded) else {
        return Ok(uncached(StatusCode::NOT_FOUND, "Not found"));
    };
    if BLOCKED_METADATA_FILES.contains(&rel.to_lowercase().as_str()) {
        return Ok(uncached(StatusCode::NOT_FOUND, "Not found"));
    }

    let is_static_asset = rel.starts_with("assets/");
    if !rel.is_empty()
        && let Some(asset) = source.get(&rel).await?
    {
        return respond(&rel, asset, method, headers, is_static_asset).await;
    }
    if is_static_asset || decoded.starts_with("/assets/") {
        return Ok(uncached(StatusCode::NOT_FOUND, "Not found"));
    }
    match source.get("index.html").await? {
        Some(index) => respond("index.html", index, method, headers, false).await,
        None => Ok(text(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)),
    }
}

async fn respond(
    rel: &str,
    asset: Asset,
    method: &Method,
    headers: &HeaderMap,
    immutable: bool,
) -> anyhow::Result<Response> {
    let file_type = file_type_for(rel);
    let can_compress = file_type.compressible && asset.len >= MIN_COMPRESS_BYTES;
    let accept = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok());
    let encoding = if can_compress {
        negotiate_content_encoding(accept, STATIC_CONTENT_ENCODINGS)
    } else {
        None
    };
    let etag = match encoding {
        Some(encoding) => format!("W/\"{}-{encoding}\"", asset.etag_basis),
        None => format!("W/\"{}\"", asset.etag_basis),
    };

    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, file_type.content_type)
        .header(
            header::CACHE_CONTROL,
            if immutable {
                STATIC_ASSET_CACHE_CONTROL
            } else {
                "no-cache"
            },
        )
        .header(header::ETAG, &etag);
    if let Some(modified) = asset.modified {
        builder = builder.header(header::LAST_MODIFIED, http_date(modified));
    }
    if can_compress {
        builder = builder.header(header::VARY, "Accept-Encoding");
    }
    if let Some(encoding) = encoding {
        builder = builder.header(header::CONTENT_ENCODING, encoding);
    }

    if is_not_modified(headers, &etag, asset.modified) {
        return Ok(builder.status(StatusCode::NOT_MODIFIED).body(Body::empty())?);
    }

    let body = match encoding {
        None => asset.unpacked().await?,
        Some("br") => match asset.br {
            Some(bytes) => bytes,
            None => compress(asset.unpacked().await?, Coding::Brotli).await?,
        },
        Some(_) => compress(asset.unpacked().await?, Coding::Gzip).await?,
    };
    builder = builder.header(header::CONTENT_LENGTH, body.len());
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(body)
    };
    Ok(builder.body(body)?)
}

enum Coding {
    Brotli,
    Gzip,
}

async fn compress(raw: Bytes, coding: Coding) -> anyhow::Result<Bytes> {
    use std::io::Write as _;
    Ok(tokio::task::spawn_blocking(move || -> std::io::Result<Bytes> {
        match coding {
            Coding::Brotli => {
                let mut out = Vec::new();
                {
                    let mut writer = brotli::CompressorWriter::new(&mut out, 64 * 1024, BROTLI_STATIC_QUALITY, 22);
                    writer.write_all(&raw)?;
                    writer.flush()?;
                }
                Ok(Bytes::from(out))
            }
            Coding::Gzip => {
                let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(&raw)?;
                Ok(Bytes::from(encoder.finish()?))
            }
        }
    })
    .await??)
}

/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-13.1.2>, weak comparison.
fn etag_matches(condition: &str, etag: &str) -> bool {
    let strip = |tag: &str| tag.strip_prefix("W/").unwrap_or(tag).to_owned();
    let etag = strip(etag);
    condition.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || strip(candidate) == etag
    })
}

fn is_not_modified(headers: &HeaderMap, etag: &str, modified: Option<SystemTime>) -> bool {
    if let Some(condition) = headers.get(header::IF_NONE_MATCH) {
        return condition.to_str().is_ok_and(|condition| etag_matches(condition, etag));
    }
    let (Some(modified), Some(since)) = (modified, headers.get(header::IF_MODIFIED_SINCE)) else {
        return false;
    };
    let Some(since) = since.to_str().ok().and_then(parse_http_date) else {
        return false;
    };
    let modified_secs = modified.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    modified_secs <= since
}

/// `relative(root, resolve(root, '.' + pathname))` under POSIX path rules,
/// with the escape check of the Node target: `None` when the path climbs out
/// of the dashboard root.
fn resolve_relative(pathname: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for segment in pathname.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn http_date(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[(days % 7) as usize],
        day,
        MONTHS[(month - 1) as usize],
        year,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Parses an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix seconds.
fn parse_http_date(value: &str) -> Option<u64> {
    let rest = value.trim().split_once(", ")?.1;
    let mut fields = rest.split(' ');
    let day: i64 = fields.next()?.parse().ok()?;
    let month_name = fields.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == month_name)? as i64
        + 1;
    let year: i64 = fields.next()?.parse().ok()?;
    let mut hms = fields.next()?.split(':');
    let h: i64 = hms.next()?.parse().ok()?;
    let m: i64 = hms.next()?.parse().ok()?;
    let s: i64 = hms.next()?.parse().ok()?;
    if fields.next()? != "GMT" {
        return None;
    }
    let days = days_from_civil(year, month, day);
    u64::try_from(days * 86_400 + h * 3600 + m * 60 + s).ok()
}

// Howard Hinnant's civil-date algorithms.
// <https://howardhinnant.github.io/date_algorithms.html>
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::routing::get;

    fn temp_dist() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("floway-static-test-{}-{}", std::process::id(), rand_suffix()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html><title>Floway</title>").unwrap();
        std::fs::write(dir.join("assets/app.js"), "console.log(1);".repeat(200)).unwrap();
        std::fs::write(dir.join("_headers"), "/assets/*").unwrap();
        dir
    }

    fn rand_suffix() -> u128 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    }

    fn app(dir: &std::path::Path) -> Router {
        let gateway = Router::new().route("/api/health", get(|| async { "gateway" }));
        with_static_web(gateway, AssetSource::Directory(Arc::new(dir.to_path_buf())))
    }

    async fn call(app: &Router, method: Method, uri: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Bytes) {
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        (status, headers, to_bytes(res.into_body(), usize::MAX).await.unwrap())
    }

    #[tokio::test]
    async fn routes_gateway_assets_and_spa_fallback() {
        let dir = temp_dist();
        let app = app(&dir);

        let (status, _, body) = call(&app, Method::GET, "/api/health", &[]).await;
        assert_eq!((status, &body[..]), (StatusCode::OK, &b"gateway"[..]));

        let (status, headers, _) = call(&app, Method::GET, "/assets/app.js", &[("accept-encoding", "gzip, br")]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], STATIC_ASSET_CACHE_CONTROL);
        assert_eq!(headers["content-encoding"], "br");
        assert_eq!(headers["vary"], "Accept-Encoding");

        let (status, headers, body) = call(&app, Method::GET, "/settings/users", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-cache");
        assert!(body.starts_with(b"<!doctype html>"));

        let (status, _, _) = call(&app, Method::GET, "/assets/missing.js", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = call(&app, Method::GET, "/_headers", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = call(&app, Method::GET, "/%E0%A4%A", &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(&app, Method::GET, "/..%2F..%2Fsecret", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, headers, _) = call(&app, Method::GET, "/assets/app.js", &[]).await;
        let etag = headers["etag"].to_str().unwrap().to_owned();
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = call(&app, Method::GET, "/assets/app.js", &[("if-none-match", &etag)]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);

        let (status, headers, body) = call(&app, Method::HEAD, "/index.html", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
        assert!(headers.contains_key("content-length"));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn http_dates_round_trip() {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(784_111_777);
        assert_eq!(http_date(t), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
    }

    #[tokio::test]
    async fn embedded_assets_unpack_to_their_files() {
        for asset in WEB_ASSETS {
            let found = AssetSource::Embedded.get(asset.path).await.unwrap().unwrap();
            let raw = found.unpacked().await.unwrap();
            assert_eq!(raw.len(), asset.len, "{}", asset.path);
            assert_eq!(floway_platform::sha256_hex(&raw), asset.sha256, "{}", asset.path);
        }
    }

    #[test]
    fn embedded_assets_are_sorted_for_lookup() {
        assert!(WEB_ASSETS.windows(2).all(|w| w[0].path < w[1].path));
    }
}
