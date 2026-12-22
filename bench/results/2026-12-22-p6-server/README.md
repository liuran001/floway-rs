# The whole server, 2026-12-22

`bench/run.mjs` with a `custom` upstream that is `bench/mock-upstream.mjs`.
Linux in WSL2 (kernel 6.18, i7-12700H, 20 threads), data on ext4, SQLite as
the Node target leaves it (journal DELETE, synchronous FULL). Node: Floway
539572c, `platforms/node/dist/entry.mjs`, Node 26.15.1. Rust: the musl binary
with mimalloc. Every request left its usage, performance and request log rows
in both (`recorded` in `linux.json`).

| Profile | | Node | Rust |
|---|---|---|---|
| one client, streamed | whole answer, p50 | 17.8 ms | 7.0 ms |
| | first byte, p50 | 3.3 ms | 6.9 ms |
| | CPU per request | 5.4 ms | 1.2 ms |
| 32 clients | requests per second | 62 | 1,737 |
| | p50 / p99 | 529 / 630 ms | 17 / 44 ms |
| | CPU per request | 4.0 ms | 0.57 ms |
| | peak memory | 355 MB | 74 MB |
| 32 clients, streamed | requests per second | 66 | 1,642 |
| | p50 / p99 | 481 / 615 ms | 18 / 58 ms |
| 500 streams of 2 s | requests per second (230 at best) | 55, 3 % failed | 214 |
| | first byte, p50 | 2,002 ms | 25 ms |
| | CPU per request | 7.6 ms | 1.7 ms |
| | peak memory | 385 MB | 122 MB |
| started, idle | memory | 195 MB | 20 MB |

A commit takes about 6 ms here, and Node makes four or five for each request
on the thread that serves everybody. `Repo::record` commits what all requests
left meanwhile at once. Before it did, the binary served 60 requests per second
on Windows, Node 50 (`gatewayCpuMs` 7.6 and 9.1 ms).

The one client asks again as soon as it has an answer, and so waits for the
commit of the request before: that is the first byte's 6.9 ms. Node makes it
wait for the same before the answer ends.
