//! Rust side of the fetch_on_stream micro-benchmark (bench/micro): time to
//! read a whole response body from an in-memory stream delivered in 16 KiB
//! reads, on a current-thread runtime like Node's event loop.
//!
//!   node bench/micro/scenarios.mts <dir>
//!   cargo run --release -p floway-http --example fetch_on_stream_bench -- <dir>

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use floway_http::{HttpRequest, fetch_on_stream};
use futures_util::StreamExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const READ_SIZE: usize = 16 * 1024;
const RUNS: usize = 9;

struct MemoryStream {
    raw: &'static [u8],
    at: usize,
}

impl AsyncRead for MemoryStream {
    fn poll_read(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let end = (self.at + READ_SIZE).min(self.raw.len()).min(self.at + buf.remaining());
        buf.put_slice(&self.raw[self.at..end]);
        self.at = end;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for MemoryStream {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .expect("usage: fetch_on_stream_bench <scenario dir>");
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let mut entries: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for path in entries {
        let name = path.file_stem().unwrap().to_string_lossy().replace('_', " ");
        let raw: &'static [u8] = Box::leak(std::fs::read(&path).unwrap().into_boxed_slice());
        let mut times = Vec::with_capacity(RUNS);
        let mut bytes = 0;
        for _ in 0..RUNS {
            let start = Instant::now();
            bytes = runtime.block_on(async {
                let request = HttpRequest {
                    method: "GET".into(),
                    path: "/".into(),
                    headers: vec![("Host".into(), "h".into())],
                    body: None,
                };
                let response = fetch_on_stream(Box::new(MemoryStream { raw, at: 0 }), &request, None)
                    .await
                    .unwrap();
                let mut body = response.body.into_stream();
                let mut bytes = 0;
                while let Some(chunk) = body.next().await {
                    bytes += chunk.unwrap().len();
                }
                bytes
            });
            times.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{{\"runtime\":\"rust\",\"name\":\"{name}\",\"bytes\":{bytes},\"medianMs\":{}}}",
            times[RUNS / 2]
        );
    }
}
