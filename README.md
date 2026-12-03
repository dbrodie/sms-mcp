# sms-mcp

A headless service that connects to the **stock Samsung "Link to Windows" app** on an Android
phone through the Microsoft Phone Link protocol, and exposes the phone's SMS as
[MCP](https://modelcontextprotocol.io) tools. You don't need a custom Android app or ADB.

The protocol work is done by the [`phonelink-engine`](https://github.com/nnnlog/phone-link) crate
(MIT, pinned to `0601e83`). This crate is the host around it: storage, sign-in and pairing in a
terminal, a reconnect policy, and the MCP server. See `NOTICE` for attribution.

> **Status: offline-tested only.** Nothing here has been run against a real Microsoft account or
> phone yet. See [What is verified](#what-is-verified).

## Commands

```
sms-mcp login                 # Microsoft-account sign-in (interactive, needs a TTY)
sms-mcp pair [--phone ID] [--new] [--manual] [--light-terminal] [--timeout-mins N]
sms-mcp status                # what is stored (offline)
sms-mcp serve [--http ADDR] [--allow-send] [--http-token-file F] [--allowed-hosts H,...]
              [--keepalive-secs N] [--fresh-wait-secs N]
```

- **login**: runs the engine's start sequence (device registration, sign-in, enrollment, trust
  sync). When Microsoft's web step is needed, it prints a one-line `SIGNIN-REQUEST {...}` and waits
  for one pasted line of JSON (the sign-in page's result). If stdin is not a TTY it fails at once.
  **The tool that turns the request into that JSON (a helper app or browser) does not exist yet.**
  That choice is still open; see `src/signin.rs` (`SignInProvider`).
- **pair**: if phones are already linked to the account, it lists them and selects one (`--phone`,
  or a number at the prompt). Otherwise, or with `--new`, it runs a pairing session in the terminal.
  It draws the QR code as text and shows how long it stays valid. Typing `m` (or passing `--manual`)
  switches to the link-and-PIN flow. Challenge PINs are refreshed automatically when they expire.
  After selecting a phone it waits up to 60 s for a connection and asks the phone for the messages
  permission if needed.
- **status**: shows the device registration, the stored sign-in (account name masked, token
  expiry), enrollment, the known phones, the selected phone, and whether another process holds the
  state dir. It makes no network calls.
- **serve**: starts the engine and keeps the phone session up. MCP runs on stdio by default, or on
  streamable HTTP at `http://ADDR/mcp` with `--http`.

`login`, `pair` and `serve` take an exclusive lock on the state dir, so only one of them runs at a
time. To sign in again, stop `serve`, run `login`, and start `serve` again.

## MCP tools

| Tool | What it does |
|---|---|
| `get_status` | Link state (`not_signed_in`, `needs_login`, `starting`, `no_phone_selected`, `connecting`, `connected`, `disconnected`, `start_failed`), phone name and model, messages permission, sync state, SIMs, and whether sending is enabled |
| `list_conversations` | Conversations, newest first: participants, preview, unread count, `thread_id`. Takes `limit` and `unread_only` |
| `get_messages` | Messages of one thread, plain text (attachments are only counted). Takes `limit` (default 30, max 200) and an opaque `before` cursor; returns `next_before` |
| `send_sms` | Sends to a `thread_id` or to new `recipients`, plain text. Takes an optional `sim_id` (existing threads only; the choice persists for that thread) and an optional `idempotency_key` |
| `mark_read` | Marks a thread read on the PC and asks the phone to do the same |

Behaviour:

- **Sending is off unless the operator turns it on** with `--allow-send` or `SMS_MCP_ALLOW_SEND=1`.
  While off, `send_sms` says so and sends nothing.
- **A send is never retried.** The tool waits up to 45 s for the phone's answer. If there is none,
  it reports "still in progress, do not resend" and the send finishes in the background. Reusing an
  `idempotency_key` within 24 h returns the first result instead of sending again. The engine's
  `retry` is never called.
- **Tools never hang on a missing sign-in.** Without a sign-in, or when the account needs a new
  one, tools return a "run `sms-mcp login`" error at once. In `serve`, the sign-in edge refuses
  immediately and records that a login is needed.
- **Reads use the local copy.** Before a read, the service triggers a refresh if the data is older
  than 60 s and waits up to `--fresh-wait-secs` (default 8 s) for the phone. It then reads the
  engine's SQLite copy. `list_conversations` reports `phone_connected` so callers can tell if the
  data may be stale.
- **`mark_read`**: the engine has no public mark-read call, so the tool imitates the GUI. It
  selects the thread, opens the messages view and closes it again, without ever reporting a focused
  window. That means no later "auto-mark incoming messages read" rule can trigger. The phone must be
  connected, and the phone's own answer is not reported.

## Reconnect policy (`src/link.rs`)

The engine reconnects its relay-hub link by itself. When the phone leaves, though, it does not
reconnect on its own. The supervisor handles that:

- **Connected**: a refresh (connect trigger) every `--keepalive-secs` (default 15 min). A tool call
  also triggers one if the last refresh was more than 60 s ago.
- **Disconnected**: refreshes back off 5 s → 15 s → 30 s → 1 min → 2 min → 5 min. Every third
  attempt is a "wake" (`system_event(DidWake)`) instead, which also resets the engine's wake breakers
  and relay. The back-off resets as soon as the session comes back.
- **Start failures**: the start is retried with the same back-off.
- **Needs a sign-in**: the supervisor stops trying until `login` is run again.
- **Account removed or phone unlinked**: the engine is started again.

## Configuration

| Env var | Flag | Meaning |
|---|---|---|
| `SMS_MCP_STATE_DIR` | `--state-dir` | Secrets and identity (default `~/.local/share/sms-mcp/state`). Treat it like a password vault and back it up |
| `SMS_MCP_DATA_DIR` | `--data-dir` | Synced phone data, SQLite (default `~/.local/share/sms-mcp/data`) |
| `SMS_MCP_ALLOW_SEND` | `--allow-send` | Enable `send_sms` (`1`/`true`) |
| `SMS_MCP_HTTP` | `--http` | Serve MCP over HTTP on this address instead of stdio |
| `SMS_MCP_HTTP_TOKEN` | — | Bearer token for HTTP (min. 16 chars) |
| `SMS_MCP_HTTP_TOKEN_FILE` | `--http-token-file` | File with the bearer token (takes precedence) |
| `SMS_MCP_ALLOWED_HOSTS` | `--allowed-hosts` | Extra `Host` header values to accept over HTTP |
| `SMS_MCP_DEVICE_NAME` | — | The PC name the phone shows (default: host name) |
| `SMS_MCP_LOG` / `RUST_LOG` | — | Log filter (default `warn,sms_mcp=info`) |

HTTP rules:

- Binding to a non-loopback address without a token is refused at start-up.
- When a token is set, every request needs `Authorization: Bearer <token>`.
- Loopback servers keep rmcp's `Host` check against DNS rebinding.
- Network-facing servers accept any `Host` unless `--allowed-hosts` is given; the token protects them.

Directories are created `0700` and store files `0600`; the engine creates its SQLite files `0600`.

## Privacy

- Logs never contain message bodies, phone numbers, tokens or keys from this crate. Sends are
  logged with their character count and send id only, and phone notifications with their feature
  name only.
- `status` and `login` mask the account name (`j…@outlook.com`) and shorten device ids.
- The engine's own logs are kept at `warn`. Raising them with `RUST_LOG` may show identifiers that
  the engine logs.
- Tool results do contain message text and numbers; that is their purpose.

## Building and testing

```
cargo build
cargo test        # 38 tests, all offline
cargo clippy --all-targets
```

To run it in Docker on a headless Linux server, see [docs/DOCKER.md](docs/DOCKER.md).

## What is verified

All of this was run on macOS arm64 with Rust 1.99, fully offline:

- `cargo build` and `cargo test` pass; `cargo clippy --all-targets` reports no warnings.
- `sms-mcp status` on an empty state dir prints "not provisioned / no sign-in". The dirs come out
  `0700` and the files `0600`.
- `sms-mcp login` with no TTY fails with a clear message. `pair` without a sign-in says to run
  `login` first. `serve --http 0.0.0.0:…` without a token refuses to start.
- `sms-mcp serve` over stdio handles `initialize`, `tools/list` and `tools/call` (tested by
  `tests/stdio_serve.rs` against the real binary). With no sign-in, the data tools immediately
  return "not signed in: run `sms-mcp login` …".
- HTTP: a missing or wrong token gets 401; with the right token, `initialize` and `tools/list` work
  (`tests/http_auth.rs`).
- Unit tests cover the tool layer against a fake phone: paging, send gating and validation,
  idempotency, a slow send that is not repeated, and error text. They also cover the reconnect
  policy and supervisor (fake engine, paused clock), the file store, the sign-in answer
  validation, the QR rendering, and the privacy masks.

## What is untested (needs a real account and phone)

- The whole live path: sign-in, enrollment, pairing, the phone session, SMS sync, sending,
  mark-read, and long-running reconnects.
- **The sign-in web step.** No provider produces the JSON yet (helper app, browser or state import
  are all still open).
- Whether the phone pushes new SMS promptly to an idle session, and how Samsung's battery
  management treats the background session.
- The engine's `mark_read` path through the UI hooks, against a phone.
- There is no end-to-end test through the upstream fakes. Upstream's in-process fake Microsoft,
  hub and phone live in the engine crate's `tests/support/` (about 3.5k lines). They are test
  modules, not exported by the library even with the `test-support` feature, so using them would
  mean vendoring that harness.

## Status page & metrics

Start `serve` with `--status-addr 127.0.0.1:8766` (or `SMS_MCP_STATUS_ADDR`) to run a small web
server beside MCP. It works with either MCP transport.

| Path | What it returns |
|---|---|
| `/` | A status page that reloads every 5 s: link state, phone connection, selected phone, masked account, last sync, whether sending is enabled, uptime, and the sign-in code while a sign-in is waiting |
| `/metrics` | Prometheus text format 0.0.4, with `sms_mcp_*` gauges for the link state, sign-in, sending, last sync, conversation and unread counts, and uptime |
| `/healthz` | `ok` |

The page never shows message text, full phone numbers or tokens. Loading it or scraping the metrics
reads local data only and does not ask the phone for a refresh.

Access follows the HTTP rules above:

- Binding to a non-loopback address without a token is refused at start-up. The token comes from
  `SMS_MCP_HTTP_TOKEN` or `--http-token-file`.
- When a token is set, every path needs `Authorization: Bearer <token>`, including `/healthz`.
  Browsers cannot add that header by themselves, so use a reverse proxy that adds it, or an SSH
  tunnel to a loopback address with no token set.
- Loopback servers accept only local `Host` names and any given in `--allowed-hosts`.
