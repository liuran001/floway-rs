# G1 performance gate, 2026-12-21

Node target: Floway a91561950, `platforms/node/dist/entry.mjs` built as the
server image builds it, Node 26.15.1. Rust: `crates/spikes/hot-path` (the
OpenAI Chat Completions hot path only). Mock upstream: `bench/mock-upstream.mjs`.
Machine: i7-12700H, 20 threads; Linux runs in WSL2 (kernel 6.18), data on ext4.

| File | SQLite settings | Rust commit layout |
|---|---|---|
| `windows-default-sqlite-rust-1tx.json` | Node defaults (journal DELETE, synchronous FULL) | 1 transaction per request |
| `windows-default-sqlite-rust-4tx.log` | Node defaults | Node's 4 commits per request |
| `linux-default-sqlite.log` | Node defaults | Node's 4 commits per request (the long-streams Rust row was lost: the reader hit `database is locked`) |
| `linux-wal.json` | `BENCH_SQLITE_PRAGMAS="PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL"` on both targets | Node's 4 commits per request |

The spike does less than the Node pipeline (no plugins of any kind, no
translation, no dumps, no rate limits), so its CPU figures are a lower bound
for a full port.
