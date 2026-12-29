# Repository Agent Guide

Floway in Rust: a single static binary that replaces the Floway Node server in
place. The TypeScript Floway at the commit in `FLOWAY_COMMIT` remains the behavioral
reference; `node scripts/floway.mjs` checks it out into `.tools/floway`.

## Requirements

| Scope | Requirement |
|---|---|
| Compatibility | Every change keeps `docs/compat-contract.md` true; a new compatibility surface gets a row and a check. |
| Reference behavior | Port behavior from the pinned TypeScript source, not from memory or from upstream API docs alone; cite the TS file a port comes from in the module docs. |
| Layout | Mirror the TypeScript package layout: `gateway/<pkg>` → `crates/gateway/<pkg>` (`floway-gateway-<pkg>`), `libs/<pkg>` → `crates/libs/<pkg>` (`floway-<pkg>`), `upstreams/<vendor>/<role>` → `crates/upstreams/<vendor>-<role>`; `platforms/node` → `crates/floway`. |
| Sync | Port every Floway server change before moving `FLOWAY_COMMIT`, and record it in `SYNC.md`. |
| Migrations | Never add a migration in this repository while the Node target can still be rolled back to; schema changes land in Floway first. |
| Copied files | Change `LICENSE`, the migrations, the setup installers and the Codex catalog in Floway only; `node scripts/floway.mjs sync <commit>` copies them and `check` compares them. |
| Dropped surfaces | Plugins and the Cloudflare target are out of scope; do not port them. |
| Errors | Propagate failures with their original error chain (`anyhow::Context`); never swallow an error except where the TypeScript source documents why. |
| Vendor constants | Keep the reference URL comment of every vendor constant and wire workaround when porting it. |
| Product name | Write **Floway** in prose, comments, test names and logs. |
| Completion | Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` before claiming completion. |

## Index

| Category | Entry | Overview |
|---|---|---|
| Binary | `crates/floway` | CLI, startup sequence, configuration, embedded dashboard serving. |
| Workspace | `crates/gateway/*` | Gateway packages (`access-control`, `agent-setup`, `contracts`, `control-plane`, `dial`, `repo`, `runtime`). |
| Workspace | `crates/libs/*` | Foundation libraries (`http`, `json`, `platform`, `poly-hash`, `pricing`, `protocols`, `proxy`, `translate`). |
| Docs | `docs/compat-contract.md` | Drop-in compatibility requirements and their checks. |
| Docs | `docs/migrate-from-floway.md`, `docs/migrate-from-new-api.md` | How users move from the original Floway and, with `scripts/from-new-api.mjs`, from New API. |
| Docs | `SYNC.md` | Floway commits ported so far. |
| Scripts | `scripts/setup-linux-cross.sh`, `scripts/build-linux.sh`, `scripts/smoke.sh` | musl cross toolchain setup, Linux x64/arm64 release builds, and a smoke test of a built binary. |
| Bench | `bench/` | Node target vs Rust under identical load (`run.mjs`); dated results in `bench/results/`. |
| Scripts | `scripts/floway.mjs`, `scripts/build-web.mjs` | The Floway checkout and the files copied from it; the dashboard, built from that source with `web/dashboard.patch`. |
| Scripts | `scripts/golden/*.mts` | Regenerate `*.generated.json` golden vectors from the TypeScript implementation at `FLOWAY_COMMIT` (`FLOWAY_TS_DIR`). |
| CI | `.github/workflows/ci.yaml` | Format, lint, test, release builds, and the gated parity check. |
| CI | `.github/workflows/release.yaml` | On a tag `v<version of crates/floway>`: runs CI, then publishes the image to ghcr.io and the GitHub release. |
| Parity | `parity/` | Records goldens from the Node target and checks a target against them; `expected-pass.txt` lists the gated scenarios. |
