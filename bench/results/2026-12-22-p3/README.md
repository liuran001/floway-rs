# P3: stored Responses items and JSON, 2026-12-22

`bench/micro/responses-store.mts` against `responses_store.rs` and
`json_speed.rs`: 20 turns of a conversation that grows by 5 items each, 1.9 MB
in all with four 220 KB images. Every turn looks all earlier items up, stores
its own and refreshes the earlier ones. TypeScript: Floway 539572c05 on Node
26.15.1. Machine: i7-12700H, Windows, default SQLite settings; two runs, each
the median of 5 (conversation) and of 30 or 200 (JSON).

| | Node | Rust |
|---|---|---|
| Conversation | 807 / 709 ms | 362 / 357 ms |
| Parse 1.9 MB | 1.65 / 1.60 ms | 1.25 / 1.32 ms |
| Write 1.9 MB | 2.81 / 3.00 ms | 1.47 / 1.46 ms |

Storing takes 240-250 ms of the Rust conversation: 40 commits and the file
writes, which both sides make. Node's own shares were not measured.

Allocator, Rust JSON on the musl target in WSL2, one thread:

| | musl malloc | mimalloc |
|---|---|---|
| Parse | 1.14 / 1.09 ms | 0.73 / 0.73 ms |
| Write | 1.13 / 1.07 ms | 0.74 / 0.73 ms |

The server binary therefore uses mimalloc. Its effect on resident memory is
still to be measured on the running server.
