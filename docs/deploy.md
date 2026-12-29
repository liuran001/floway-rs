# Deploying, and moving from the Node server

The Rust server is one static file. It reads the same environment variables,
opens the same database and files directory, and answers the same HTTP surface as
the Node server, so moving is a matter of starting the other program on the same
data. What it answers differently is in [compat-contract.md](compat-contract.md).

## Building

On Linux or WSL:

```bash
scripts/setup-linux-cross.sh     # once: zig and cargo-zigbuild, in the home directory
node scripts/build-web.mjs       # the dashboard, from the source of FLOWAY_COMMIT
scripts/build-linux.sh           # dist/linux-amd64/floway, dist/linux-arm64/floway
scripts/smoke.sh dist/linux-amd64/floway
```

## Moving

Before:

- Plugins are not run.
- The Node server must be at the commit `floway version` names, or an older one:
  the Rust server applies the migrations up to there at its first start, as the
  Node server would.

Then:

1. Stop the Node server. Only one of the two may have the database open.
2. Back up `floway.db` (and `floway.db-journal`, should there be one) and the
   files directory.
3. Start the Rust server with the same environment on the same data. With
   Docker, the image takes the place of the old one: volume, port and
   `environment` stay; the health check has to change, since there is no `node`
   in the image (see `docker/docker-compose.yml`).
4. `/api/health` answers, the dashboard opens, and a request with an existing API
   key goes through. Sessions stay signed in.

`FLOWAY_MIGRATIONS_DIR` and `FLOWAY_WEB_DIST_DIR` are not needed: both are in the
binary. Do not carry their values over from the Node image.

## Going back

Stop the Rust server and start the Node server of the same commit on the same
data. The Rust server adds no migrations of its own and writes rows the Node
server reads, so nothing has to be restored, and what was recorded meanwhile
stays.

## Docker

Every release has an image for x64 and arm64:

```bash
docker run -d --name floway -p 8788:8788 -v floway-data:/data -e ADMIN_KEY=… ghcr.io/liuran001/floway-rs:latest
```

To build it from the binaries in `dist/` instead:

```bash
docker build -f docker/Dockerfile -t floway .
ADMIN_KEY=… docker compose -f docker/docker-compose.yml up -d
```

To build here and run elsewhere, without a registry:

```bash
docker save floway | gzip | ssh host 'gunzip | docker load'
```

## Without a container

`docker/systemd/floway.service` runs the binary as a systemd service: copy the
binary to `/usr/local/bin/floway`, put the environment into `/etc/floway.env`
(`ADMIN_KEY=…`, readable by root only), then
`systemctl enable --now floway`. The data is in `/var/lib/floway`.

For Podman Quadlet there are `docker/systemd/floway.container.example` and
`floway-data.volume`.
