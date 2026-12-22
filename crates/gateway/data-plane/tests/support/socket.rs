//! An upstream's end of a WebSocket, in memory and without a task of its own:
//! what the client writes is answered while it is written.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

use super::{Answer, Script, Sent, unbase64};

pub struct UpstreamSocket {
    script: Arc<Script>,
    url: String,
    /// The answer to the handshake, until there was one.
    upgrade: Option<Answer>,
    written: Vec<u8>,
    to_read: Vec<u8>,
    is_over: bool,
    reader: Option<Waker>,
}

impl UpstreamSocket {
    pub fn new(script: Arc<Script>, url: String, upgrade: Answer) -> Self {
        script.sockets.fetch_add(1, Ordering::Relaxed);
        Self {
            script,
            url,
            upgrade: Some(upgrade),
            written: Vec::new(),
            to_read: Vec::new(),
            is_over: false,
            reader: None,
        }
    }

    fn send(&mut self, opcode: u8, payload: &[u8]) {
        self.to_read.push(0x80 | opcode);
        match payload.len() {
            short @ ..126 => self.to_read.push(short as u8),
            long @ 126..=0xffff => {
                self.to_read.push(126);
                self.to_read.extend((long as u16).to_be_bytes());
            }
            longer => {
                self.to_read.push(127);
                self.to_read.extend((longer as u64).to_be_bytes());
            }
        }
        self.to_read.extend(payload);
    }

    fn shake_hands(&mut self, request: &str, answer: &Answer) {
        let mut head = String::new();
        for (name, value) in &answer.headers {
            head += &format!("{name}: {value}\r\n");
        }
        let status = answer.status.unwrap();
        if status == 101 {
            let mut lines = request.lines().filter_map(|line| line.split_once(": "));
            let key = lines.find(|(name, _)| *name == "Sec-WebSocket-Key").unwrap().1;
            let accept = derive_accept_key(key.as_bytes());
            head += &format!("Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n");
            self.to_read
                .extend(format!("HTTP/1.1 101 Switching Protocols\r\n{head}\r\n").bytes());
            return;
        }
        let body = answer.chunks.iter().flatten().flat_map(|chunk| unbase64(chunk));
        let body: Vec<u8> = body.collect();
        let head = format!("HTTP/1.1 {status} No\r\n{head}\r\n");
        self.to_read.extend(head.bytes());
        self.to_read.extend(body);
        self.is_over = true;
    }

    /// Takes a frame off what was written, once all of it is there.
    fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let [first, second, rest @ ..] = &self.written[..] else {
            return None;
        };
        let (length, rest) = match second & 0x7f {
            126 => (usize::from(u16::from_be_bytes(*rest.first_chunk()?)), &rest[2..]),
            127 => (u64::from_be_bytes(*rest.first_chunk()?) as usize, &rest[8..]),
            short => (usize::from(short), rest),
        };
        let mask: [u8; 4] = *rest.first_chunk()?;
        let payload = rest.get(4..4 + length)?;
        let payload = payload.iter().zip(mask.iter().cycle()).map(|(byte, mask)| byte ^ mask);
        let frame = (first & 0x0f, payload.collect());
        let taken = self.written.len() - rest.len() + 4 + length;
        self.written.drain(..taken);
        Some(frame)
    }

    fn hear(&mut self) {
        if self.upgrade.is_some() && self.written.ends_with(b"\r\n\r\n") {
            let answer = self.upgrade.take().unwrap();
            let request = std::mem::take(&mut self.written);
            self.shake_hands(std::str::from_utf8(&request).unwrap(), &answer);
        }
        while self.upgrade.is_none()
            && !self.is_over
            && let Some((opcode, payload)) = self.frame()
        {
            if opcode != 1 {
                assert_eq!(opcode, 8, "only texts are sent");
                self.send(8, &payload);
                self.is_over = true;
                break;
            }
            let answer = self.script.answer(Sent {
                url: self.url.clone(),
                method: "MESSAGE".into(),
                headers: Vec::new(),
                body: String::from_utf8(payload).unwrap(),
            });
            for frame in answer.frames.expect("frames answer a message") {
                self.send(1, frame.as_bytes());
            }
            if let Some(closes) = answer.closes {
                self.send(8, &[&closes.code.to_be_bytes(), closes.reason.as_bytes()].concat());
                self.is_over = true;
            }
        }
        if let Some(reader) = self.reader.take() {
            reader.wake();
        }
    }
}

impl Drop for UpstreamSocket {
    fn drop(&mut self) {
        self.script.sockets.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AsyncRead for UpstreamSocket {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if self.to_read.is_empty() && !self.is_over {
            self.reader = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let length = self.to_read.len().min(buf.remaining());
        buf.put_slice(&self.to_read[..length]);
        self.to_read.drain(..length);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for UpstreamSocket {
    fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, bytes: &[u8]) -> Poll<std::io::Result<usize>> {
        self.written.extend(bytes);
        self.hear();
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.is_over = true;
        Poll::Ready(Ok(()))
    }
}
