# Compatibility contract

The `floway` binary replaces the Floway Node target (`platforms/node` in the
Floway repository) in place: stop the Node server, start the binary with the
same environment and data directory, and every client, credential and stored
record keeps working. Starting the Node server again on the same data is the
rollback.

Every row below is a compatibility requirement. "Verified by" names the check
that enforces it; a row marked _pending_ has no check yet and must gain one
before the cutover.

## Process

| Surface | Requirement | Verified by |
|---|---|---|
| `PORT` | Default `8788`; surrounding whitespace ignored; empty means any free port. | `config::tests` |
| `HOST` | Default `127.0.0.1`. | `config::tests` |
| `FLOWAY_DB_PATH` | Default `./data/floway.db`; parent directory must exist (it does once the files dir is created). | `config::tests` |
| `FLOWAY_FILES_DIR` | Default `./data/files`; created recursively at startup. | `config::tests` |
| `FLOWAY_MIGRATIONS_DIR` | Unset: the corpus compiled into the binary. Set: read `*.sql` from that directory. | `migrations::tests` |
| `FLOWAY_WEB_DIST_DIR` | Unset: the dashboard compiled into the binary. Set: serve from that directory. | `static_web::tests` |
| `NODE_ENV`, `ADMIN_KEY` | `NODE_ENV=production` without a non-empty `ADMIN_KEY` refuses to start. | `config::tests` |
| `RUNTIME_LOCATION` | Upper-cased, default `LOCAL`; names the scheduled-maintenance location. | `config::tests` |
| `OAUTH_ALLOW_SIGNUP`, `OAUTH_DEFAULT_GROUP`, `WEBAUTHN_RP_ID`, `WEBAUTHN_RP_NAME`, `WEBAUTHN_ORIGIN` | Same names, defaults and parsing as the control plane. | `crates/gateway/app/tests/control_plane` (`scripts/golden/control-plane.mts`) |
| Signals | SIGINT exits 130, SIGTERM exits 143, immediately (in-flight requests are not drained, as on Node). | `crates/floway/tests/signals.rs` (Linux) |
| Startup log | `Floway listening on http://localhost:<port>` on stdout. | manual |

The Node server image sets `FLOWAY_MIGRATIONS_DIR=/app/gateway/repo/migrations`
and `FLOWAY_WEB_DIST_DIR=/app/web/app/dist/client` as image `ENV`. Those paths
do not exist next to the binary; an operator who copied them into their own
environment must drop them, and the binary refuses to start while
`FLOWAY_MIGRATIONS_DIR` names a missing directory.

## Database

| Surface | Requirement | Verified by |
|---|---|---|
| Migration corpus | The `*.sql` files of `gateway/repo/migrations` at the synced Floway commit, byte for byte as committed. | `build.rs` blob-hash check |
| Migration ledger | `_migrations(name TEXT PRIMARY KEY)`, one row per applied filename; files applied in filename order, each in its own transaction. | `migrations::tests`, cross-migration check |
| Schema result | A fresh database migrated by the binary equals one migrated by the Node target: identical `sqlite_master`, ledger and seed rows (only migration-time timestamps differ). | cross-migration check (2026-12-21, Floway `6b60af7`) |
| Takeover | The binary on a Node-migrated database applies nothing; the Node target on a binary-migrated database applies nothing. | cross-migration check |
| SQLite dialect | Accepts every statement Node's bundled SQLite accepts: math functions and the percentile extension are compiled in (`.cargo/config.toml`). | full-corpus migration test |
| SQLite release | The binary bundles SQLite 3.55.0 (`floway version`); the Node 26.15.1 server image bundles 3.54.1. Both read and write the same file format; a statement accepted by one release and not the other is a parity-harness failure. | `floway version`, parity harness |
| Connection settings | `foreign_keys=ON`; double-quoted string literals rejected in DML and DDL; journal mode left at the file's setting. | `database.rs` |
| Repository reads and writes | Each ported `SqlRepo` method returns the same values and error messages and leaves the same rows (as SQL literals, so storage types count) as the TypeScript method under the same clock and random stream. Ported: API keys, users, groups, access records, sessions, OAuth identities and states, TOTP, recovery codes, passkeys, auth challenges, the user directory, user preferences, Agent Setup, site settings (with its 5 s cache), client settings, web search configuration, proxies, proxy dial backoff, model aliases, upstreams, upstream models (fetched and manual), upstream metrics, billed usage, web search usage, performance telemetry, the usage and performance monitoring aggregations, request logs (with their 30 s totals cache), Responses items, snapshots and upstream state, spilled files, expiration sweeps, the scheduled maintenance lease. A performance overview reads its hours and rows in one transaction, so the TypeScript retry for an hour that appears in between is gone. A request log whose stored JSON is malformed fails with an error naming the row instead of the bare `JSON.parse` message. TypeScript guards the child statements of an upstream write with the parent's row version because a D1 batch cannot stop early; Rust runs parent and children in one interactive transaction that returns when the parent matched nothing, with the same outcome. `localeCompare` without a locale follows the host in TypeScript; Rust pins `en`, the production container's. Returned values compare as JSON text, so key order and number formatting count; stored JSON the TypeScript reads unvalidated (alias targets and announced metadata) reads back as `JSON.parse` gives it. Columns stamped by SQLite's own clock compare as present, not by value. | `crates/gateway/repo/tests/transcripts.rs` against `scripts/golden/repo.mts` |
| Client settings | Override parsing, serialization, layered resolution and Codex auto-approval matching agree with `client-settings.ts`. | `crates/gateway/contracts/tests/client_settings.rs` against `scripts/golden/client-settings.mts` |
| API key order | Lists sort by `Intl.Collator('en', { numeric: true })`, then UTF-16 code units of name, then id. | `crates/gateway/contracts/tests/api_key_order.rs` against `scripts/golden/api-key-order.mts` (ICU 78) |
| No binary-only migrations | Until the Node target is retired, the binary adds no migration of its own, so a rollback always finds a schema the Node target knows. | review |

## Files

| Surface | Requirement | Verified by |
|---|---|---|
| File store keys | Same key → path mapping under `FLOWAY_FILES_DIR`. | `crates/libs/platform/tests/file_store_keys.rs` against the Node `FsFileStore` on Linux (`scripts/golden/file-store.mts`). |
| Dump records, their files and request logs | A request captured by either implementation leaves the same rows, the same files (after gunzip, names included), the same notification to dashboards and the same answer when the dashboard opens or searches it, including records of the older body forms. | `crates/gateway/dump/tests/dump.rs` (`scripts/golden/dump.mts`) |
| Model listings and resolution | For the same database, user and upstream filter, the public model list (aliases, merged limits, display names, order) and the candidates a requested model resolves to are the same. | `crates/gateway/catalog/tests/catalog.rs` (`scripts/golden/catalog.mts`) |
| Model list endpoints | `/v1/models`, `/models`, `/v1beta/models`, `/azure-api.codex/models`, one Gemini model, and the shapes each client is told by its user agent or `endpoint` (Codex catalog, Claude Code, TypeSafe, Pi, OMP). Departure: the members of `limits`, `generation` and price entries come in a fixed order, not the upstream's. | `crates/gateway/data-plane/tests/replay.rs` (`models.generated.json`) |
| Scheduled cleanup | A maintenance run over the same database and files deletes and rewrites the same rows and files, and a failing collector leaves the others running. | `crates/gateway/scheduled/tests/scheduled.rs` (`scripts/golden/scheduled.mts`) |
| Web search | For the same configuration, call and backend answers, the requests to the search backend, the results, the text shown to the model and the recorded usage are the same. | `crates/gateway/web-search/tests/web_search.rs` (`scripts/golden/web-search.mts`) |
| Responses item blobs, spilled files | Same paths (`<root><apiKeyHash>/<itemScopeHash>/<sha256>-<suffix>.<ext>`), skeletons, content and payload hashes, and the same choice of what spills. Gzipped bytes differ between zlib builds, so they compare unpacked. | `crates/gateway/repo/tests/transcripts.rs` against `scripts/golden/repo.mts` |
| Image cache | Same cache key (`imgwebp:<sha256>:<WxH or orig>:webp:q<quality>`) and WebP output. | `crates/gateway/runtime/tests/images.rs` |

## Credentials and derived secrets

| Surface | Requirement | Verified by |
|---|---|---|
| Passwords | PBKDF2-SHA256 (`pbkdf2-sha256` scheme) plus legacy bcrypt and argon2id verification. | `crates/gateway/app/tests/control_plane` (`scripts/golden/control-plane.mts`) |
| Sessions, API keys | Same token formats and hashes. | `crates/gateway/app/tests/control_plane` (`scripts/golden/control-plane.mts`) |
| `serverSecret` subkeys | HKDF-SHA256, salt `floway:server-secret:v1`, info `floway:server-secret:subkey:v1:<domain>` for `affinity`, `responses-content`, `sidecar`. | `crates/gateway/repo/tests/server_secret.rs` against `scripts/golden/server-secret.mts`. |
| poly-hash | Bit-identical output of `libs/poly-hash`. | `crates/libs/poly-hash/tests/vectors.rs` against vectors from the TS implementation (`scripts/golden/poly-hash.mts`). |
| TOTP, recovery codes, passkeys | Secrets, hashes and the CBOR credential encoding read and written as today. | `crates/libs/webauthn/tests/webauthn.rs` (`scripts/golden/webauthn.mts`), `crates/gateway/app/tests/control_plane` (`scripts/golden/control-plane.mts`) |

## HTTP

| Surface | Requirement | Verified by |
|---|---|---|
| Gateway paths | `GATEWAY_PATH_PREFIXES` / `GATEWAY_EXACT_PATHS` route to the gateway (404s included); other GET/HEAD requests are dashboard assets or the SPA fallback. | `gateway_paths::tests`, `static_web::tests` |
| Dashboard pages | Every page says the same in a browser, for administrators, other users and nobody, and so do the usual actions. | `node parity/pages.mjs` (needs a browser) |
| Dashboard assets | `/assets/*` immutable for a year, everything else `no-cache`; br/gzip negotiation per `negotiateContentEncoding` (the binary carries the brotli variant and makes the others from it); `_headers`/`_redirects` never served; `/LICENSE` served. | `static_web::tests` |
| Data-plane routes | Every path of `PUBLIC_DATA_PLANE_ROUTES` with the same protocol behavior, upstream status/header passthrough and error envelopes. | parity harness (`parity/expected-pass.txt`), `crates/gateway/data-plane/tests/replay.rs` |
| Control-plane routes | Same paths, methods, request validation and JSON response shapes the dashboard consumes. | whole requests against the TS server, comparing answers, outbound calls and every table: `crates/gateway/app/tests/control_plane` (`scripts/golden/control-plane.mts`) |
| `GET /api/health` | `{"status":"ok","service":"floway"}`. | `control-plane` tests |
| `GET /favicon.ico` | Empty 204. | `control-plane` tests |
| Request credentials | Sessions, the admin key and API keys: the order in which their sources are read, each refusal and its message, and the sessions it ends. | `crates/gateway/runtime/tests/auth.rs` |
| Client address | `cf-connecting-ip`, `x-forwarded-for`, `x-real-ip`, then the connection. | `client_ip::tests` |
| Encoded JSON answers | zstd, Brotli, gzip or deflate as `Accept-Encoding` prefers, `Vary` and `Content-Length`. | `encoded_json::tests` |
| Outbound request head | `fetchOnStream`: HEAD and malformed method, path, header name or value refused with the same `HttpProtocolError` code and message; caller Content-Length, Transfer-Encoding and Connection dropped; `Connection: close` appended, then `Content-Length` when a body exists; header names in the caller's case; the dial prefix precedes the head (or the ClientHello) in one write; the body follows in writes of at most 16 KiB, so record-framed streams (TLS, Shadowsocks) see the same records; the response is read once the request is written; replayable bodies held to their declared length. | `crates/libs/http/tests/fetch_on_stream.rs` against bytes and write boundaries recorded from the TS implementation (`scripts/golden/http.mts`) |
| Outbound response framing | The TS parser's codes and messages for every head and framing fault: 64 KiB head cap, ASCII-only head, status-line grammar, 100 header lines, obs-fold, CL with TE, repeated CL, TE not ending in `chunked`, `chunked` twice, non-canonical CL, chunk size lines (1 KiB cap, 16 hex digits), missing CRLF after data, 64 KiB trailers, EOF at each stage, bytes past a Content-Length boundary; 1xx heads skipped; a reason phrase the Web `Response` refuses fails with `Invalid statusText`. Each case is checked with the response read whole, one byte per read, and head then rest. | same |
| Outbound response decoding | Content-Encoding `gzip`, `deflate` (zlib), `br`, `zstd` and stacks of them unwrapped in reverse, `identity` skipped, case ignored, repeated lines joined; anything else refused as `UNSUPPORTED_CONTENT_ENCODING` with the same message; Content-Encoding and Content-Length removed once decoded, Transfer-Encoding once the chunks are; 204/304 bodiless; reason phrase verbatim; status outside 200..599 refused. | same |
| Proxy URIs | `parseProxyUri` results and error messages for every scheme, base64 and base64url decoding. | `crates/libs/proxy/tests/proxy_uri.rs` against vectors from the TS implementation (`scripts/golden/proxy-uri.mts`) |
| Proxy dial | HTTP CONNECT (lazy reply peel), SOCKS5, Trojan, VLESS over TCP and over WebSocket, Shadowsocks AEAD and 2022, and direct connect: the same connects, TLS upgrades (host, identity, ALPN, insecure), bytes on the wire with the same randomness and clock, default `Host`, and the same `ProxyDialError` stage and message for each refusal, malformed reply, EOF and bad config; IP literals versus domains in address frames; the WebSocket upgrade (key, accept check, Upgrade/Connection/subprotocol checks) and frame rules (masking, 7/16/64-bit lengths, fragments, ping/pong, close, reserved bits and opcodes, control-frame limits, EOF) with `wsUpgradeAndFrame`'s messages. | `crates/libs/proxy/tests/proxy_dial.rs` against transcripts recorded from the TS dialers over a scripted socket (`scripts/golden/proxy-dial.mts`) |
| Dial order | The upstream's fallback list, or the operator's order when it is unset, direct when nothing is left; the two passes, the cooldown of 60 seconds doubling to an hour, the errors that stop the search, and the proxy history rows. | `crates/gateway/dial/tests/dial.rs` |
| `direct_fetch` entries | The runtime's own `fetch`: its default headers, kept connections, up to 20 redirects without the credentials across origins, `fetch failed` and `terminated` faults. | `crates/libs/http/tests/pooled_fetch.rs` |
| Sidecars in a client's history | Sealed to the same text, byte for byte, and read alike, so a conversation begun with either server goes on with the other. | `crates/gateway/data-plane/tests/sidecar.rs` against `scripts/golden/sidecar.mts` |
| Protocol translation | Every pair of Chat Completions, Responses, Messages and GenerateContent: the upstream request with restored turns, the client's events with their sidecars, error bodies and statuses, with the same randomness and clock. Key order counts as well as values. | `crates/libs/translate/tests/translate.rs` against `scripts/golden/translate.mts`, whose generator takes other seeds and sizes |
| Lowering | Custom tools for Chat Completions and Responses upstreams without them and the restored events; agent messages; tool outputs without a call. | `tests/lowering.rs` against `scripts/golden/lowering.mts` |
| Images, rerank, decisions | Requests, incompatibilities, answers and errors between the APIs, System One's multipart form included. | `tests/{images,rerank,decision}.rs` against `scripts/golden/{images,rerank,decision}.mts` |
| VLESS over REALITY | The sealed session id (version stamp, clock, short id; HKDF, AES-GCM and the X25519 key share as Xray's server recomputes them), the tag in the leaf certificate in place of the chain and the transcript signature, and the `ProxyDialError` stage and message of each refusal. | `crates/libs/proxy/tests/reality.rs` against a server that opens the seal; its ignored test against a real Xray (26.3.27) |
| Outbound TLS | Mozilla roots (Node's bundled list); SNI from the dial host, none for IP literals; `verifyHost` checks a different identity against the same roots; `insecure` skips the chain; ALPN only when asked; a hang-up without `close_notify` ends the stream. | `crates/libs/http/tests/tls.rs` |

## Intentional departures

| Surface | Node target | Binary | Why it is safe |
|---|---|---|---|
| Embedded asset validators | Weak ETag from size and mtime, plus `Last-Modified`. | Weak ETag from size and content hash, no `Last-Modified`. | Embedded files have no mtime; browsers revalidate with `If-None-Match`. |
| VLESS over REALITY with a current Xray server | The handshake fails with "Invalid finish message" (Xray 26.3.27, `@reclaimprotocol/tls` 0.2.0). | Connects. | The proxy could not be used. |
| Dashboard | Pages for plugins; `Node.js` as the runtime. | Without these, by `web/dashboard.patch`; otherwise the same bundle, built by `scripts/build-web.mjs`. | There are no plugins. |
| Registration | By OAuth for everyone, unless `OAUTH_ALLOW_SIGNUP` is off; not with a password. | Also with a password, at `POST /auth/register`; either way it takes an invitation code until administrators let everyone in without one, or close registration, at `/api/registration`. A new OAuth identity that needs a code gets 403 `invitation_code_required` with a `challengeToken`, and its account from `POST /auth/register/oauth`. They keep the codes at `/api/invitation-codes`: each serves to register, to re-enable an account, or both, has a note of theirs, and lists who used it at `/{id}/uses`. A code says which groups the accounts made with it join and which permission rules they start with; `/api/registration/access` says it for those made without one. Where nothing is said, by password too, the account joins `OAUTH_DEFAULT_GROUP`. Whoever registers where no code is needed may still use one: by OAuth they are asked with 403 `invitation_code_optional` as long as there is a usable code, and pass by leaving `invitationCode` out. Both pages are in `web/dashboard.patch`. | Asked for on this server only. Its tables come with Floway's migrations, so the Node target runs on the same database. Verified by `crates/gateway/app/tests/control_plane/invitation_codes.rs`. |
| Signing in to a disabled account | 403 `This account has been disabled.` | The same, and while an invitation code exists that could re-enable the account, also `code` and `challengeToken`, with which `POST /auth/reactivate` takes the code. The account keeps its groups and rules. | As above. |
| Trying upstreams out | Not there. | Whoever may edit an upstream can have a very short real request sent to one of its models: `GET /api/upstreams/trial-models` lists what can be tried, `POST /api/upstreams/{id}/trial` tries one model and says whether it answered, with what status and after how long. It takes the way of any other request, but goes to that upstream and model only, enabled or not, and leaves no usage, performance reading or request log. What it finds out about a proxy or an account counts as from any other request. The dashboard, by `web/dashboard.patch`, tries many by asking for each on its own. | Asked for on this server only. Verified by `crates/gateway/app/tests/control_plane/trials.rs`. |
| Missing dashboard bundle | 503 text names `pnpm run build:web`. | 503 text names the binary. | Human-readable only. |
| Plugins | Plugin runtime, SDK tarballs and plugin routes. | Removed. | Product decision (2026-12-21). |
| Cloudflare target | Workers, D1, R2, KV, Durable Objects. | Not supported. | Product decision (2026-12-21). |
| JSON number exponent spelling | A parsed number re-serializes as its exact source token (`1E2`, `1e2`). | The exponent marker is written `e` with an explicit sign (`1e+2`); mantissa and exponent digits stay verbatim. | Same JSON value. serde_json's `arbitrary_precision` keeps tokens but normalizes the marker and offers no verbatim constructor. Bodies parsed with `floway_json::parse` keep the token verbatim, so Responses content hashes agree with Node. |
| JSON lone surrogates | `JSON.parse` accepts an escaped unpaired surrogate and `JSON.stringify` re-escapes it. | The same in bodies and stream events, which `floway_json::parse` reads: a private use character stands for the surrogate (`string.rs`). The characters U+10D800 to U+10DFFF are therefore written as lone surrogates. Where `serde_json` reads (settings, the control plane) such JSON is rejected. Stored item hashes cover the surrogate itself, as in TypeScript. | Rust strings are UTF-8; no text uses those private characters. |
| Dump error texts | A failure's text is one line of the error's stack. It may be cut inside a surrogate pair. | One line of the error and its causes, without a stack. A character cut in half becomes U+FFFD, also when read from a record TypeScript wrote. | Rust errors carry no JavaScript stack. |
| JSON syntax errors kept by probes | V8's wording. | serde_json's wording. | Human-readable only. |
| Dump exchanges left early | Chunks that arrive after the caller left are still recorded. | Recording ends when the caller leaves. | The connection is closed at that point; nothing more arrives. |
| Fields missing from old dump records | `ttftMs` and `targetApi` are absent from the answer. | They are `null`. | The dashboard treats both alike. |
| Protocol fields of the wrong type | The protocol decoders, accumulators and translators assume the types their protocol documents. A value of another type is coerced, copied or raises a `TypeError`, depending on the line that meets it. | Such a field reads as absent. It still passes through where the whole body or event does. | The outcomes in TypeScript are accidents of each expression; no upstream or client is known to depend on one. |
| OpenAI Responses terminal event without a response | Collecting the stream raises `Cannot read properties of undefined`, or yields `undefined` after `response.failed`. | An error that says the event carries no response. | The same failure, reported for what it is. |
| JSON nesting | No fixed limit. | Request and response bodies nest at most 1000 deep, other JSON 128. | No API nests anywhere near it. |
| Stored Responses numbers | An item holding a number JavaScript prints differently (`1.0`, `1E2`) is written and then rejected as an id collision, because the store reads its skeleton back with a plain `JSON.parse`. | The token survives, so the item stores and reads back. | Fixes a failed request; the stored bytes and hashes are the ones Node wrote before failing. |
| Storing a Responses item again | Reads the stored payload back, file included, to compare it. | Compares the content and payload hashes in the row. | The payload hash covers the whole payload. An unreadable payload file now fails the lookup that needs it, not a write or refresh. |
| JSON integer-like object keys | V8 moves integer-like keys (`"1"`, `"2"`) ahead of other keys. | Keys keep source order. | Same JSON object; the binary is the more faithful forwarder. |
| Shadowsocks end of stream | After the first reply chunk, the server closing at a chunk boundary fails the stream with an untagged `SS: EOF, want N got 0` (`SS2022` likewise), so a response body framed by connection close ends in an error. | A close at a chunk boundary ends the stream; a close inside a chunk still fails with the same message. | Length and chunked bodies stop reading at their own end and never see it; a close-delimited body now completes as it does on every other transport. |
| WebSocket tunnel teardown | Cancelling the tunnel's reader (a finished response body) sends a close frame (1000) before closing the transport. | Dropping the tunnel closes the transport without a close frame; a close the server sends is still answered. | The server sees the same end of connection; RFC 6455 §7.1.1 lets either side close the underlying TCP connection. |
| Outbound decoder errors | A corrupt coded body fails with zlib's TypeError. | Same failure point with the decoder crate's message. | Message text only. |
| Outbound address selection | `net.connect` with `autoSelectFamily` tries addresses one at a time, 250 ms each. | Addresses alternate families and further attempts start every 250 ms without cancelling earlier ones (RFC 8305). | Same first-success address in the common case; a slow first address no longer forfeits its connect. |
| Corrupt stored JSON | Errors such as `upstream_ids JSON is malformed for <row>: <V8 message>`. | Same prefix, then serde_json's message. | Only a hand-corrupted row reaches it; the row label is unchanged. |
| Null fields in Chat Completions deltas | A translated response fails on `function_call: null` and on a later `function.name: null`, though it takes other nulls as absent. | Every null field reads as absent. | Some compatible upstreams state every field. |
| Dropped or cut citations, late deltas | `console.warn` with the citation in full. | `tracing` warnings with the choice and, for a call, its index. | Log lines only; response text stays out of the log. |
| Content a translator does not know | An unknown part type in a user message, an image or document source of another kind, or a call without a name or input raises a `TypeError`; an unknown part without text in a tool output becomes a text part without text. | An input error that names the part. | The request failed before too, as an internal error. |
| Null fields in translated requests | A namespace tool with `description: null` is described as `null`; a policy failure without `message` and a Gemini `functionCall` with `args: null` fail the translation. | Null reads as absent: no description, no message, no arguments. | Repairs requests and responses that failed or carried the word `null`. |
| Calls in the history of a request that lack a `name` | Translated without one. | Translated with an empty one. | Upstreams refuse either. |
| Inconsistent Gemini image options | An image option of the wrong type raises a `TypeError`. | It reads as absent. | As for other fields of the wrong type. |
| Lowering a tool output without a call | Appends the closing tag to the client's own payload object. | Leaves the client's payload as it was. | The upstream request is the same. |
| Compaction without `output` | A successful answer to a Responses compaction whose JSON has no `output` list fails internally. | The upstream is reported as having broken its contract, with the start of its body. | Names whose fault it is. |
| Numbers in streamed events and WebSocket messages | An upstream event's number, or one in a message of a client's WebSocket, is respelled as JavaScript prints it (`1.0` as `1`). | The token stays as it was written, as both do in bodies that are not streamed. | The same number. |
| An upstream breaks off a body that is not streamed | Status 500 on a direct connection, whose errors have no class of Floway's, and 502 through a proxy. | 502 on both. | The upstream failed, not Floway. |
| Decision level spelled `1.0` | A score answer of an OpenAI Decisions upstream whose level is spelled `1.0` is refused as not a number. | The level is 1. | The same number; Python servers spell floats so. |
| Internal invariants of translation | Diagnostics of the intermediate representation name its TypeScript paths. | The same failures in the binary's own words. | They report defects of the translator, not of a request. |
| `direct_fetch` time limits | undici gives up after 300 seconds without response headers or body bytes. | No limit; the client's departure ends the request, as it does on a dialed connection. | Only requests that failed at five minutes now go on. |
| Leaving a Responses turn on a WebSocket | What had arrived when the client left is still read, captured and, if the response is complete, remembered. If its last event was already read, the connection is closed all the same. | The turn is dropped at once. A connection whose turn was read to its last event is kept for the next one. | The client asked for none of the rest; the next turn sends its whole input. |
| Completed response without `output` | Fails the client's stream when the response is to be remembered. | The response reaches the client and nothing is remembered. | The memory is Floway's own affair. |
| Closing a WebSocket to an upstream | Waits until the close frame is written. | The frame is written in the background. | A stalled upstream delays no turn. |
| Search backend answers that are not JSON | The message quotes V8's parse error. | It quotes the binary's parse error. | Diagnostic text; the error code is the same. |
| Internal error report | `name`, `stack` and `cause` of a JavaScript `Error`. | The same fields: `name` is `Error`, `stack` is the chain of causes, with a backtrace when `RUST_BACKTRACE` is set. | Diagnostic text for the operator. |
| Fractional token counts | A usage count that is no whole number, such as `1.5`, fails the request internally. | The whole part is recorded. | The client gets its answer; no real upstream sends one. |
| Token counts spelled `7.0` | Not recorded from a body that is not streamed, though they are from a stream. | Recorded from both. | The same number; Python servers spell floats so. |
| Rest of a body after its protocol ended | Reads it to its end, however long that takes, before the request is written down. | The same in the background, for at most 5 seconds. | An upstream that leaves its connection open delays no record. |
| Request cut off during the upload | Handled as a request without a body, which the client no longer sees refused. | Recorded as aborted, with status 499. | Says what happened. |
| `Retry-After` with a two-digit year | `Date.parse` rules. | RFC 9110 §5.6.7: at most 50 years ahead. | Only an obsolete date format reaches it. |
| Multipart bodies with unusual headers | Parsed by undici, which applies `content-transfer-encoding: base64`. | Parsed by the binary, which reads `filename*` and leaves the content as sent. | RFC 7578 §4.7 deprecates the header; no client of these APIs sends it. |
| Percent-encoded fixed path segments | `/v1/%65mbeddings` finds the route. | 404. | No client encodes unreserved characters. |
| Chat request without `messages` | Fails with an internal error (500). | Forwarded, for the upstream to refuse. | The client learns what is wrong. |
| Chat chunk without `choices`, or a choice without `delta` | Fails the response with an internal error. | Read as having none. | Some OpenAI-compatible servers leave the `delta` out of the last chunk. |
| `cached_tokens: null` in a chat upstream's usage | Fails the response with an internal error. | Counted as none. | Servers built with Python state an unset field so. |
| Custom tools for a model with the Mistral dialect | Fails with an internal error unless the option to lower them is on. | Forwarded without what Mistral does not know. | The upstream says what it refuses. |
| Block without a text in the `system` of a Messages request | Fails with an internal error (500) if the option to strip the billing attribution is on. | Dropped, as one with an empty text is. | Only a request that Anthropic refuses has one. |
| Domain of the native Messages web search that is no text | Fails with an internal error (500). | Ignored. | Only a request that Anthropic refuses has one. |
| `message_delta` of a Messages upstream whose usage lacks `output_tokens` | Forgets the count that `message_start` stated. | Keeps it, which is what the response says. | The output of some compatible servers was not billed. |
| Dates in Google Search's `timeRangeFilter` | Whatever `Date.parse` of V8 reads. | ISO 8601 and RFC 3339, as Google's API documents; another date is refused as invalid. | A client of Google's API sends nothing else. |
| `cachedContentTokenCount: null` in a Gemini upstream's usage, `cached_tokens: null` in a Responses upstream's | Fails the response with an internal error. | Counted as none. | Servers built with Python state an unset field so. |
| `response.created` without `output` from a Responses upstream | Fails with an internal error (500). | Read as an empty output. | The events that follow state the items. |
| Whole numbers spelled `2.0` in a Codex search request | Refused ("expected number, received object"), or ignored in a `recency`. | Read as the number. | The same JSON number. |
| Codex search passed on to an upstream | Known fields first, in the order of the schema. | The order of the client. | Same JSON object. |
| Arguments of a call to a tool that Floway runs in Responses | Repaired even when they are valid JSON, which can change them: `{"q":["a [b"]}` becomes `{"q":["a",["b"]]}`. | Parsed, and repaired only if that fails. | Searches for text with an unclosed bracket were refused as malformed. |
| Numbers in search commands passed on to an upstream | JavaScript doubles: `1.0` as `1`, large ones rounded. | As the model spelled them. | Same JSON value, without the loss. |
| `search_context_size: null` of a web search tool in Responses | Fails with an internal error (500). | Taken as not stated. | The published schema allows null. |
| `allowed_tools` choice without `tools` in Responses, with a tool that Floway runs | Fails with an internal error (500). | Forwarded, for the upstream to refuse. | The client learns what is wrong. |
| Recompressed images | sharp (libvips) makes the WebP. | libwebp of the same quality after a Lanczos resize, so other bytes with the same dimensions. Cached images of the Node target stay valid. | The model sees the same picture. |
| Pictures that the Node target distorts or refuses | `image-size` ignores that an AVIF is turned, sharp squeezes one that is also cropped into the edges it had before, and refuses animated ones. | A turned AVIF is measured and drawn as it is shown; of an animated one, the first picture is taken. | The model sees the picture as people do. |
| SVG text | Drawn with the fonts that fontconfig finds; the image of the Node target has none. | Drawn with the fonts of the system, also none in the image. | Same outcome. |
| Pictures in the colors of print (CMYK) | libvips turns them into RGB by a color profile. | By the plain formula, so blues and greens come out brighter. | Rare in prompts; the picture is the same. |
| TIFF files compressed as WebP inside | Read. | Refused like a picture that cannot be read. | No decoder in Rust; hardly any program writes them. |
| Gemini requests without `contents` | With the instruction role `user`, a 500 of the gateway. | Forwarded with the instructions as their only content. | The upstream says what is wrong with a request. |
| Wording of a refused inline image | What V8 says about base64, what sharp says about the picture. | What this binary's decoders say, after the same `Failed to decode input image:`. | Status, code and parameter are the same. |
| Gemini event without `modelVersion` or `responseId` in a later turn of a hosted tool | Sent on without them until the turn states its own. | Filled in from the turn before. | A client sees one response, which has one model. |
| Commits of what requests leave behind | Usage, performance and the request log take four or five transactions per request. | They are written together, with those of other requests that finish within 50 ms (`Repo::record_in_background`), so that the next request need not wait for them. | The rows are the same, up to 50 ms later. After a crash the last requests are missing as a whole instead of in part. |
| Copilot's catalog with members of another type | Fails the listing of all models. | A member that cannot be read is taken as absent. | One odd entry does not take the others away. |
| Copilot: `allowed_tools` without `tools`, or an `agent_message` whose `content` is no list | Fails with an internal error (500). | Forwarded, for Copilot to refuse. | The client learns what is wrong. |
| Idle client connections | Closed after 5 seconds without a request (`keepAliveTimeout`); request heads may take 60 seconds. | One limit of 60 seconds for both. | A proxy in front meets fewer connections that close as it reuses them. |
| ChatGPT quota with an impossible reset time | Fails the request that carried it. | Kept as a quota without a reset time. | The request itself succeeded. |
| Order of the headers a proxied WebSocket upstream answered with | As sent. | By name, as for a connection without a proxy. | Only a dump shows them. |
| Attestation statements of passkeys | Signatures of `packed`, `tpm`, `android-key`, `android-safetynet`, `apple` and `fido-u2f` statements are checked. | Read, not checked. | Floway asks for none (`attestationType: 'none'`), and nothing depends on the maker of the authenticator. |
| `nodeVersion` and `heapUsedBytes` of `/api/system/status` | Node's. | `null`. | There is no Node. |
| JavaScript's own words for malformed control-plane input | E.g. `Cannot read properties of undefined (reading 'length')` with status 400. | What is missing, with the same status. | Only the wording differs. |
| Malformed bodies of `/api/setup` | Zod's own error object with every issue, as nothing else in the control plane answers. | `{"error": "<first issue>"}` with the same status, as on every other route. | The dashboard shows a text. |
| A request-log export that fails midway | Logged, and the download ends as if it were complete. | The connection is broken off. | Nobody takes a part for the whole. |
| Failures of a setup script in the log | The name and stack of the error. | Which step failed. | Neither may tell the token or the API key. |
| `list-models` right after an upstream was created or saved | 409 `Upstream changed during models refresh` whenever the server's own refresh, which starts at the same time, is stored first. | The listing. | The dashboard shows the 409 as a failure on the page of the new upstream. |
| Control-plane changes that meet each other | Several statements with a check for a conflict in between. | Each request's reads and writes are one step for the database. | The same answers without the races. |
| Upstreams in answers of the control plane | The members of configurations, states and `option_defaults` in the order each vendor's code writes them. | The same members, some in another order. | Same JSON objects. |
| Expiry dates in an imported ChatGPT account | Whatever `Date.parse` of V8 reads, such as `Feb 1 2026`. | Unix seconds or ISO 8601, as the form says. | Exported files hold nothing else. |
| `content-type` in the text of a failed models refresh | `text/plain;charset=UTF-8` for an upstream that sent none. | Only what the upstream sent. | Added by JavaScript's `Response`. |
| Usage and balance of Ollama that fail together | The first to fail is told. | The usage's error is told. | Only which of two errors is shown. |
| Imports of a backup that fail midway | What was stored before the failure stays; in `replace` mode the previous data is gone by then. | All or nothing: one transaction. | Same answers; nobody wants half a database. |
