# Floway sync ledger

This repository ports the Floway TypeScript server to Rust while the
TypeScript server keeps evolving. `FLOWAY_COMMIT` names the Floway commit the
Rust code is synced to; every server change Floway gains after that commit must
be ported before it moves on.

## Procedure

1. `node scripts/floway.mjs`, then `git -C .tools/floway fetch origin && git -C .tools/floway log --oneline HEAD..origin/main`
2. For each commit, read its diff and classify it:
   - **server**: touches `gateway/`, `libs/`, `upstreams/*/{shared,runtime,control-plane}`, or `platforms/node` — port it;
   - **migration**: adds a file under `gateway/repo/migrations` — copied and embedded once `FLOWAY_COMMIT` moves; port any code that reads the new schema;
   - **web**: touches `web/` or `upstreams/*/web` only — nothing to port; the dashboard is rebuilt from that source (`node scripts/build-web.mjs`; if
     `web/dashboard.patch` no longer applies, renew it);
   - **dropped**: touches only `platforms/cloudflare`, `gateway/plugins`, `tools/plugin-sdk`, or CI of the TypeScript repo — record it, port nothing.
3. `node scripts/floway.mjs sync <last ported commit>`, and append a row below.
4. Commit without pull request numbers, links to the original project or
   `@` names in the message: GitHub shows such commits on its pull requests. The
   same goes for commits taken into the fork.

## Ledger

| Synced to | Date | Ported | Notes |
|---|---|---|---|
| `6b60af758d027a5e37966d99d2bb7cecad715e24` | 2026-12-21 | baseline | Rewrite starts from this commit. |
| `a91561950a7efef6ef072a760c8269eb2f121000` | 2026-12-21 | nothing (web) | Sidebar collapse animation, overview cards. |
| `539572c0588fa511004fe686edc30cc32fccc6ea` | 2026-12-21 | nothing (web) | Relative timestamps clamp to now in the dashboard; server untouched, goldens stay valid. |
| `d4b4f0174692ad9a08837bdeeeb38402531efd93` (the fork's `539572c` and four commits of Menci/Floway) | 2026-12-23 | b2fb0bc (#945) collaboration tools of the Responses API for translated targets, 9e11c55 (#947) models and prices of Copilot, 5e68ad5 (#948) instruction role `user`, d4b4f01 (#949) no dashboard page for unknown files | Export version 39, catalog revision 45. Not ported: a58b798 (#803), which makes requests of other clients look like those of Claude Code. The fork has it since `fd1815a`, after this commit, so the dashboard built from here does not offer it. |
| `63524d6739b59b89951fcce2c435eb5188340ff0` | 2026-12-23 | `upstreams/claude-code` subscription upstream (OAuth, setup-token, credentials.json import, token refresh, usage probe, `/v1/models`, pricing, Anthropic Messages pipeline), `fd1815a` (#803) Claude Code 2.1.333 client profile and Custom upstream client emulation, `b3345d9` backup site settings fix (web), `63524d6` web i18n cleanup | Dropped: `2f75cd2` (plugins host-compat table). Dashboard rebuilt with Claude Code upstream and Custom client emulation enabled. |
| `72fb98a64cfd53b68e6f06b67fe7ed2aef9457a8` | 2026-12-23 | A decision model configured by hand keeps its `decisionTarget`. | Everything the original project has up to `3388620` is in the fork. |
| `ecae0c4d93f5f4ba581dd8e777fbe1cf388efce6` | 2026-12-24 | nothing (web) | The dashboard asks for a page's files, the session and its data at once instead of one after another. Of a session's requests one a minute is written down here, every one of them there. |
| `39dc6a253af2fcdb5e74035a0512ade25dbea1d5` | 2026-12-24 | nothing (web) | The dashboard opens pages from what the browser kept of them and refreshes them behind that. A service worker, `/service-worker.js`, opens it without waiting for the gateway; like every file outside `/assets/` it is served to be asked for again on every visit. |
| `201b4706175b834a9bae1ce149afa21bef0ec49b` | 2026-12-25 | nothing (web) | The charts answer the pointer without drawing themselves again, and their callout lists every model. |
| `a12b772d8cb75648e457d99054a89fb63f643b69` | 2026-12-26 | `upstreams/kimi-code`: each pool of an account's usage may be missing, and the old counters may stand next to any of them. | |
| `a1eb0b873d3395b2028bba5409069efac095907c` | 2026-12-26 | `gateway/repo/migrations/0130_invitation_codes.sql` | The tables of invitation codes and of who may register, which only this server reads and writes. |
| `593cc291b9f8f0fe713b07ade2948e668ae59e35` | 2026-12-26 | `gateway/repo/migrations/0131_registration_access.sql` | What a code is for, its note, and what the accounts made with it, or without one, start with. Only this server reads and writes it. |
| `ee199943530eb0dca8edd47d3fd0445bef7cebe0` | 2026-12-26 | nothing (web) | A dialog gives the focus back as it closes, so the one it was opened from works on and the toast after it goes away. |
| `4c626a49fc585fe11f348e17c67c784cf8b79a17` | 2026-12-28 | `gateway/repo/migrations/0132_upstream_groups.sql` | Groups of upstreams, what they share and how they take requests. Only this server reads and writes it. |
| `d548ae3f8bf0216ae1841036238a7796afa77f35` | 2026-12-28 | `gateway/repo/migrations/0133_delegation.sql` | Who is under whom, who keeps which group and who may invite. Only this server reads and writes it. The fork's main has this and the row above as `41188dc` and `39a1cac`. |
| `dbd2be6a92c720ec823649e4deec7e8079c36700` | 2026-12-28 | `f9b1a5b`: numbers are read whichever way they are spelled (`2.0`, `1e0`) and keep their spelling where they are passed on: `libs/json` (`as_safe_integer`), images, rerank, `created`, positions and indexes in translation, `/alpha/search`, hosted image generation, the turn metadata of ChatGPT; the usage of several Responses turns states `total_tokens` only if each of them did. | Not ported from it: failing an answer because of its usage, and the spelling of numbers in the fingerprint of a conversation (see the departures in `docs/compat-contract.md`). Already here: trials of upstreams (`b42d8f4`, `60f63d1`), whose pages now come from the fork, and the end of a request whose caller has left (`0ad2c19`, `b86bb9f`). Dashboard only: `f3b1907`, `6501eee`, `1c3bd09`, `dbd2be6`; `b5e54bc` is for the fork's Cloudflare upstream, which reads `n` alike here. `scripts/golden/agent-protocols.mts` no longer runs against this commit, since its answers lack counts; its vectors are those of the commit before. Everything the original project has up to `4ae8297f6` is in the fork. |
| `b9351be0b0512b95b581bc9e53987ba06e3a0dbe` | 2026-12-28 | `629720e` (#963): a Custom upstream with `x-goog-api-key` and no path of its own for the model list is asked at `/v1beta/models` | `b9351be` (#964) needs nothing here: a reader that leaves ends the rendering of a record, which a test now holds to. Not in the fork yet: the dashboard changes of the original project's #958, of which `web/dashboard.patch` has an earlier form, and #962. |
| `c691ea0c2d13dee091863355ec9dd06ae8645b22` | 2026-12-28 | nothing (web) | #958 as the original project took it, instead of the earlier form in `web/dashboard.patch`: the sidebar collapses in 200 ms, clipped rather than narrowed. #962: spacing, sidebar and its icons as in the settings of Windows 11; the pages of the patch follow. Everything the original project has up to `7c1b49a0b` is in the fork. |
| `1a1b7d51c936ec3d1c60188e8b9262a2e36d7cf4` | 2026-12-29 | `89cb82e`: large bodies of recorded requests are written to files of their own as they pass, once each, and `gateway/repo/migrations/0123_dump_record_blobs.sql` keeps track of them (it removes the recorded exchanges of the older form). `fca4917`: a Custom upstream's model list is read page by page, with the cursors of Anthropic and OpenAI. `54d999f`: image generation in Responses goes through the hosted shim for ChatGPT upstreams unless set otherwise; the revision of the model catalog is 46. | `7bbfa6e` needs nothing here, where stored items are compared by their hash. Dashboard only: `ea7e46d`, `351a1f3`, `58250a9`; `1a1b7d5` is a test. The migration keeps the number it has in the original project, which the fork already used once: both run, since they go by their file names. The dashboard loads no plugins, so `ea7e46d` changes nothing in it here. |
| `0df5e96f399d1b7fe1a4f99d9be8df08537fd10b` | 2026-12-29 | `2dc5a39`: `reasoning.effort: "none"` reaches DeepSeek as it is on Responses, instead of as `thinking: { type: "disabled" }`. `3cc2585`: going on from a stored response only writes what a store does not hold yet or holds as of an earlier day; an item given twice in one batch keeps the later day. | Of `3cc2585`, comparing stored items by the hashes in their rows was here already, so that departure is gone from `docs/compat-contract.md`. Dashboard only: `0df5e96`. |
