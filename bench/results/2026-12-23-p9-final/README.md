# The finished binary against the Node server

WSL2, static musl binary, Node 26.15.1 with the production bundle at Floway
539572c, `bench/run.mjs --scale 0.4` (Node → Rust). Raw numbers: `linux.json`.

| | Node | Rust |
|---|---|---|
| One client, streamed: whole answer, p50 | 16.1 ms | 7.6 ms |
| first byte, p50 | 2.9 ms | 7.5 ms |
| 32 clients: requests per second | 69 | 1,681 |
| p50 / p99 | 458 / 651 ms | 16 / 59 ms |
| CPU per request | 3.4 ms | 0.53 ms |
| peak memory | 357 MB | 70 MB |
| 32 clients, streamed: requests per second | 71 | 1,604 |
| 500 streams of 2 s: requests per second | 54 | 182 |
| first byte, p50 / p99 | 722 / 6,471 ms | 221 / 283 ms |
| CPU per request | 7.3 ms | 1.4 ms |
| peak memory | 385 MB | 119 MB |
| Memory after start | 196 MB | 26 MB |

The first byte of a lone client is later in Rust, because its request waits for
the commit of the one before.

## Connections that wait to be accepted

The runs of 500 streams showed first bytes 1,150 ms late (p99). Linux had turned
connections away: `TcpListener::bind` lets 128 wait, Node lets 511, and a client
that is turned away tries again after a second. With Node's number no connection
was turned away (`nstat`, `TcpExtListenOverflows`): first byte p99 283 ms, and
at scale 1 235 requests per second (250 at best; 214 before) with a first byte of
30 ms (p50) and 245 ms (p99).
