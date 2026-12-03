# 03 — Deployed headless login: how a server user signs in (and re-signs in)

The question this answers is not "bootstrap the container once" but "how should sign-in work as a
shipped feature on a headless server, repeatably, including re-login months later." Written
2026-11-18.

Labels: **VERIFIED** = a request was run and its response seen (anonymous, no account, no
credentials). **READ** = from source/docs. **UNKNOWN** = needs a live test with a real account.

## The short answer

There are two shapes of deployed headless login. In order of preference:

1. **Device-code flow** ("open microsoft.com/link, type code `ABCD-1234`"). Fully headless, no browser
   or proxy on the server, works over SSH, and is the natural re-login path. **The initiation is
   confirmed to work; whether the token it yields is accepted by the DCG device services is the one
   open question** (needs a live account). This is the path to pursue first.
2. **Server-hosted sign-in page** (a browser engine inside the container, shown to the user over a
   one-time local web page or an SSH-tunnelled port; i.e. "remote login / proxy"). Always works in
   principle because it reproduces the shipped flow, but it is heavier (a browser engine in the
   image) and its Linux feasibility is unverified. The Mac `signin-helper` (built) is the instrument
   for learning exactly what this path must reproduce.

## 1. Device-code flow — VERIFIED initiation

Anonymous POSTs (no account, no secrets) on 2026-11-18 each returned HTTP 200 with a usable
`device_code`/`user_code`:

| Endpoint | client_id | scope | Result |
|---|---|---|---|
| `login.live.com/oauth20_connect.srf` | `000000004018945C` | `service::msatoken.dcg.microsoft.com::MBI_SSL` | `user_code`, `device_code`, `verification_uri: https://www.microsoft.com/link`, `interval:5`, `expires_in:900` |
| `login.live.com/oauth20_connect.srf` | `8CF55838-…-F8D6945288F3` (Phone Link) | `service::msatoken.dcg.microsoft.com::MBI_SSL` | same shape |
| `login.microsoftonline.com/consumers/oauth2/v2.0/devicecode` | `8CF55838-…` (Phone Link) | `https://dcg.microsoft.com/DCG.ReadWrite offline_access` | same shape (Entra v2) |

So the device-code **start** is accepted for the Phone Link client identity on both the legacy MSA
endpoint and Entra v2. This directly contradicts the assumption (research report 02 §3a) that the
endpoint would refuse; the earlier project's "could not be minted by the device-code flow" comment,
if it refers to this, must have been about a later step, not initiation.

**The deployed UX this enables:**

```
$ docker run -it -v phonelink:/state sms-mcp login
To sign in, on any device open https://www.microsoft.com/link and enter code:  UUPX-TB79
Waiting for you to approve…               (polls every 5 s, code valid 15 min)
Signed in as j…@outlook.com.
No phone selected yet: run `sms-mcp pair`.
```

- Pure text, no browser on the server, no inbound port, no proxy. Works over plain SSH.
- Re-login months later is the identical command.
- No token is scraped from a page; the token comes back from the standard token endpoint.

**VERIFIED 2026-11-18 with the real account:** DCG accepts a device-code token.
1. Started device code (`login.live.com/oauth20_connect.srf`, Phone Link client id, scope
   `service::msatoken.dcg.microsoft.com::MBI_SSL`); user approved at microsoft.com/link.
2. Polled `login.live.com/oauth20_token.srf` with
   `grant_type=urn:ietf:params:oauth:grant-type:device_code` → **`token_type: bearer`,
   `scope: service::msatoken.dcg.microsoft.com::MBI_SSL`, `expires_in: 86400` (24 h), and a
   `refresh_token`** (the unattended-renewal path exists).
3. Called `GET https://dcg.microsoft.com/EnvironmentDiscovery/UserServiceEnvironment?api-version=1.0.0`
   with the token and the engine's real DCG headers (`AuthorizationPortal: MSM`,
   `Authorization-Type: MSA`, the seven `DCG-*` identification headers) →
   **HTTP 200 `{"serviceEnvironment":"Production"}`**.

So a device-code-obtained token is accepted as the MSA bearer on the DCG discovery gate. The test
token was deleted immediately after. This contradicts report 02's assumption that the broker path
was required — the earlier project's "could not be minted by device-code" note does not hold for this
endpoint/scope today.

**Still UNKNOWN (next, but not blocking the decision):**
- Whether `/DeviceAuthProxy/EnrollDevice` and the daily `/Auth/SignIn` also accept it. They use the
  same MSA bearer header pattern as discovery, so acceptance is likely — but enrollment *mutates
  account state* (registers a device), so it was not probed; the real `login` implementation will
  exercise it.
- **Where to feed the device-code token into the engine.** The engine's auth is wired to its
  `LiveBroker` (which produces the broker master token and mints scoped MSA tokens). A device-code
  design must supply the MSA bearer another way — candidate injection points are the engine's
  optional `token_transport` edge or a small fork of the broker. This is the main build question for
  the device-code `login`.

**Decision: pursue device-code login.** Build work: a device-code auth provider (show code → poll →
store refresh token → refresh unattended) feeding the engine's MSA-bearer path, plus the `login`
command driving the "show code, wait" loop. No browser or proxy on the server.

## 2. Server-hosted sign-in page — the fallback ("remote login / proxy")

If device-code tokens are rejected by DCG, the deployed flow must reproduce the shipped broker page
on the server. Options:

- **Browser engine in the container** (Chromium/CEF or WebKitGTK) that loads the page with the
  broker headers + bridge, and is shown to the user through either:
  - a **one-time local web page** the container serves on a port the user reaches over an SSH tunnel
    (`ssh -L`), or
  - **noVNC** streaming the browser window.
  The user signs in in their own browser; the container captures the result directly — nothing is
  pasted by hand.
- **UNKNOWN:** whether Microsoft's login page completes under a non-WKWebView engine on Linux (bot
  detection, missing bridge behaviours). This is what the Mac helper is for.

### The Mac `signin-helper` (built) is the instrument for this

`helper/signin-helper` is a standalone macOS port of upstream's sign-in window. Run against the
`SIGNIN-REQUEST` line that `sms-mcp login` prints, it opens the page, lets the user sign in, logs
every bridge message and navigation (never the token), and prints the result line. Its purpose here
is diagnostic: it shows the exact sequence the page requires (the `getContext` answer, the
`post.srf` → `ServerData` step), which tells us what a Linux browser engine must reproduce. It also
takes `--inject <file.js>` to experiment with page instrumentation. It is a Mac-only investigation
tool, not part of the shipped Linux service.

## 3. Recommendation

1. Run the §1 experiment with the real account. It is cheap and decides the whole design.
2. If device-code tokens work with DCG → build the device-code login as the product's headless
   sign-in. This is the cleanest possible answer to "remote login" and needs no browser/proxy.
3. If not → build the server-hosted page (§2), using the Mac helper first to confirm the page
   completes under a Linux browser engine before committing to CEF/WebKitGTK in the image.

Either way the Docker image, service, and MCP tools already built are unaffected; only the `login`
command's innards change.
