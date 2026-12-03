# 04 — Feeding a device-code token into the engine

Written 2026-11-18 against nnnlog/phone-link @ 0601e83. Paths are relative to
`reference/phone-link/engine`. Everything here is from reading source. Nothing was sent to Microsoft.

## Conclusion

**No edge could supply the MSA bearer, so the engine is used from a small fork (option c).** The fork
is `dbrodie/phone-link`, branch `device-code-msa-provider`, commit `f54e306`, based on upstream
`0601e83`. `sms-mcp` is pinned to that commit.

## Why: the broker is a concrete type all the way down

| Step | Evidence |
|---|---|
| Every DCG call gets its bearer from `AuthService::msa_token`, which calls `self.msa.access_token(env)` | `crates/transport/src/auth/mod.rs:579-581` |
| `MsaClient` holds a concrete broker, not a trait object | `crates/transport/src/auth/msa.rs:51-52` (`broker: Arc<LiveBroker>`) |
| `AuthService::new` requires that concrete broker | `crates/transport/src/auth/mod.rs:416-422` |
| The engine always builds a `LiveBroker`; the host cannot replace it | `src/engine/wiring.rs:134-151` |
| Startup always calls the broker's sign-in first | `src/engine/wiring.rs:119-120`, `crates/transport/src/auth/mod.rs:487-488` |

## The options

### (a) `token_transport` edge: not viable

`TokenTransport` has two methods, `device_add` and `rst2` (`crates/core/src/edge.rs:101-106`). It
replaces the HTTP layer *underneath* the broker's device registration and SOAP exchange, and its doc
comment says it exists so tests can inject a fake (`edge.rs:95-99`). It has no method that returns a
bearer. Using it would mean fabricating the broker's protocol responses around our token, which is
fragile and is not a supported seam.

### (b) `WebSignIn` edge: not viable

`WebSignIn::present` returns the sign-in page's result (`edge.rs:150-153`), and the broker turns that
into its own user session (`broker/mod.rs:465-478`). An OAuth access token is not a page result, so
this edge cannot carry it.

### (c) Minimal fork: implemented

1. `crates/core/src/edge.rs` adds `MsaTokenError`, the `MsaTokenProvider` trait (`access_token`,
   `account_puid`, and `invalidate` with a default no-op) and the optional
   `Edges::msa_token_provider`.
2. `crates/transport/src/auth/msa.rs`: when a provider is set, `token`, `ensure_signed_in`,
   `account_puid` and the invalidate calls use it instead of the broker. A needs-login answer maps
   to `MsaError::InteractionRequired`, so `needs_attention` keeps working.
3. `crates/transport/src/auth/mod.rs` passes the provider from `Edges` to `MsaClient`.
4. The engine's two other `Edges` constructors set the field to `None`.

With no provider set, the broker path is unchanged. With one set, the broker's device registration
and web sign-in are not reached.

## Open questions for the first user-present login

None of these has been tested. Offline tests use fakes.

1. **Account id.** `AuthService::sign_in` needs an id to key the local account
   (`auth/mod.rs:488-499`). It is only compared locally. `sms-mcp` uses the token response's
   `user_id`, but whether Microsoft returns that field for this flow is unconfirmed. If it does not,
   `login` stops before enrolling and says so.
2. **Enrollment and daily sign-in.** Only `EnvironmentDiscovery` has been shown to accept this token
   (report 03). `/DeviceAuthProxy/EnrollDevice` and `/Auth/SignIn` have not been tried.
3. **Strong-auth (SAPI) scope.** Enrollment retries a 401 with a SAPI-scope token. The provider
   refuses that scope, so such a 401 ends the enrollment with an error.
4. **Second client identity.** The production config also runs the `WEA` identity, and both
   identities receive the same Phone Link token. Whether DCG accepts that is unconfirmed.
5. **Refresh.** The refresh request has not been run against Microsoft.

## How `sms-mcp` uses it

- `src/deviceauth.rs`: device-code start, polling, secure storage, unattended refresh, and the
  `MsaTokenProvider` implementation.
- `src/engine_host.rs`: sets the provider unless the store holds only a broker session.
- `src/cmd/login.rs`: shows the code, waits for approval, stores the tokens, then runs the engine's
  start sequence, which enrolls this server.
- `status`, `pair` and `serve` treat a stored device-code session as signed in.
