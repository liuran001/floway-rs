# The first byte of a lone client

WSL2, static musl binary, Node 26.15.1 with the production bundle at Floway
539572c. The machine was busy with other work (load average 8 to 14 on 20
threads), so the numbers compare with each other but not with those of the
earlier runs.

`bench/run.mjs --profiles one-client --scale 1`: requests one right after
another, streamed, 300 of them.

| | Node | Rust before | Rust now |
|---|---|---|---|
| first byte, p50 | 4.0 ms | 11.2 ms | 2.0 ms |
| first byte, p99 | 9.4 ms | 24.0 ms | 12.8 ms |
| whole answer, p50 | 55.8 ms | 11.4 ms | 2.1 ms |

A request had to wait for the commit of what the one before it left behind, as
nobody can read during a commit. Usage, performance and the request log are now
held back for up to 50 ms and written together. A request that arrives just
when they are written still waits, which is the p99.

`--profiles short-nonstream,short-stream,long-streams-500 --scale 0.4`:

| | Node | Rust now |
|---|---|---|
| 32 clients: requests per second | 44 | 2,432 |
| 32 clients, streamed: requests per second | 46 | 1,673 |
| 500 streams of 2 s: first byte, p50 / p99 | 1,152 / 7,989 ms | 277 / 297 ms |
| 500 streams: requests that failed | 108 of 800 | 0 of 800 |
| 500 streams: peak memory | 388 MB | 119 MB |

Every request that succeeded was recorded in all runs.
