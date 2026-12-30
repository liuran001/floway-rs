# Moving from the original Floway

For a server that runs the original Floway (the TypeScript project, on Node.js,
in Docker, Podman or from source). The Rust server opens the same database and
files directory, so nothing is exported or converted: stop the one, start the
other on the same data.

Accounts, passwords, sessions, API keys, upstreams, permissions, usage and
stored conversations stay as they are, and clients keep their address and key.

This way was tried with 0.1.0 and the original as of 2026-12-29, there and back.

## Before you start

- **Plugins are not run.** Upstreams that a plugin provides stay in the database
  and do nothing.
- **Floway on Cloudflare Workers cannot be moved this way.** Its data is not in
  a file, and the backups of the dashboard have another format.
- **Requests recorded in detail do not open in 0.1.0** if the original is of
  2026-12-29 or newer, which stores them differently. Later versions store them
  the same way, and remove the ones of the older form at their first start, as
  the original does. This only concerns API keys that have recording turned on;
  usage and statistics are not affected.
- The first start adds tables to the database. The original ignores them.

Everything else that differs is in [compat-contract.md](compat-contract.md),
under "Intentional departures".

## Docker Compose

In the directory of the original Floway:

1. Stop it. Only one of the two may have the database open.

   ```bash
   docker compose -f docker/docker-compose.yml stop
   ```

2. Back up the data. `docker volume ls` shows the name of the volume, which is
   `floway_floway-data` unless you changed it.

   ```bash
   docker run --rm -v floway_floway-data:/data:ro -v "$PWD":/backup busybox \
     tar -czf /backup/floway-data.tar.gz -C /data .
   ```

3. In `docker/docker-compose.yml`, put the image in the place of `build`, and
   change the health check, since there is no `node` in the image. Volume, port
   and `environment` stay.

   ```yaml
   services:
     server:
       image: ghcr.io/liuran001/floway-rs:0.1.1
       healthcheck:
         test: ["CMD", "wget", "-q", "-O", "/dev/null", "http://127.0.0.1:8788/api/health"]
   ```

4. Start it with the same `ADMIN_KEY` as before.

   ```bash
   ADMIN_KEY=… docker compose -f docker/docker-compose.yml up -d
   ```

## Podman Quadlet

Stop the service, back up the volume, and change two lines of
`floway.container`; then `systemctl --user daemon-reload` and
`systemctl --user restart floway`.

```ini
Image=ghcr.io/liuran001/floway-rs:0.1.1
HealthCmd=["wget", "-q", "-O", "/dev/null", "http://127.0.0.1:8788/api/health"]
```

## Without a container

Stop the original, copy its database and files directory somewhere safe, and
start the binary of the [release](https://github.com/liuran001/floway-rs/releases)
with the environment it had:

```bash
NODE_ENV=production HOST=0.0.0.0 PORT=8788 ADMIN_KEY=… \
FLOWAY_DB_PATH=/path/to/floway.db FLOWAY_FILES_DIR=/path/to/files ./floway
```

Leave out `FLOWAY_MIGRATIONS_DIR` and `FLOWAY_WEB_DIST_DIR`: both are in the
binary.

## Checking

- `curl http://localhost:8788/api/health` answers `{"status":"ok","service":"floway"}`.
- The dashboard opens, and you are still signed in.
- A request with an existing API key goes through.

## Going back

Stop the Rust server, undo the change of the image or the program, and start the
original on the same data. What was recorded meanwhile stays. But the original
does not know what only the Rust server has:

- **Accounts you disabled can sign in again**, and their API keys work again.
  Delete the accounts, or disable their keys, before you go back.
- **Two-factor codes are not asked for**, and passkeys and sign-ins with GitHub
  or LINUX DO do not work. Accounts without a password cannot sign in.
- **Rules about groups of upstreams** are unknown to it: it refuses the requests
  of everyone they are for. Remove them first.
- **Cloudflare upstreams** that list the hosted models have only the models you
  added yourself there. Add those you need by hand first.
- **Google AI Studio upstreams** are not served. Add a custom upstream with the
  same key and `https://generativelanguage.googleapis.com/v1beta/openai/` first.
- Requests that 0.1.0 recorded in detail do not open. Those of later versions do,
  in an original of 2026-12-29 or newer.

To have everything as it was before the move instead, restore the backup.
