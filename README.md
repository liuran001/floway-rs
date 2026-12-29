# floway-rs

### 此项目纯实验性质，纯 AI Slop 无人工介入代码
### 仅供测试，不保证稳定性，切勿在生产环境使用
### 请不要将此项目的任何问题向上游进行反馈

[Floway](https://github.com/Menci/Floway), the LLM gateway, as a Rust
server: one static binary for Linux with the dashboard, the database migrations
and the CA list inside. It takes the place of the Node server on the same
database, files and environment variables, and the Node server can take over
again. Plugins and the Cloudflare target are left out.

## Installing

The [releases](https://github.com/liuran001/floway-rs/releases) have the binaries
for Linux x64 and arm64; the image is `ghcr.io/liuran001/floway-rs`.

## Building

On Linux or WSL, with Rust, Node.js and pnpm:

```bash
scripts/setup-linux-cross.sh     # once: zig and cargo-zigbuild, in the home directory
node scripts/build-web.mjs       # the dashboard
scripts/build-linux.sh           # dist/linux-amd64/floway, dist/linux-arm64/floway
```

The dashboard is not part of this repository. `build-web.mjs` builds it from the
source of the Floway commit in `FLOWAY_COMMIT`, which it downloads into
`.tools/floway`. `cargo build` works without it and serves the API only.

## Running

```bash
ADMIN_KEY=... NODE_ENV=production HOST=0.0.0.0 ./floway
```

Data goes to `./data` unless `FLOWAY_DB_PATH` and `FLOWAY_FILES_DIR` say
otherwise. `docker/` has an image, a compose file and systemd units.

## Documentation

- [Deploying](docs/deploy.md)
- [Moving from the original Floway](docs/migrate-from-floway.md)
- [Moving from New API](docs/migrate-from-new-api.md)
- [What is kept compatible, and what differs](docs/compat-contract.md)
- [Floway commits ported so far](SYNC.md)

## License

[MIT](LICENSE)
