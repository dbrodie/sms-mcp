# 01 — Can the `phone-link` engine run headless on Linux and serve SMS?

Feasibility study of `reference/phone-link` (nnnlog/phone-link @ `0601e83`, v0.4.1, MIT), `engine/`.
Date: 2026-11-17. Host: macOS arm64, `cargo 1.99.1` (Homebrew); Docker arm64.

**Labels:** **VERIFIED** = I ran it and saw the output. **READ** = from reading source; not executed.
**UNKNOWN** = not settled by either. Nothing in this study contacted Microsoft or a phone: every
run was offline (the build, the offline test suite, the CLI's offline commands, and a probe host
that stops before `start()`).

Source paths below are relative to `reference/phone-link/engine/`. All builds ran on a copy at
`scratch/engine-feasibility/engine/` (`rsync -a --exclude target`). `reference/` was not modified.

---

## TL;DR

| # | Question | Verdict |
|---|---|---|
| 1 | Build/test on Mac; build on Linux | **Yes.** Mac: builds (56 s), 1865 tests pass, 1 fails (a golden file that hard-codes the author's macOS temp path; cosmetic). Linux arm64 (`rust:1-bookworm`): builds cleanly (2 min); tests 1863 pass / 3 fail: the same golden file, one test that only fails when run as root, and **one real Linux-only failure** in a per-phone-switch + wake scenario that has nothing to do with SMS (§1.3). The first test build ran out of memory at link time in an 8 GB Docker VM; it needed `-j 2` and line-table-only debug info. **No macOS-only dependencies and no `cfg(target_os)` gates**; only `std::os::unix` (Unix, so Linux is fine). |
| 2 | Entry point | **A headless CLI already exists** (`src/bin/phonelink`, `session` command), and `api::engine::Engine::with_config` is documented as the entry point "for Rust embedders". UniFFI is only a binding layer on top; a Rust host never touches it. Of 7 core edges + 15 feature edges, only `SecureStore` and `HostInfo` need real code; everything else has a stand-in in the crate. |
| 3 | Minimal call sequence | `Engine::with_config(...)` → `engine.start().await` → `engine.messaging().conversations() / messages(thread) / send(...)`; new messages arrive as `EngineEvent::Messaging { change: ContentChanged { threads } }`. VERIFIED that a probe host compiles against these exact signatures and runs offline. **Mark-as-read has no direct call** — only UI-state hooks (selection + focus + view) that schedule it. Store: one SQLite file per phone, `<data_dir>/phones/<dcgClientId>.<Env>/messaging.sqlite3` (WAL), path configurable. |
| 4 | Leaving features out | **No**, not without a fork. All 18 features are installed unconditionally in `src/features/installed.rs`; there are no Cargo features and no on/off config switches. They are cheap when idle (stand-in edges; they only react to phone traffic), so this is a size/attack-surface issue, not a blocker. |
| 5 | Daemon behaviour | Hub reconnect with back-off (0 s … 5 min) is built in; services tokens refresh lazily on use; the phone is woken through Microsoft's `/Dispatcher/Wake` push (no Bluetooth). **But:** when the hub says the phone left, the engine does *not* reconnect by itself (`automatic_reconnects_enabled: false`); something has to fire a connect trigger (`engine.refresh()` / `system_event(DidWake)`). Mark-as-read and the "foreground" flag assume a GUI. Whether new SMS reach an idle daemon without a re-trigger is **UNKNOWN** until a live test. |
| 6 | Recommendation | **(a)** a thin Rust host depending on the upstream workspace (git dependency pinned to a commit), plus a very small patch set kept as a fork branch only if needed (a public `mark_read(thread)`). Do not reimplement (≈115k lines of Rust behind it, ≈40k on the SMS path alone). |

**Surprises**
- There is already a headless CLI (`phonelink session`) and an embedder constructor. The prior report's "everything is driven through UniFFI from Swift" picture is wrong.
- The only macOS-ish thing in the engine is the `.cargo/config.toml` `MACOSX_DEPLOYMENT_TARGET`, which is ignored on Linux.
- Release-style concerns: the debug CLI binary is 104 MB on macOS, 434 MB on Linux (debug info); every feature is linked in.
- The engine deliberately does not auto-reconnect after the phone leaves the hub; a daemon must own a reconnect policy.
- Sign-in (not my topic): the CLI cannot do the first interactive sign-in (`RefusingWebSignIn`); it "needs a sign-in already stored in the state directory". The `WebSignIn` edge is just `async fn present(request) -> Result<end_url>`, so a headless host could implement it by printing the URL and accepting the final redirect URL pasted back. Passing to the sign-in agent.

---

## 1. Build and test

### 1.1 Before building: what runs at build time (READ)
- Only one build script: `crates/proto/build.rs`. It walks `crates/proto/proto/` and compiles `.proto` files with `protox` + `prost-build` (pure Rust, no `protoc`, no network, no shell-out). Safe.
- `engine/.cargo/config.toml` only sets `[env] MACOSX_DEPLOYMENT_TARGET = "14.0"`.
- `engine/scripts/` (`layers.py`, `log_calls.py`, `lint-audit.sh`) are lint helpers run only by `just engine-lint` / `engine-audit`. Not run.
- `justfile`: `engine-build` = `cargo build --workspace`, `engine-test` = `cargo test --workspace`; `just` is not needed.

### 1.2 macOS (VERIFIED)
```
$ cd scratch/engine-feasibility/engine
$ cargo build --workspace --locked
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 56.35s     # exit 0
$ cargo test --workspace --locked --no-fail-fast
passed 1865 failed 1 ignored 1                                              # exit 101
test invariants::configuration_defaults_are_unchanged ... FAILED
  .../engine/golden/config.txt differs from the current value; run with UPDATE_GOLDEN=1 and review the diff
```
The one failure is cosmetic. I regenerated the golden into the scratch copy and diffed it (then restored it):
```
254c254
<  content_dir: "/var/folders/cm/37d62_914jgb3k90vv__l8j00000gn/T/PhoneLinkPhoneFiles",
>  content_dir: "/var/folders/qn/ydcr29555ysc93lvh8c7ktwr0000gn/T/PhoneLinkPhoneFiles",
```
The golden file contains the upstream author's per-user macOS `$TMPDIR`; `src/invariants.rs:38` only replaces `$HOME`, not the temp folder. It will fail on any other machine.

Notable passing suites: the integration binary `tests/main.rs` (1178 passed, 1 ignored) includes 118 `features::messaging::*` tests (fake phone: `/chat/v1` sync, send, notifications) and `e2e::stack` (sign-in → enrollment → hub → wake → `/SessionValidation` → connect, against in-process fakes on 127.0.0.1). `phonelink-messaging` unit tests: 33 passed.

Offline CLI (VERIFIED):
```
$ ./target/debug/phonelink --state-dir $T/s --data-dir $T/d status
account: not provisioned
trust relationships: 0
$ ./target/debug/phonelink --state-dir $T/s --data-dir $T/d store-keys
app/installation-id
auth/logical-device-id
```
It creates `0700` dirs, `0600` files, and the global stores `clipboard.sqlite3`, `phone_switch.sqlite3` (WAL) in the data dir.

### 1.3 Linux (VERIFIED)
```
$ docker run --rm -v "$PWD/engine":/src:ro -v "$PWD/linux":/out -e CARGO_TARGET_DIR=/out/target -w /src \
    rust:1-bookworm bash -c 'cargo build --workspace --locked && cargo test --workspace --locked'
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2m 06s     # aarch64, exit 0
-rwxr-xr-x 2 root root 434432832 /out/target/debug/phonelink
```
Tests. The first try (same command, `cargo test` after the build) **failed to link**: `collect2: fatal error: ld terminated with signal 9 [Killed]`. The Docker VM has 8 GB and 4 CPUs, and linking the 1179-test debug binary used too much memory. (My wrapper piped to `tail`, so the log's `EXIT 0` hides cargo's failure.) Second try (VERIFIED):
```
$ docker run --rm ... -e CARGO_PROFILE_DEV_DEBUG=line-tables-only -e CARGO_PROFILE_TEST_DEBUG=line-tables-only \
    rust:1-bookworm bash -c 'cargo test --workspace --locked --no-fail-fast -j 2'
passed 1863 failed 3 ignored 1          # CARGO_TEST_EXIT=101, 6.5 min
invariants::configuration_defaults_are_unchanged                                   (same golden-file issue as on the Mac)
engine::lifecycle::a_failed_feature_install_needs_a_rebuild_and_a_new_core_starts  (panicked: "the clipboard store cannot be opened")
engine::identities::the_per_phone_switch_stops_and_starts_the_cdeh_session         (identities.rs:300: "nothing connects a disabled phone", left: 2, right: 1)
```
- `lifecycle::a_failed_feature_install…`: the test makes a file unreadable with `chmod 000` (`tests/engine/lifecycle.rs:81-85`), and root ignores file permissions. **Passes as non-root** (`docker run --user 501:20 …`: `test … ok`). Caused by the test environment, not a defect.
- `identities::the_per_phone_switch…`: **fails 5 of 5 times on Linux as non-root, passes on the Mac.** After the per-phone switch is turned off, `system_event(DidWake)` causes one extra relay-hub negotiation on Linux (2 instead of 1). Not root-caused. It is a real Linux behaviour difference, but in a path an SMS daemon is unlikely to use: it never flips the per-phone switch. It does matter a little if the daemon uses `DidWake` as a reconnect kick (§5); worth a look during the live test.
- All 118 `features::messaging::*` integration tests and the `e2e::stack` tests pass on Linux.

For a Docker image: build in release mode, or set line-tables-only debug info, and give the builder at least 8 GB, or use `-j 2`.

### 1.4 Platform-specific code (READ, from grep over `crates/` and `src/`)
- **No `[target.'cfg(...)'.dependencies]` sections** in any `Cargo.toml`. No `target_os`, `target_vendor`, `apple`/`darwin` cfgs anywhere.
- **No macOS framework bindings** (no `objc`, `core-foundation`, `security-framework`, `IOBluetooth` crates). The macOS APIs (Keychain, UserNotifications, ImageIO, UTType, IOBluetooth, CoreWLAN, …) are all behind Rust traits implemented in Swift by `gui/`.
- Unix-only (works on Linux, would not build on Windows):
  - `std::os::unix::fs` file modes: `crates/core/src/tap/mod.rs:191-199` (behind `#[cfg(unix)]`), `crates/core/src/logging/store.rs:7`, `crates/features/src/shared/db/mod.rs:16`, `src/bin/phonelink/store.rs:6`.
  - `libc::getifaddrs` / `if_nametoindex`: `crates/nano/src/netif/mod.rs:31-73` (Nano path: mirroring, files, camera; not SMS). Linux has both.
- C code: `ring` (via rustls) and bundled SQLite (`rusqlite` `bundled`). Both compiled in the Linux container with `build-essential` from the `rust:` image.
- TLS: `reqwest` and `tokio-tungstenite` both use rustls with webpki roots, so no OpenSSL or system CA store is needed in the container.

---

## 2. Public entry points and the host's edges

### 2.1 Entry points (READ, CLI VERIFIED offline)
Three layers, any of which a Rust host can use:

1. **`phonelink` CLI** (`src/bin/phonelink/main.rs`, 347 lines) — already headless. `session [--phone <dcgClientId>] [--seconds N]` runs the full start sequence and keeps the phone session up until Ctrl-C (`main.rs:303-331`). It has **no SMS commands**; it only logs events to stderr. State: `--state-dir` / `PHONELINK_STATE_DIR` (secrets, one `0600` file per key, `src/bin/phonelink/store.rs`); feature stores: `--data-dir` / `PHONELINK_DATA_DIR`.
2. **`api::engine::Engine`** (`src/api/engine.rs`). `Engine::with_config(config, edges, feature_edges, events)` (`:80`) is documented "for Rust embedders and tests". Methods: `start`, `stop`, `refresh`, `set_foreground`, `system_event`, `status`, `sign_out`, `complete_web_sign_in`, plus one object per feature (`messaging()`, `contacts()`, …). These are `#[uniffi::export]`ed, but uniffi exports are ordinary Rust methods; no FFI involved for a Rust caller.
3. **`engine::EngineCore`** (`src/engine/mod.rs:219` `build`, `:326` `start`, `:474` `stop`, `:420` `features()`) — what the CLI uses. Lower level; `features()` returns `Features` whose type lives in a private module unless `test-support` is on, so the `api` layer is the practical surface.

Public paths a host uses (VERIFIED by compiling the probe, §3.4): `phonelink_engine::{api::engine::Engine, api::events::{EngineEvent, EventSink}, api::messaging::*, config::EngineConfig, edge::{Edges, SecureStore, HostInfo, LockState, SystemClock, EdgeError}, edge::standins::{FixedLock, FixedReachability, RefusingWebSignIn}, engine::{FeatureEdges, StoreLocation, SystemNotifier, SystemNotification}}`.

### 2.2 Edges the host supplies

Core edges — `Edges` (`crates/core/src/edge.rs:174`):

| Edge | Purpose | SMS-only headless | Stand-in in crate |
|---|---|---|---|
| `SecureStore` | keys, tokens, identity | **Mandatory, real.** Must persist. Copy the CLI's `FileStore` (105 lines, `src/bin/phonelink/store.rs`; it's in the bin, not the lib) or wrap a secrets store. | `MemoryStore` (tests only) |
| `HostInfo` | display name, region | **Mandatory, trivial** (CLI `ProcessHost`, `main.rs:99`) | `FixedHost`, `RegionHost` |
| `SessionLock` | screen lock | Stand-in; must say `Unlocked` (a lock stops the CDEH session that carries messages, `src/engine/system.rs:27-39`) | `FixedLock` |
| `Reachability` | internet up? | Stand-in | `FixedReachability::online()` |
| `Clock` | wall clock | `SystemClock` | yes |
| `WebSignIn` | interactive MSA sign-in | Needed **once** for the first sign-in; afterwards refresh tokens are used. Out of scope (sign-in agent). | `RefusingWebSignIn` |
| `token_transport` | optional | `None` | — |

Feature edges — `FeatureEdges` (`src/features/installed.rs:37-53`); `FeatureEdges::stand_ins(stores, notifier)` fills all of them:

| Edge | SMS-only | Note |
|---|---|---|
| `stores: StoreLocation` | **Mandatory**: `Directory(path)` | SQLite root |
| `notifier: SystemNotifier` | Implement (log or turn into MCP notifications) or no-op | new-message alerts go here (`crates/messaging/src/notify/`) |
| `attachment_imaging`, `file_types` | stand-ins (`PassThroughImaging`, `FakeFileTypes`) | only for MMS attachments |
| `proximity` | stand-in (`PhoneNotPaired`) | Bluetooth proximity hint |
| `pasteboard`, `image_codec`, `pc_status`, `pc_power`, `pc_wallpaper`, `phone_bluetooth`, `hotspot_wifi`, `phone_camera`, `phone_apps_host`, `mirror_presenter` | stand-ins / no-ops | unrelated features. The CLI swaps `pc_power` to `RefusingPowerControl` and sets `pc_status` to "failing" (`main.rs:187-191`); copy that. |

`EventSink` (one method, `on_event(EngineEvent)`) — the host's event inbox. Mandatory but trivial.

---

## 3. The SMS path

### 3.1 Crates involved (READ)
`phonelink-messaging` depends only on `app`, `core`, `features` (+ `rusqlite`, `encoding_rs`, …). Underneath: `transport` (auth, DCG REST, relay hub, platform routes), `proto`. Contacts (`phonelink-contacts`) supplies names for addresses. But **a host cannot link just those**: the `Engine`/`EngineCore` that wires sign-in → hub → App layer → features lives in the `phonelink-engine` crate, which depends on all 24 crates and installs all features. Using the engine = compiling the whole workspace (≈2 min cold on Linux debug).

### 3.2 Call sequence (READ; types VERIFIED by compilation)
```rust
// build (inside a tokio runtime)
let engine: Arc<Engine> = Engine::with_config(EngineConfig::production(), edges, feature_edges, Arc::new(sink));

// load stored credentials + connect: sign-in (refresh token) → ensure_provisioned → trust sync →
// CDEH start → select phone (persisted, or the first start's `phone_id`) → install features →
// sessions.start → App layer start → background connect (wakes the phone)
let status: EngineStatus = engine.start().await?;      // src/api/engine.rs:206
// EngineStatus { own_device_id, phone_id, phone_connected, needs_phone_selection }
// first run: needs_phone_selection → engine.clone().phone().select(id).await (PhoneApi, src/api/phone.rs:158), as the GUI does

let m: Arc<MessagingApi> = engine.clone().messaging();
m.state()?;                                  // permission, settings, up_to_date, syncing
m.conversations()?   -> Vec<Conversation>    // thread_id, recipients, is_group, latest_ms, preview, unread …
m.messages(thread_id)? -> Vec<Message>       // kind, id, timestamp_ms, incoming, body, parts, send state …
m.send(MessageTarget::Conversation { thread_id } | MessageTarget::NewConversation { recipients },
       text, attachments).await? -> SendResult { send_id, state, outcome }
m.retry(send_id).await?
m.request_permission().await?                // phone-side "allow messages on this PC" prompt
m.download_part(part).await?                 // MMS part bytes arrive later via ContentChanged
```
Events (via `EventSink::on_event`): `EngineEvent::Messaging { change, .. }` with `MessagingChange::{ContentChanged{threads}, SendChanged{send_id}, StateChanged, PermissionChanged{granted}, OpenConversation{thread_id}}` (`src/api/messaging/mod.rs:564`); also session state events (`CoreEvent::PhoneSession { connected, failure }` → `EngineEvent`). The underlying feature also offers `Messaging::subscribe() -> broadcast::Receiver<MessagingEvent>` (`crates/messaging/src/lib.rs:531`). New-message alerts are additionally posted through `SystemNotifier::post`.

Lower-level equivalents on `phonelink_messaging::Messaging`: `conversations()`, `messages(thread_id)` (`views.rs:598,616`), `send_message(target, text, attachments)`, `send_text_to(number, text) -> bool` (`send/mod.rs:398,493`), `pending_sends()`.

**How sync works (READ):** there is no "sync now" call. The connect message carries messaging's anchors (`crates/messaging/src/connect.rs`), and the phone answers by pushing metadata + item messages that `exchange/` applies to SQLite. Explicit sync requests are sent only after the permission prompt is granted (`outbound/mod.rs:389`) and on an RCS capability change (`lib.rs:342`). For a host, "re-sync" = a connect trigger (`engine.refresh()`).

**Mark as read (READ) — gap.** `Inner::mark_as_read` (`crates/messaging/src/outbound/mod.rs:216`) is `pub(super)`. The public triggers are UI hooks:
- `conversation_selected(Some(t))` → marks read after 500 ms **only if** `window_focused(true)` was reported (`:312, :267-283`);
- `messages_view_changed(true)` with a selection → marks read at once (`:342`).
A host can emulate this (`window_focused(true); conversation_selected(Some(t)); messages_view_changed(true)`), but the state then persists: while a thread stays "selected in a focused window", every incoming message in it is auto-marked read (`on_synced_threads`, `:297`). The host must reset (`messages_view_changed(false)`, `conversation_selected(None)`) afterwards. A one-line `pub async fn mark_read(&self, thread_id)` on `Messaging` would be the clean fix (fork patch or upstream PR).

### 3.3 The store (READ; directory layout VERIFIED for the global stores)
- `crates/features/src/shared/db/mod.rs:1-13, :127-172`: one SQLite DB per phone and feature at `<data_dir>/phones/<dcgClientId>.<Environment>/<feature>.sqlite3`, plus global `<data_dir>/<feature>.sqlite3`. Dirs `0700`, files `0600`, `journal_mode=WAL`, schema versioned by `user_version`.
- Messaging schema: `crates/messaging/src/store/mod.rs:54+` — tables `sms`, `mms`, `mms_part`, `rcs_chat`, `rcs_file_transfer`, `conversation`, `rcs_conversation`, `participant`, `subscription`, `anchor`, `pending_send`, `pending_send_part`, `conversation_attr`, `phone_state`.
- Path is configurable (`StoreLocation::Directory`, CLI `--data-dir`).
- Direct queries: possible (WAL allows a separate read-only reader), but contact names are resolved in Rust from the contacts DB; the API views (`ConversationView`, `MessageView`) already join everything. Use the API; keep raw SQL as a fallback for search/full-text.

### 3.4 Probe host (VERIFIED)
`scratch/engine-feasibility/probe/` — a separate crate with `phonelink-engine = { path = "../engine" }`, its own edges (in-memory `SecureStore`, `HostInfo`, `EventSink`, `SystemNotifier`), `FeatureEdges::stand_ins`, and an `sms_flow()` that calls `start → messaging().conversations → messages → send → window_focused/conversation_selected/messages_view_changed → refresh`. It compiles (so every signature in §3.2 is real); `main` runs only the offline part:
```
$ cargo build && ./target/debug/sms-probe
engine version 0.4.1
conversations before start: the engine is not started
status: EngineStatus { own_device_id: None, phone_id: None, phone_connected: false, needs_phone_selection: false }
```
First attempt failed with `error[E0603]: struct Engine is private` because I imported `api::Engine`; the public path is `api::engine::Engine`.

---

## 4. Can unneeded features be left out?

**No, not as shipped (READ).**
- `phonelink-engine/Cargo.toml` depends on all 24 crates unconditionally; its only Cargo features are `bindgen-cli` and `test-support`.
- `Features::install` (`src/features/installed.rs:151` onwards) installs every feature in a fixed order; `FeaturesConfig` (`crates/core/src/config/features/mod.rs:45`) has per-feature tuning but no `enabled` flags.
- `EngineCore::install_features` (`src/engine/install.rs:18-104`) always builds the Nano share/camera channels and the mirroring connector. They are lazy (they open nothing until the phone asks or the UI calls).
- The install order carries cross-feature dependencies: contacts → messaging/calling, messaging → notifications (`MessagingAlerts`), notifications → audio, bluetooth → calling/hotspot. Trimming in a fork is feasible but must keep contacts (names) and probably notifications.
- Capabilities advertised to the phone come from config (`advertise_capabilities`, `src/engine/mod.rs:546`): remote control and file transfer can be turned off through `config.features.remote_control` / `file_transfer`; clipboard follows a persisted switch.

Runtime cost of the idle features: stand-in edges make Bluetooth, hotspot, camera, mirroring, power control inert. The phone will still sync notifications, photos metadata, call logs, contacts, etc. into SQLite as Phone Link on Windows would. UNKNOWN whether that traffic matters in practice.

---

## 5. Long-running daemon behaviour (READ unless stated)

- **Hub (SignalR relay) connection:** keep-alive 15 s, server timeout 30 s, heartbeat 15 s + 2 s grace, reconnect delays `[0, 2 s, 10 s, 30 s, 1 min, 3 min, 5 min]` (`crates/core/src/config/mod.rs:333-379`). Hub state changes pause/resume/restart the per-phone attempts (`crates/transport/src/platform/session/relay_events.rs:136-160`).
- **Phone session:** connect attempts wake the phone via Microsoft's push `/Dispatcher/Wake` with a `DCG-CryptoWakeJwt` signed by the trust key (`crates/transport/src/auth/wake/mod.rs:1-10`), alternating wake TTL 20 s ↔ 45 min, per-partner retry from 1 s up to a "fatal" 6 h (`config/mod.rs:306-376`, `session/attempts.rs:148-160`). Bluetooth wake is explicitly off (`crates/app/src/connect.rs:383-385`).
- **When the phone leaves:** a hub `NoticeFromHub` disconnect reconnects **only if** `relay.automatic_reconnects_enabled` (default **false**, `config/mod.rs:377`; `relay_events.rs:124-131`); other reasons (ack timeouts, local hub drop) do reconnect. The phone can also rejoin on its own (handled: "partner joined by itself", `session/mod.rs:90`). The connect triggers are `EngineStart`, `BecameConnected` (≤ once per 60 s), `AppActivated`, `UnlockOrWake`, `Refresh`, … (`crates/app/src/connect.rs:39-57`). A daemon therefore needs its own policy: e.g. `engine.refresh()` before serving an MCP call that needs fresh data and on a timer; `engine.system_event(SystemEvent::DidWake)` as a stronger kick (it also resets the wake circuit breakers and the relay, `src/engine/system.rs:41-52`). Setting `automatic_reconnects_enabled = true` in `EngineConfig` is a config-only option, untested.
- **Tokens:** the services token is refreshed on use when within the leeway of expiry (`crates/transport/src/auth/identity/services_token.rs:10-45`); MSA refresh uses the stored refresh token; if it can't, `auth.needs_user_attention()` turns true and requests fail at the "account gate" (`tests/engine/session.rs` covers this). Identity key rotation retry 1 day. Trust/device list refreshes from the cloud at most daily by default (`FetchMode`, `crates/transport/src/auth/mod.rs:196`). A daemon must surface "needs re-sign-in" (UNKNOWN how often MSA refresh tokens expire for this client).
- **Phone unreachable:** attempts back off up to the long TTL; `CoreEvent::PhoneSession { connected: false, failure }` reports it. `send` on a disconnected phone: the pending send is stored and the App request fails/waits; `retry(send_id)` exists. UNKNOWN exact user-visible timing.
- **GUI assumptions:** (1) mark-as-read only through UI focus/selection (§3.2); (2) `set_foreground(bool)` sets `isForeground` in the trace state and makes an immediate connect. A headless host can leave it false, or set true to get immediate connects (UNKNOWN whether the phone treats a "foreground" PC differently); (3) a screen lock stops the CDEH session, so `SessionLock` must report `Unlocked`; (4) `WebSignIn` needs a browser once. Nothing else needs a window: no main-thread or run-loop requirements; everything is tokio.
- **UNKNOWN until a live test:** whether the phone pushes new SMS promptly to an idle PC session, how long Link to Windows keeps the session up in the background on Samsung's battery management, and whether the phone accepts a Linux host name / client identity (the engine presents itself as Phone Link; `config.identity`).

---

## 6. Recommendation

### (a) Thin host on upstream crates (git dependency) — **pick this**
- Shape: one Rust binary: `phonelink-engine = { git = "https://github.com/nnnlog/phone-link", rev = "0601e83" }` (it's a workspace; cargo resolves a member by name from a git dep), a `FileStore`-style `SecureStore` (copy the 105-line CLI file), `FeatureEdges::stand_ins`, an `EventSink` that feeds a channel, an MCP server (e.g. the `rmcp` crate, stdio or streamable HTTP) with tools `list_conversations`, `read_messages`, `send_sms`, `mark_read`, and a reconnect policy (`refresh()` on demand + timer, watch `PhoneSession`).
- Effort: ~3-5 days to a working MVP once sign-in is solved (sign-in is the other study's topic and the main risk). +1-2 days for Docker (multi-stage, `rust:` builder → `debian:bookworm-slim`, state/data volumes; no OpenSSL needed).
- Risks: upstream is one author, `publish = false`, pre-1.0, no API-stability promise (pin the rev); the binary carries every feature; mark-as-read requires the UI-hook emulation; Microsoft can change the protocol (same risk for every option). The golden test fails off the author's machine (irrelevant to a dependent).

### (b) Fork and trim
- Do it only as a small patch branch on top of (a): `pub fn mark_read(thread_id)`, maybe a `FeaturesConfig` "installed set". Cutting crates out of `installed.rs`/`install.rs`/`api` touches cross-feature wiring (contacts, notifications, Nano channels, capability bridge) and the 1178-test integration suite. ~1 week for a real trim, then ongoing merge cost. The gain (smaller binary, less phone traffic) does not justify it now.

### (c) Reimplement in another language
- The SMS path needs: MSA device broker sign-in, DCG enrollment with P-384/RSA keys and certificates, trust sync, the wake JWT, SignalR MessagePack hub, the `ms-dcg` fragment layer, binary envelope and `pbvalueset` codecs, platform routes / session validation, the App layer connect, and the messaging exchange. Non-test Rust by crate: transport 20k, core 7k, app 4.9k, messaging 7.5k, contacts 3.3k, features 1.7k, engine wiring 10.9k lines — ≈40k+ lines before anything else. Months of work, and no fakes to test against unless you port them too. Not recommended.

**Pick: (a)**, pinned to `0601e83`, with a fork branch only for the `mark_read` patch if the UI-hook emulation turns out to be fragile. The next step is a live test: sign in once (with the sign-in study's method), run `phonelink session` on Linux in Docker with the state dir from that, and check that SMS sync and `ContentChanged` events arrive and keep arriving over hours.

---

## Appendix: commands and artefacts
- Mac logs: `scratch/engine-feasibility/mac-build.log`, `mac-test.log` (first run, stopped at the golden failure), `mac-test-nff.log` (`--no-fail-fast`).
- Linux logs: `scratch/engine-feasibility/linux-build.log` (build OK; test link OOM), `linux-test.log` (test run); target dir `scratch/engine-feasibility/linux/target`.
- Probe: `scratch/engine-feasibility/probe/` (`src/main.rs`).
