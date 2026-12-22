# The dashboard, 2026-12-23

`bench/dashboard.mjs`: what the dashboard asks for, over a database of 980 MB
with 1,000,000 request logs, 250 keys and four weeks of usage and performance
(100,800 metric rows). Machine and settings as in `../2026-12-22-p6-server`.
Whole answers, p50, and CPU of the server per request.

| Page | Node | Rust | CPU, Node | CPU, Rust |
|---|---|---|---|---|
| usage, four weeks | 4,913 ms | 151 ms | 5,017 ms | 150 ms |
| performance, four weeks | 1,273 ms | 60 ms | 1,290 ms | 58 ms |
| performance, one week | 351 ms | 20 ms | 353 ms | 19 ms |
| backup with performance (26 MB) | 573 ms | 260 ms | 700 ms | 238 ms |
| request logs, first page with filters | 1.99 ms | 1.48 ms | 1.66 ms | 0.97 ms |
| request logs of one key | 1.68 ms | 1.22 ms | 1.29 ms | 0.69 ms |
| request logs, text search | 4.13 ms | 3.42 ms | 3.74 ms | 2.95 ms |
| request statistics, one day | 1.32 ms | 1.00 ms | 0.94 ms | 0.41 ms |
| API keys | 1.01 ms | 1.01 ms | 0.76 ms | 0.64 ms |
| signed-in user | 0.38 ms | 0.45 ms | 0.26 ms | 0.18 ms |
| eight clients at once, pages per second | 4.4 | 51 | | |
| eight clients at once, p50 | 4,941 ms | 169 ms | | |
| peak memory | 668 MB | 201 MB | | |

Node runs SQLite on the thread that serves everybody, so the gateway answers
nobody while it adds up a page.

Before this round the binary was no faster than Node here: nearly all of the
time went to the statements that aggregate in SQL, which D1 needs.

- Usage and performance are added up in memory from the rows as they are read
  (`crates/gateway/repo/src/monitoring`): 3,928 → 151 ms and 1,402 → 60 ms.
- Rows know where their columns are after the first one (`repo/src/row.rs`);
  rusqlite compares names for every column of every row.
- Printable ASCII names are ordered without ICU, as V8 does
  (`contracts/src/ascii_collation.rs`).
- SQLite keeps no memory statistics, like Node's, and allocates with mimalloc
  in the musl binaries.

The last two also serve the gateway itself (`bench/run.mjs`, Rust only):

| Profile | 2026-12-22 | Now |
|---|---|---|
| 32 clients, requests per second | 1,737 | 1,914 |
| 32 clients streamed, requests per second | 1,642 | 1,874 |
| 32 clients, CPU per request | 0.57 ms | 0.52 ms |
| 500 streams of 2 s, CPU per request | 1.7 ms | 1.5 ms |
