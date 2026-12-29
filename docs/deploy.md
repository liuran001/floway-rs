# Deploying

The Rust server is one static file. If you have a server already, see how to
move [from the original Floway](migrate-from-floway.md) or
[from New API](migrate-from-new-api.md).

## Building

On Linux or WSL:

```bash
scripts/setup-linux-cross.sh     # once: zig and cargo-zigbuild, in the home directory
node scripts/build-web.mjs       # the dashboard, from the source of FLOWAY_COMMIT
scripts/build-linux.sh           # dist/linux-amd64/floway, dist/linux-arm64/floway
scripts/smoke.sh dist/linux-amd64/floway
```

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

## A faster database

With `FLOWAY_SQLITE_JOURNAL_MODE=wal` the server gives the database a
[write-ahead log](https://www.sqlite.org/wal.html): requests are read while
others are written, and each write waits for the disk once instead of several
times. It needs a local disk, not a network share.

The file keeps this mode, also for the original Floway, which can read it.
`delete` goes back to the usual one. While the server runs, the last writes are
in `floway.db-wal`, so **copy that file along with `floway.db`**, or stop the
server first: then everything is in `floway.db`.

## Without a container

`docker/systemd/floway.service` runs the binary as a systemd service: copy the
binary to `/usr/local/bin/floway`, put the environment into `/etc/floway.env`
(`ADMIN_KEY=…`, readable by root only), then
`systemctl enable --now floway`. The data is in `/var/lib/floway`.

For Podman Quadlet there are `docker/systemd/floway.container.example` and
`floway-data.volume`.
