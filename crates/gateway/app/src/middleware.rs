//! What `gateway/control-plane/src/index.ts` puts around every route:
//! `logger()` and `cors()` of Hono.
//!
//! <https://github.com/honojs/hono/blob/main/src/middleware/logger/index.ts>
//! <https://github.com/honojs/hono/blob/main/src/middleware/cors/index.ts>

use std::io::Write as _;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_REQUEST_HEADERS, ALLOW, VARY,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

const ANY: HeaderValue = HeaderValue::from_static("*");
const ALLOWED_METHODS: HeaderValue = HeaderValue::from_static("GET,HEAD,PUT,POST,DELETE,PATCH,QUERY");

/// Marks the answer to a request that no route takes.
#[derive(Clone, Copy)]
pub struct Unmatched;

/// axum tells the methods a path takes to whoever uses another one, also to
/// those without credentials.
pub async fn hide_methods(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.extensions().get::<Unmatched>().is_some() {
        response.headers_mut().remove(ALLOW);
    }
    response
}

/// Lets pages of any origin call the gateway, and answers their preflights.
pub async fn cors(request: Request, next: Next) -> Response {
    if request.method() != Method::OPTIONS {
        let mut response = next.run(request).await;
        response.headers_mut().insert(ACCESS_CONTROL_ALLOW_ORIGIN, ANY);
        return response;
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, ANY);
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, ALLOWED_METHODS);
    let asked = request.headers().get(ACCESS_CONTROL_REQUEST_HEADERS);
    if let Some(allowed) = asked.and_then(allowed_headers) {
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, allowed);
        headers.insert(VARY, HeaderValue::from_static("Access-Control-Request-Headers"));
    }
    response
}

/// Those a preflight asks for.
fn allowed_headers(asked: &HeaderValue) -> Option<HeaderValue> {
    let names: Vec<&[u8]> = asked.as_bytes().split(|&b| b == b',').map(<[u8]>::trim_ascii).collect();
    let names = names.join(&b","[..]);
    if names.is_empty() {
        return None;
    }
    HeaderValue::from_bytes(&names).ok()
}

/// A line on stdout for each request and one for each answer.
pub async fn access_log(request: Request, next: Next) -> Response {
    let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
    let mut line = AnswerLine::new(format!("{} {path}", request.method()), print_line);
    let response = next.run(request).await;
    line.status = response.status();
    response
}

/// Written when it is dropped: the work for a client that leaves before its
/// answer is dropped as well, and does not come to its end.
struct AnswerLine {
    what: String,
    started: Instant,
    status: StatusCode,
    print: fn(&str),
}

impl AnswerLine {
    fn new(what: String, print: fn(&str)) -> Self {
        print(&format!("<-- {what}"));
        let client_closed_request = StatusCode::from_u16(499).expect("three digits");
        Self {
            what,
            started: Instant::now(),
            status: client_closed_request,
            print,
        }
    }
}

impl Drop for AnswerLine {
    fn drop(&mut self) {
        static COLORS: LazyLock<bool> = LazyLock::new(|| std::env::var_os("NO_COLOR").is_none());
        let status = colored(self.status, *COLORS);
        (self.print)(&format!(
            "--> {} {status} {}",
            self.what,
            elapsed(self.started.elapsed())
        ));
    }
}

/// A server whose stdout is gone still serves.
fn print_line(line: &str) {
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

fn colored(status: StatusCode, colors: bool) -> String {
    let color = match status.as_u16() / 100 {
        5 => 31,
        4 => 33,
        3 => 36,
        2 => 32,
        _ => return status.as_str().to_owned(),
    };
    if colors {
        format!("\x1b[{color}m{}\x1b[0m", status.as_str())
    } else {
        status.as_str().to_owned()
    }
}

fn elapsed(time: Duration) -> String {
    let ms = time.as_millis();
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let digits = ((ms + 500) / 1000).to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!("{grouped}s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_times_as_hono_does() {
        let written = |ms| elapsed(Duration::from_millis(ms));
        assert_eq!(written(0), "0ms");
        assert_eq!(written(999), "999ms");
        assert_eq!(written(1499), "1s");
        assert_eq!(written(1500), "2s");
        assert_eq!(written(1_234_567_000), "1,234,567s");
    }

    #[test]
    fn colors_a_status_by_its_class() {
        assert_eq!(colored(StatusCode::OK, true), "\x1b[32m200\x1b[0m");
        assert_eq!(colored(StatusCode::BAD_GATEWAY, true), "\x1b[31m502\x1b[0m");
        assert_eq!(colored(StatusCode::SWITCHING_PROTOCOLS, true), "101");
        assert_eq!(colored(StatusCode::NOT_FOUND, false), "404");
    }

    #[tokio::test]
    async fn writes_a_line_for_each_end_of_a_request() {
        static LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let print: fn(&str) = |line| LINES.lock().unwrap().push(line.to_owned());
        let request = |status: Option<StatusCode>| async move {
            let mut line = AnswerLine::new("GET /".to_owned(), print);
            line.status = match status {
                Some(status) => status,
                None => std::future::pending().await,
            };
        };
        request(Some(StatusCode::OK)).await;
        let left = tokio::time::timeout(Duration::from_millis(5), request(None)).await;
        assert!(left.is_err());

        let lines = LINES.lock().unwrap();
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(
            lines[1].starts_with("--> GET / ") && lines[1].contains("200"),
            "{lines:?}"
        );
        assert_eq!(lines[2], "<-- GET /");
        assert!(
            lines[3].starts_with("--> GET / ") && lines[3].contains("499"),
            "{lines:?}"
        );
    }

    #[test]
    fn allows_the_headers_a_preflight_names() {
        let allowed = |asked: &str| allowed_headers(&HeaderValue::from_str(asked).unwrap());
        assert_eq!(allowed("x-a , x-b").unwrap(), "x-a,x-b");
        assert_eq!(allowed(" "), None);
    }
}
