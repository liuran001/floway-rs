# P4: translating between protocols

`bench/micro/translate.mts` against
`crates/libs/translate/examples/translate_speed.rs`, on the same inputs. Windows
11, idle, one thread, Node 26.15.1; the Rust side uses mimalloc, as the server
does. Medians of 30 rounds after 10 to warm up, in milliseconds.

- **Request**: 400 turns with a tool call and its result each, 3 MB, from its
  text to the text of the translated request.
- **Response**: 5,000 text deltas and a tool call of 4 KB, from the text of each
  frame to the text of each event, with the sidecar at the end.

| Client <- upstream | Request, Node | Request, Rust | Response, Node | Response, Rust |
|---|---:|---:|---:|---:|
| Messages <- Chat Completions | 14.3 | 4.0 | 40.0 | 11.2 |
| Responses <- Chat Completions | 12.8 | 3.6 | 37.6 | 12.8 |
| Chat Completions <- Messages | 12.3 | 3.9 | 27.2 | 9.9 |
| Responses <- Messages | 12.8 | 4.6 | 34.5 | 8.8 |
| Messages <- Gemini | 17.6 | 4.6 | 43.0 | 11.2 |

So a request takes 2.7 to 3.8 times less, and a response 2.7 to 3.9 times less.
Eight times the deltas take seven to nine times as long, so nothing grows with the
square of the length.

The first run found that the Rust side hashed the whole text again for each of its
deltas when it made the sidecar, which cost 30 ms of 42.
