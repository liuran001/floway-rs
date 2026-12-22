//! What Node's own `fetch` did for upstreams that ask for it, against a server
//! on this machine.

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_http::{
    BodyStream, FetchRequest, Fetcher, HttpError, PooledFetcher, ReplayableBody, RequestBody, find_body_source_error,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Serves the answers in turn, each to one request, on as many connections as
/// the client opens; keeps the requests and counts the connections.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    connections: Arc<Mutex<usize>>,
}

async fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut text = Vec::new();
    loop {
        let head = text.windows(4).position(|end| end == b"\r\n\r\n");
        if let Some(head) = head {
            let request = String::from_utf8_lossy(&text).to_lowercase();
            let length = request.split("content-length: ").nth(1);
            let length = length.map_or(0, |rest| rest.split("\r\n").next().unwrap().parse().unwrap());
            if text.len() >= head + 4 + length {
                return Some(String::from_utf8(text).unwrap());
            }
        }
        match stream.read_buf(&mut text).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

async fn serve(answers: Vec<String>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answers = Arc::new(Mutex::new(answers));
    let (requests, connections) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0)));
    let server = Server {
        url,
        requests: requests.clone(),
        connections: connections.clone(),
    };
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            *connections.lock().unwrap() += 1;
            let (answers, requests) = (answers.clone(), requests.clone());
            tokio::spawn(async move {
                while let Some(request) = read_request(&mut stream).await {
                    requests.lock().unwrap().push(request);
                    let answer = answers.lock().unwrap().remove(0);
                    stream.write_all(answer.as_bytes()).await.unwrap();
                    if answer.contains("short") {
                        return;
                    }
                }
            });
        }
    });
    server
}

fn request(url: String, body: Option<RequestBody>) -> FetchRequest {
    FetchRequest {
        url,
        method: if body.is_some() { "POST" } else { "GET" }.to_owned(),
        headers: vec![
            ("x-a".to_owned(), "1".to_owned()),
            ("x-a".to_owned(), "2".to_owned()),
            ("authorization".to_owned(), "secret".to_owned()),
        ],
        body,
    }
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 Fine\r\nx-b: 1\r\nx-b: 2\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

struct Parts(u64, &'static [&'static str]);

impl ReplayableBody for Parts {
    fn content_length(&self) -> u64 {
        self.0
    }

    fn open(&self) -> BodyStream {
        let parts = self.1.iter().map(|part| match *part {
            "fault" => Err(HttpError::BodySource {
                message: "the file is gone".to_owned(),
                source: None,
            }),
            part => Ok(Bytes::from_static(part.as_bytes())),
        });
        Box::pin(futures_util::stream::iter(parts))
    }
}

#[tokio::test]
async fn sends_like_the_runtime_and_keeps_the_connection() {
    let server = serve(vec![ok("one"), ok("two")]).await;
    let fetcher = PooledFetcher::default();
    let response = fetcher
        .fetch(request(format!("{}/a?b=c", server.url), None))
        .await
        .unwrap();
    assert_eq!((response.status, response.status_text.as_str()), (200, "Fine"));
    assert_eq!(response.headers.get_all("x-b").iter().count(), 2);
    assert_eq!(response.body.collect().await.unwrap(), "one");
    let body = RequestBody::Bytes(Bytes::from_static(b"body"));
    let response = fetcher.fetch(request(server.url.clone(), Some(body))).await.unwrap();
    assert_eq!(response.body.collect().await.unwrap(), "two");
    assert_eq!(*server.connections.lock().unwrap(), 1);

    let requests = server.requests.lock().unwrap();
    assert!(requests[0].starts_with("GET /a?b=c HTTP/1.1\r\nx-a: 1\r\nx-a: 2\r\n"));
    for header in [
        "accept: */*",
        "accept-language: *",
        "sec-fetch-mode: cors",
        "user-agent: node",
    ] {
        assert!(requests[0].contains(&format!("\r\n{header}\r\n")), "{header}");
    }
    assert!(requests[0].contains("\r\naccept-encoding: gzip, deflate\r\n"));
    assert!(!requests[0].contains("content-length"));
    assert!(requests[1].contains("\r\ncontent-length: 4\r\n") && requests[1].ends_with("\r\n\r\nbody"));
}

#[tokio::test]
async fn follows_redirects_without_the_credentials() {
    let elsewhere = serve(vec![ok("there")]).await;
    let away = format!(
        "HTTP/1.1 302 Found\r\nlocation: {}/there\r\ncontent-length: 0\r\n\r\n",
        elsewhere.url
    );
    let near = "HTTP/1.1 307 Temporary Redirect\r\nlocation: /near\r\ncontent-length: 0\r\n\r\n".to_owned();
    let server = serve(vec![near, away]).await;
    let body = RequestBody::Bytes(Bytes::from_static(b"body"));
    let response = PooledFetcher::default()
        .fetch(request(server.url.clone(), Some(body)))
        .await
        .unwrap();
    assert_eq!(response.body.collect().await.unwrap(), "there");
    let requests = server.requests.lock().unwrap().clone();
    assert!(requests[1].starts_with("POST /near ") && requests[1].ends_with("body"));
    assert!(requests[1].contains("authorization: secret"));
    let last = elsewhere.requests.lock().unwrap()[0].clone();
    assert!(last.starts_with("GET /there ") && !last.contains("authorization") && !last.contains("body"));

    let again = "HTTP/1.1 301 Moved\r\nlocation: /\r\ncontent-length: 0\r\n\r\n".to_owned();
    let server = serve(vec![again; 21]).await;
    let error = PooledFetcher::default()
        .fetch(request(server.url.clone(), None))
        .await
        .unwrap_err();
    assert!(matches!(error, HttpError::Transport { .. }));
    assert_eq!(server.requests.lock().unwrap().len(), 21);
}

#[tokio::test]
async fn replays_streams_and_reports_their_faults() {
    let server = serve(vec![ok("a"), ok("b"), ok("c")]).await;
    let fetch = |parts: Parts| {
        let body = RequestBody::Replayable(Arc::new(parts));
        let request = request(server.url.clone(), Some(body));
        async move { PooledFetcher::default().fetch(request).await }
    };
    fetch(Parts(6, &["one", "two"])).await.unwrap();
    assert!(server.requests.lock().unwrap()[0].ends_with("\r\n\r\nonetwo"));
    let error = fetch(Parts(6, &["one", "fault"])).await.unwrap_err();
    assert_eq!(find_body_source_error(&error).unwrap().to_string(), "the file is gone");
    for parts in [Parts(4, &["one", "two"]), Parts(9, &["one", "two"])] {
        assert!(matches!(fetch(parts).await, Err(HttpError::Transport { .. })));
    }
}

#[tokio::test]
async fn failures_are_those_of_the_network() {
    let server = serve(vec!["HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nshort".to_owned()]).await;
    let response = PooledFetcher::default()
        .fetch(request(server.url.clone(), None))
        .await
        .unwrap();
    let error = response.body.collect().await.unwrap_err();
    assert!(matches!(&error, HttpError::Transport { message, .. } if message == "terminated"));
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
    let error = PooledFetcher::default()
        .fetch(request(format!("http://{unused}"), None))
        .await
        .unwrap_err();
    assert!(matches!(&error, HttpError::Transport { message, .. } if message == "fetch failed"));
    let error = PooledFetcher::default()
        .fetch(request("nowhere".to_owned(), None))
        .await
        .unwrap_err();
    assert!(matches!(error, HttpError::Local(_)));
}
