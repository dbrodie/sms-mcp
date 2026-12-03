# Running sms-mcp in Docker

The image runs the `sms-mcp` release binary on a headless Linux host. Everything else about the
service (commands, tools, env vars) is in the [README](../README.md).

## The image

- **Build stage:** `rust:1-bookworm`, `cargo build --release --locked`. Crates and the
  `phonelink-engine` git dependency are fetched from the network at build time.
- **Runtime stage:** `gcr.io/distroless/cc-debian12:nonroot`: glibc and libgcc only, no shell,
  no package manager. It runs as UID/GID `65532` (non-root).
- **No `ca-certificates`.** All TLS goes through rustls with the compiled-in `webpki-roots`
  (reqwest `rustls-tls`, tokio-tungstenite `rustls-tls-webpki-roots`). There is no
  `rustls-native-certs` or OpenSSL in `Cargo.lock`, so the system trust store is never read.
  SQLite is bundled.
- **Defaults:** `SMS_MCP_STATE_DIR=/state`, `SMS_MCP_DATA_DIR=/data`, `SMS_MCP_DEVICE_NAME=sms-mcp`.
  `/state` and `/data` are `VOLUME`s, owned by `65532` with mode `0700`. The entrypoint is
  `sms-mcp` and the default command is `serve` (stdio).
- **Trade-off:** distroless has no shell, so you can't `docker exec … sh` to look around. If you
  need that, swap the runtime base for `debian:bookworm-slim`. The binary needs nothing else.
  You'd still not need `ca-certificates`.

`SMS_MCP_DEVICE_NAME` is set because a container's host name is its random ID. Without it, the
phone would show a meaningless PC name. Change it with `-e SMS_MCP_DEVICE_NAME=…` before the first
`login`.

## Build

```sh
docker build -t sms-mcp:local .
```

The release build takes a few minutes; the engine is a large workspace. If the linker gets killed
(out of memory), give Docker more RAM, or build with `CARGO_BUILD_JOBS=2`.

## The volumes are sensitive

`/state` holds the device keys, the Microsoft sign-in tokens and the phone pairing. Anyone with a
copy can act as this PC towards your Microsoft account and phone. `/data` holds a copy of your SMS.
Treat both like a password vault:

- Use named volumes (as below), or host directories that only you can read.
- With a host bind mount, the directory must be owned by `65532` (`sudo chown -R 65532:65532 DIR`),
  since the service enforces `0700` dirs and `0600` files and runs as that UID.
- Back up `/state`. Losing it means signing in and pairing again.
- Only one `sms-mcp` process may use a state volume at a time (a lock enforces it). Stop `serve`
  before running `login` or `pair`.

## First-time setup: login and pair

Both commands are interactive and need a terminal, so use `-it`:

```sh
docker volume create sms-mcp-state
docker volume create sms-mcp-data

docker run --rm -it -v sms-mcp-state:/state -v sms-mcp-data:/data sms-mcp:local login
docker run --rm -it -v sms-mcp-state:/state -v sms-mcp-data:/data sms-mcp:local pair    # QR code; 'm' for link + PIN
docker run --rm     -v sms-mcp-state:/state -v sms-mcp-data:/data sms-mcp:local status  # offline check
```

Without `-it` (or with `-i` and piped stdin), `login` stops at once:
``sms-mcp: `sms-mcp login` is interactive and stdin is not a terminal. Run it with a TTY, …``.
`pair` first checks the sign-in, so before `login` it says ``not signed in: run `sms-mcp login` first``.

Note: the `login` web step (turning `SIGNIN-REQUEST {...}` into the pasted JSON) has no helper
yet; see the README.

## Run the service

**stdio** (an MCP client launches the container and talks over stdin/stdout; `-i` but no `-t`):

```sh
docker run --rm -i -v sms-mcp-state:/state -v sms-mcp-data:/data sms-mcp:local serve
```

For example, an MCP client config entry:
`{"command": "docker", "args": ["run", "--rm", "-i", "-v", "sms-mcp-state:/state", "-v", "sms-mcp-data:/data", "sms-mcp:local"]}`

**HTTP** (long-running; MCP at `http://HOST:8080/mcp`). Binding `0.0.0.0` inside the container is
non-loopback, so a bearer token of at least 16 characters is required:

```sh
openssl rand -hex 32 > http-token.txt && chmod 600 http-token.txt
docker run -d --name sms-mcp --restart unless-stopped \
  -v sms-mcp-state:/state -v sms-mcp-data:/data \
  -e SMS_MCP_HTTP=0.0.0.0:8080 \
  -e SMS_MCP_HTTP_TOKEN="$(cat http-token.txt)" \
  -p 127.0.0.1:8080:8080 \
  sms-mcp:local
```

Clients send `Authorization: Bearer <token>`; without it they get 401. Passing the token by env var
shows it in `docker inspect`. The token-file variant (`SMS_MCP_HTTP_TOKEN_FILE=/run/secrets/…`
plus a read-only mount) avoids that, but on Linux the file must be readable by UID 65532
(`sudo chown 65532 http-token.txt; chmod 400 http-token.txt`).

The server speaks plain HTTP. Publish it on `127.0.0.1` as above, or put a TLS reverse proxy in
front before exposing it on a network. If the proxy forwards a different `Host`, nothing changes:
network-bound servers accept any `Host` unless `SMS_MCP_ALLOWED_HOSTS` is set.

**Compose:** `compose.yaml` runs the HTTP variant with named volumes and the token as a compose
secret read from `./http-token.txt` (git-ignored). Do the first-time setup with
`docker compose run --rm sms-mcp login` / `pair`, then `docker compose up -d`.

## Environment variables

| Variable | Image default | Meaning |
|---|---|---|
| `SMS_MCP_STATE_DIR` | `/state` | Secrets and identity |
| `SMS_MCP_DATA_DIR` | `/data` | Synced phone data (SQLite) |
| `SMS_MCP_DEVICE_NAME` | `sms-mcp` | The PC name the phone shows |
| `SMS_MCP_HTTP` | unset (stdio) | e.g. `0.0.0.0:8080` for HTTP |
| `SMS_MCP_HTTP_TOKEN` / `SMS_MCP_HTTP_TOKEN_FILE` | unset | Bearer token (required for HTTP in a container) |
| `SMS_MCP_ALLOWED_HOSTS` | unset | Restrict the accepted `Host` headers |
| `SMS_MCP_ALLOW_SEND` | off | `1` to enable `send_sms` |
| `SMS_MCP_LOG` / `RUST_LOG` | `warn,sms_mcp=info` | Log filter (logs go to stderr) |

## What is verified

Run on 2026-11-18, Docker 29.2.1 on macOS (Docker Desktop, linux/arm64), offline except for
the image build fetching crates:

- **Build:** `docker build -t sms-mcp:local .` succeeds. The release compile takes 1 min 43 s
  (cold, no cache). Image: **23.4 MB** content / 95.9 MB on disk (unpacked), arm64,
  `User 65532:65532`.
- **`status` on fresh named volumes:** prints `device registered with Microsoft: no`,
  `sign-in: none`, `enrollment: not provisioned`, exit 0. On the volumes, every directory is
  `0700` and every file `0600` (`state/auth/logical-device-id`, `state/app/installation-id`, the
  lock file, and the `data/*.sqlite3*` files), all owned by 65532.
- **stdio `serve`:** `initialize` → `serverInfo sms-mcp 0.1.0`; `tools/list` → `get_messages,
  get_status, list_conversations, mark_read, send_sms`. Stderr notes there is no sign-in and that
  sending is off.
- **HTTP `serve`** (`SMS_MCP_HTTP=0.0.0.0:8080`, throwaway token, `-p 127.0.0.1:18080:8080`):
  no token → 401, wrong token → 401, right token → 200 with the `initialize` result, then
  `tools/list` in the session lists the 5 tools. With no token set, it refuses to start (exit 1).
- **`login`** without `-it`, and with `-i` and piped stdin: the "interactive, stdin is not a
  terminal" error, exit 1. **`pair` / `pair --new`** without `-it` on a fresh volume: "not signed in:
  run `sms-mcp login` first", exit 1. Its own TTY message is only reachable after a sign-in, so it
  was not exercised.
- `docker compose config` accepts `compose.yaml`.

Not verified:

- **Everything live:** sign-in, pairing, phone session, SMS sync and sending from a container, and
  long-running reconnects. These are untested in Docker just as they are outside it (see the README).
- The compose secret on a Linux host. Docker Desktop's file sharing hides the ownership problem
  described above.
- An amd64 build. It should work unchanged (nothing is arch-specific) but has not been built.
