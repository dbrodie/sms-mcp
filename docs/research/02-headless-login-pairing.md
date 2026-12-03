# 02 — Headless login and phone pairing

Research only. Nothing was built, run or signed in to. Sources:

- `reference/phone-link` = nnnlog/phone-link @ 0601e83 (v0.4.1). Paths below are relative to it unless they start with `docs/`.
- `reference/msft-phone-link-docs` = ZonD80 protocol docs (written `ZonD80/…` below).
- Public web pages, cited by URL.

Labels:
- **READ**: seen in source or docs (cited).
- **DOCUMENTED**: official Microsoft documentation (URL).
- **UNKNOWN**: needs a live test or is not stated anywhere.

---

## 0. Summary

1. **nnnlog does not use OAuth.** It imitates the Windows token broker (WAM / CloudExperienceHost):
   - It registers a fake "device" with `login.live.com`.
   - It hosts `InlineLogin.srf` in a web view, with Windows headers and an injected JS bridge.
   - It turns the page's result into a long-lived *master token*, then mints scoped tokens over SOAP (`RST2.srf`).
   - The sign-in client ID is Phone Link's own MSA app ID `8CF55838-E496-42C5-829B-F8D6945288F3`.
2. **ZonD80's docs and slaveitgr's Linux client use a different path.** Both use plain OAuth authorization code with client `000000004018945C`, redirect `oauth20_desktop.srf`, scope `service::msatoken.dcg.microsoft.com::MBI_SSL`, and refresh tokens. That path is the natural fit for headless use (paste the redirect URL back). Whether DCG still accepts those tokens today is UNKNOWN.
3. **Pairing is fully headless-friendly.** The QR code is just a URL (`pairingLink`) the service returns. It can be printed as text, drawn as a terminal QR or PNG, or replaced by a link plus a typed PIN. If the phone is already linked to the same Microsoft account, no pairing is needed at all.
4. **The Microsoft account is needed forever, not just at setup.** The DCG services token (~24 h) is renewed with `/Auth/SignIn`, which carries a fresh MSA token. Device-list and trust sync need one too.
5. **The nnnlog headless CLI expects you to copy a signed-in state in.** It has no way to sign in by itself. The macOS GUI keeps the *same key→bytes map* in one Keychain item, so copying state from a Mac to a Docker volume is mechanically simple.

---

## 1. First-run flow in nnnlog, end to end

### 1.1 Who does what

**Rust engine:** everything protocol-related.
- HTTP calls, crypto and the state machines.
- Persistence through the `SecureStore` trait (`engine/crates/core/src/edge.rs:46`).
- Asking the host to show a web page, through the `WebSignIn` trait (`edge.rs:150-153`) and the `WebSignInRequest` record (`edge.rs:122-129`).

**Swift GUI:** three jobs only.
- **Web view host.** `gui/PhoneLink/Views/SignIn/WebSignInWebView.swift` loads the URL with the engine's headers and user agent, injects the bridge, answers `CloudExperienceHost.getContext`, and returns the posted JSON.
- **Keychain store.** `gui/PhoneLinkKit/Edges/KeychainStore.swift`.
- **QR code drawing and pairing screens.** `gui/PhoneLinkKit/Edges/PairingQRCode.swift`, `gui/PhoneLink/Views/Pairing/PairingView.swift` and `gui/PhoneLinkKit/Models/Pairing/PairingModel.swift`.

**How a sign-in request reaches the GUI** (READ, `engine/src/api/events.rs:45-75`, `engine/src/api/engine.rs:181-194`):
1. The engine raises `EngineEvent::WebSignInRequested{request_id, request}`.
2. The host answers with `complete_web_sign_in(request_id, json)` or `cancel_web_sign_in`.

This is the seam a headless host would replace.

### 1.2 Step A: device registration with the Microsoft account service (READ)

**Code:** `LiveBroker::ensure_device`, `engine/crates/transport/src/auth/live/broker/mod.rs:391-407`; `live/device/mod.rs`.

1. The engine POSTs a `DeviceAddRequest` to `https://login.live.com/ppsecure/deviceaddcredential.srf` (`broker/mod.rs:115-117`).
   - It sends a random membername (`02` + 14 alphanumerics) and a random 20-character password (`device/mod.rs:37-40`).
   - It sends an *all-zero hardware fingerprint*: SMBIOS fields "unavailable", fixed CLEP challenge blobs (`device/mod.rs:1-6`, `live/consts.rs:1-18`).
2. The response gives a device PUID and an `SPLicenseBlock`. The device RSA key is derived from that block (`broker/mod.rs:418-423`, `live/license/mod.rs`).
3. It is stored as `DeviceCredential {membername, password, puid, hw_device_id, device_id, sp_license_block}` (`device/mod.rs:27-35`) under store key `auth/live/device`.

### 1.3 Step B: device ticket (READ)

**Code:** `ensure_ticket`, `broker/mod.rs:409-462`.

- The engine sends an RST to `https://login.live.com/RST2.srf` (`broker/mod.rs:118-120`), signed with the device key.
- It gets back a `DeviceDAToken` plus a 4096-byte proof block. A 32-byte HMAC proof secret is derived from that block.
- It is stored as `auth/live/device-ticket` with its expiry.
- It is re-minted silently whenever it is within 5 minutes of expiry (`broker/mod.rs:204`, `411-416`).

### 1.4 Step C: interactive user sign-in (READ)

**Code:** `interactive_sign_in` and `login_request`, `broker/mod.rs:482-488`, `588-602`.

**URL:**
```
https://login.live.com/ppsecure/InlineLogin.srf?id=80604&scid=3&mkt=en-US&Platform=Windows10&clientid=8CF55838-E496-42C5-829B-F8D6945288F3&hosted=1
```
The client ID comes from `PROFILE_PL.msa_client_id` (`engine/crates/core/src/constants/mod.rs:52-59`). It is passed in at `engine/src/engine/wiring.rs` in `build_broker`.

**What the page request carries:**
- Request headers `cxh-*` and `hostApp: CloudExperienceHost` (`broker/mod.rs:656-674`).
- A web-view user agent posing as a Windows Edge/MSAppHost (`broker/mod.rs:650-653`).
- A document-start bridge script that aliases `window.external.notify` to the native handler (`broker/mod.rs:680-683`).

**What the Swift web view does:**
- Uses a non-persistent data store (`WebSignInWebView.swift:21-41`).
- Answers `CloudExperienceHost.getContext` (`:159-177`).
- When the page reaches `post.srf`, it pulls `window.ServerData` (`:100-119`).
- It completes on the first JSON object that has `sDAToken` and `K` (`:66-95`, `:148-155`).

**What comes back** (`live/login/mod.rs:7-22`), the `DAProperty`:
- `sDAToken` (user DA token, an `EncryptedData` XML blob)
- `sDAExpires`
- `sSTSInlineFlowToken` (one-shot, kept in memory only, `broker/mod.rs:180-182`)
- `sSigninName`
- `K` (account PUID)

It is stored as `auth/live/user` (`broker/mod.rs:134-150`, `537-544`).

**This is not OAuth.** There is no authorization code, no `redirect_uri` and no refresh token. It is the Windows "MSA token broker" protocol. The user agent `MSAWindows/55 (OS 10.0.26100…)` is sent on every SOAP call (`live/consts.rs:8-9`).

### 1.5 Step D: token exchange (READ)

**Code:** `token` and `exchange_until_issued`, `broker/mod.rs:229-284`; `exchange`, `:546-586`.

**The request:**
- An RST2 request carries the device DA token, the user token, the HMAC proof and the client ID.
- The scope address is `scope=<scope>&api-version=2.0&clientid=<client id>` (`broker/mod.rs:633-635`).
- Mode is `InlineUX=TokenBroker` right after the page (it spends the inline flow token), otherwise `Silent`.

**If the service answers with a consent fault:**
1. The engine opens the consent URL in the web view again (`WebSignInKind::Consent`, end URL `https://login.live.com/ppsecure/InlineDesktop.srf`, `broker/mod.rs:38-39`, `506-534`).
2. It retries with `http://Passport.NET/tb` added.
3. That returns a **master token** (`urn:passport:legacy`). It replaces the user token in `auth/live/user` (`keep_master_token`, `broker/mod.rs:375-389`). Later exchanges are silent.

**Client IDs used** (`constants/mod.rs:52-74`):

| Profile | Client ID | Package |
|---|---|---|
| `PL` | `8CF55838-E496-42C5-829B-F8D6945288F3` | `Microsoft.YourPhone_8wekyb3d8bbwe` |
| `WEA` (Cross Device Experience Host) | `ca3b40e4-3001-4842-8f21-49c0045404f8` | `MicrosoftWindows.CrossDevice_cw5n1h2txyewy` |

The production config runs both identities (`pl+wea`; `engine/src/bin/phonelink/main.rs:137-138`). So the first sign-in may show a consent page per client ID. UNKNOWN how many pages appear in practice.

**Scopes, RPS family** (`constants/mod.rs:106-127`):
- `service::msatoken.dcg.microsoft.com::MBI_SSL`: the DCG bearer.
- `service::msatoken.dcg.microsoft.com::SAPI`: the strong-auth "repair" bearer for `EnrollDevice`.
- `MsaClient` refuses the other family (`FirstPartyPortal`, `https://dcg.microsoft.com/DCG.ReadWrite`) (`auth/msa.rs:66-79`).

**MSA or Entra?** MSA, `login.live.com` only. No `login.microsoftonline.com` reference exists anywhere in the engine or GUI (grep, READ).

### 1.6 Step E: DCG identity, enrollment, trust (READ)

**Code:** `AuthService::ensure_provisioned`, `engine/crates/transport/src/auth/identity/provisioning.rs:16-63`.

1. **Environment discovery.** `GET /EnvironmentDiscovery/UserServiceEnvironment` with the MSA token (`dcg_rest/identity.rs:12`, `provisioning.rs:134-205`). Base is `https://dcg.microsoft.com/` (`constants/mod.rs:12`).
2. **Account ID.** Stores a locally minted account ID and CID (`auth/mod.rs:509-517`, `provisioning.rs:207`).
3. **Identity.**
   - `POST /Auth/GenerateNonce` → new **P-384** key and self-signed cert `CN=<new GUID>` → ES384 nonce JWT → `POST /Auth/CreateIdentity` (`provisioning.rs:285-347`, `dcg_rest/identity.rs:43-149`).
   - Response: the DCG services token.
   - The GUID becomes this PC's `dcgClientId`. The cert is valid 365 days and the key rotates at 182.5 days (`constants/mod.rs:223-233`).
4. **Enrollment.**
   - `POST /DeviceAuthProxy/EnrollDevice?pop-device-key=…` with the MSA token and `Dcg-Token` services token (`dcg_rest/devices.rs:12-43`).
   - Also sent: a second key pair, the trust cert `CN=trust_<dcgClientId>`, and metadata (client type `PL`, OS `Windows`, capabilities).
   - The response `accountCert` becomes an `A2D` trust relationship (`provisioning.rs:376-537`).
   - On a 401, it retries once with a SAPI-scope token (`provisioning.rs:379-381`, `416`).
5. **Client info.** `SetDeviceInfo` at least weekly (`provisioning.rs:539-541`).
6. **Trust sync.**
   - `GET /DeviceAuthProxy/GetDeviceInfoList` and `GetAccountCert` (`dcg_rest/devices.rs:87-122`).
   - Linked peers (phones) become `AsyncD2D` trust relationships (`auth/sync/mod.rs:1-38`, `auth/trust/mod.rs:23-37`).
7. **Logical device ID.** 32 random bytes, persisted at `auth/logical-device-id` (`engine/crates/core/src/identification/mod.rs:17`).

### 1.7 Step F: QR/PIN pairing (READ)

**Code:** `PairingManager::start`, `auth/pairing/mod.rs:100-184`; `Session`, `auth/pairing/session.rs`; REST in `auth/dcg_rest/pairing.rs:42-154`.

1. **Precondition.** The PC must already be signed in **and enrolled** (`pairing/mod.rs:106-108`). One MSA DCG-scope token is fetched for the whole session (`:147`).
2. **Create.** `POST https://dcg.microsoft.com/DevicePairingProxy/PairingSessions?Api-Version=3.0.0`.
   - Body: `{"flow":"QRLINK_CHALLENGEPIN_SIGNIN" | "SIGNIN_PIN","optionalPermission":["ALL"]}` (`pairing/wire.rs:11-25`, `79-81`).
   - Header: `clientRegionName`. Bearer: the MSA token.
3. **The PC generates nothing; the service does.**
   - QR flow: the reply has `pairingLink` + `pairingLinkExpireTime`. The QR code is *that string, byte for byte* (`session.rs:253-264`; `pairing/view.rs:96-101`; `PairingQRCode.swift:4-21`: CIQRCodeGenerator, level L, 4-module quiet zone).
   - It also returns `pairingLinkForSignInPINFlow` for manual entry.
   - Manual flow: the reply has `pairingPIN` + `pairingPINExpireTime` (`session.rs:266-271`).
4. **Polling.** `GET …/PairingSessions/{id}` until the state changes (`session.rs:303-323`; states in `wire.rs:49-64`).
5. **What the user does on the phone:**
   - **QR flow:** scan the QR code in Link to Windows (sign in to the *same* Microsoft account; mismatch → `PAIRING_ACCOUNT_MISMATCHED`). The PC then shows the `challengePIN` from the poll reply (`session.rs:338-344`) and the user confirms or enters it on the phone. The PIN can be refreshed (`POST …/RefreshChallengePIN`).
   - **Manual flow** (`PairingView.swift:41-55`):
     1. Open the link on the phone.
     2. Sign in with the account.
     3. Type the PC's `pairingPIN` into Link to Windows. This PIN cannot be refreshed.
6. **Complete.** `READY_FOR_COMPLETE` → `POST …/{id}/Complete` → `PENDING_PAIRING_PERMISSION_APPROVE` (the user approves permissions on the phone) → `DEVICE_PAIRED` with `partnerDcgClientId` (`session.rs:279-301`, `542-555`).
7. **What is stored.** *No key, cert or token passes through the session* (`pairing/mod.rs:1-7`). The PC forces a device-list refresh, finds the phone, and builds trust from the account's device list. Results go into `auth/trust-relationships`, `auth/peer-cache`, `app/selected-phone` and `app/phone/<id>.<env>`.
   - ZonD80's doc lists `partnerDeviceKey` among the session fields and "store partner … certificate material" (`ZonD80/PROTOCOL.md:229-238`). nnnlog reads only `partnerDcgClientId`.

---

## 2. Is Microsoft account sign-in required?

**Yes, for pairing.** (READ)
- The pairing service is called with an MSA bearer (`dcg_rest/pairing.rs:63`, `150`).
- `PairingManager::start` refuses without an enrolled account (`pairing/mod.rs:106-108`).
- In the manual flow the phone must sign in to the same account (`PairingView.swift:49-53`).
- **QR/PIN does not replace the account. It links a phone to the account.**

**Pairing is not always needed.** The README says: "sign in with your Microsoft account and pick your phone, or scan the QR code to pair a new one" (`README.md`, Install section). Phones already linked to the account show up through `GetDeviceInfoList` (READ). UNKNOWN whether a phone linked only to a *Windows* PC accepts a new non-Windows peer without re-pairing; that needs a live test.

**What the MSA token is used for after pairing** (READ; every caller of `msa_token`):
- **DCG services token renewal.** `/Auth/SignIn` runs with the MSA token as `UserIdentityToken` (`identity/services_token.rs:49`, `dcg_rest/identity.rs:138`). Services tokens last about 24 h (`constants/mod.rs:247`). **So a valid MSA token is needed at least about once a day for the relay to keep working.**
- Device list, trust sync and account certificate (`auth/sync/mod.rs:178`, `374`, `500`, `517`).
- `SetDeviceInfo`, weekly (`provisioning.rs:565`, `629`).
- Identity replacement (`identity/replacement.rs:108`).
- Enrollment repair with SAPI (`provisioning.rs:416`).
- Any new pairing.

---

## 3. Headless sign-in options

### 3a. OAuth device-code flow

**nnnlog code:** not supported. The current engine has no OAuth path at all. What remains are leftover comments that say an earlier, unpublished version had one:
- `AuthError::UnsupportedScopeFamily`: "the {0:?} scope family cannot be minted by the engine's OAuth device-code flow" with doc "(RPS `MBI_SSL`)" (`auth/mod.rs:79-81`).
- "Sign-in (the device code only when no refresh token works)" (`engine/src/engine/wiring.rs:116`; `engine/src/engine/mod.rs:320`).
- These are already in the first public commit `4357698`; git history has no device-code code.
- The error text suggests the author found the **RPS `…::MBI_SSL` scope could not be minted by their device-code flow**, then switched to the broker imitation. That is weak evidence *against* (READ, interpretation labelled).

**Microsoft:**
- Device code is documented only for the Entra v2 endpoint (`login.microsoftonline.com/{tenant}/oauth2/v2.0/devicecode`), DOCUMENTED: https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code
- The MSA-legacy device endpoint `https://login.live.com/oauth20_connect.srf` (with `oauth20_remoteconnect.srf` for code entry) is used by Xbox tooling, but **not officially documented**. Community evidence: the `xal` crate source, https://docs.rs/crate/xal/latest/source/src/authenticator.rs, and a Microsoft Q&A answer steering people to the v2 endpoint: https://learn.microsoft.com/en-nz/answers/questions/5828423/bug-on-https-login-live-com-oauth20-remoteconnect

**Verdict:** UNKNOWN. Two anonymous requests (no account, no personal data) would settle it:
```
POST https://login.live.com/oauth20_connect.srf
Content-Type: application/x-www-form-urlencoded
client_id=000000004018945C&scope=service::msatoken.dcg.microsoft.com::MBI_SSL&response_type=device_code
```
- A JSON reply with `user_code`/`device_code` means the endpoint accepts the pair. An `invalid_client`, `unauthorized_client` or `invalid_scope` error means no.
- Repeat with `client_id=8CF55838-E496-42C5-829B-F8D6945288F3`.
- For Entra v2 with the FirstPartyPortal scope: `POST https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode` with `client_id=8CF55838-…&scope=https://dcg.microsoft.com/DCG.ReadWrite offline_access`.
- Even if a code is issued, a second test with a real account must show that DCG accepts the resulting token (`GET /EnvironmentDiscovery/UserServiceEnvironment`).
- I did not send these requests. They are outward-facing and impersonate a Microsoft first-party client, so the user should decide.

### 3b. Print a URL, open it on another machine, paste the result back

**For the nnnlog broker flow: poor fit.** (READ)
- The page needs the `cxh-*` request headers and a JS bridge object (`window.external.notify`) plus a host reply to `CloudExperienceHost.getContext` (`WebSignInWebView.swift:139-177`).
- The result is a JS object (`ServerData` on `post.srf`), **not a redirect URL**. A normal browser cannot add the headers or the bridge.
- A user *might* open the URL in desktop Chrome with DevTools and copy `JSON.stringify(window.ServerData)` from the `post.srf` page. UNKNOWN whether `InlineLogin.srf` finishes in a plain browser at all, and this is too fiddly for normal users.

**Workable variant: a tiny helper app.** It runs on any desktop and does only the web step: same URL, headers, user agent and bridge as `broker/mod.rs:588-683`. It prints the `DAProperty` JSON, which the user pastes into the container's prompt. The container then calls `complete_web_sign_in`. Two things are UNKNOWN:
- Whether the page result can be used from a different IP or machine than the one holding the device ticket. Nothing in the `InlineLogin` URL names the device, so it plausibly can.
- How soon the one-shot `sSTSInlineFlowToken` expires.

**For the OAuth path (ZonD80 / slaveitgr): natural fit.**
- Authorize at `https://login.live.com/oauth20_authorize.srf?client_id=000000004018945C&response_type=code&redirect_uri=https://login.live.com/oauth20_desktop.srf&scope=service::msatoken.dcg.microsoft.com::MBI_SSL` (plus PKCE).
- The browser ends on `oauth20_desktop.srf?code=…`. The user copies that URL into the terminal.
- Exchange at `oauth20_token.srf`, then refresh with `grant_type=refresh_token` (READ `ZonD80/PROTOCOL.md:43-76`, `ZonD80/CONSTANTS.md:40-46`).
- slaveitgr/Phone-Link-for-Linux uses exactly this, with PKCE, in a WebKitGTK view (READ via `src/msa_oauth.py`, https://github.com/slaveitgr/Phone-Link-for-Linux). Its own docstring says: "Server acceptance, including legacy endpoint PKCE support, remains untested."
- **UNKNOWN:**
  - Whether `000000004018945C` accepts PKCE or the `oauth20_desktop.srf` redirect for this scope today.
  - Whether DCG accepts its tokens. Note a discrepancy: ZonD80 pairs the MBI_SSL scope with `AuthorizationPortal: FirstPartyAppsRepo` (`ZonD80/PROTOCOL.md:98`), while nnnlog pairs the RPS family with `MSM` (`constants/mod.rs:91-103`).
  - Who owns `000000004018945C`. A web search found nothing.

### 3c. Sign in and pair on a desktop, then copy the state into the container

**Strongly supported by the code.** (READ)
- The engine's CLI `phonelink` is described as "headless driver" with a file-backed store (`engine/src/bin/phonelink/main.rs:1-3`, `24`). Its `sign-in` command "Needs a sign-in already stored in the state directory (the engine's interactive sign-in needs the app's `WebView`); fails loudly otherwise" (`main.rs:65-67`). It wires a `RefusingWebSignIn` (`main.rs:169-170`).
- **The CLI has no pairing command.** It has `status`, `enroll`, `session`, etc. (`main.rs:47-88`), so a headless host would call the `PairingApi` itself (`engine/src/api/pairing.rs:244-271`).
- **The store format matches across the two hosts.**
  - CLI: one file per key, `0600`, in a `0700` directory (`engine/src/bin/phonelink/store.rs:1-2`, `19`, `84`).
  - macOS GUI: the **same keys** as a binary plist `[String: Data]` in a single generic-password Keychain item, service = bundle ID `dev.nlog.PhoneLink`, account `engine-store` (`gui/PhoneLinkKit/Edges/KeychainStore.swift:6-13`, `115-120`; `gui/Identity.xcconfig:5`; `gui/PhoneLink/App/AppDelegate.swift:67`).
  - An export tool would: read that item → decode the plist → write each key as a file under the state directory.

**Caveats:**
- **One identity, one host.** The copied state contains this "PC"'s `dcgClientId`, identity key, trust key, device credential and logical device ID. The Mac app must not run again afterwards, or two hosts share one identity. Consequences are UNKNOWN, but the presence logic and key rotation in `identity/key_rotation.rs` assume one holder.
- **It does not remove the need for re-login.** When the master token expires (§5), the container needs another interactive sign-in. With this option alone that means redoing the Mac step and re-copying the state.
- The device registration and sign-in come from the Mac's IP while later use comes from the server. Whether Microsoft treats that as a risk signal is UNKNOWN.

### 3d. Other options

1. **A remote-browser sign-in page served by the container.**
   - The container runs headless Chromium (e.g. Playwright) that it controls. It sets the user agent and `cxh-*` headers, injects the bridge, and answers `getContext`, exactly as `WebSignInWebView.swift` does.
   - It streams the page to the user through a small temporary web page or noVNC, on a port reachable over an SSH tunnel.
   - This reproduces the GUI faithfully, including consent pages and MFA, and keeps everything in one container. The cost is a large image (Chromium).
   - Whether the login pages work under headless Chromium (bot detection) is UNKNOWN.
2. **The same temporary web page for pairing.** It shows the QR code as an image, the manual link and the PIN.
3. **A helper-app split** (3b variant). The only part needing a browser is one web step, so a small cross-platform helper, or the nnnlog Mac app itself in a "sign in only" mode, can produce the JSON.

### Pairing without a screen (READ)

- **QR code.** The QR content is the `pairingLink` URL (`session.rs:256-258`). It can be:
  - printed as Unicode half-block QR in the terminal (e.g. the `qrcode` crate),
  - written as a PNG,
  - shown on the temporary web page,
  - or the URL can be printed for the user to open on the phone.
  - UNKNOWN: whether Link to Windows accepts the link opened directly instead of scanned. The manual flow is designed for the link route.
- **Challenge PIN.** Printed to the terminal; the user confirms it on the phone.
- **Manual flow (`SIGNIN_PIN`).** Print `pairingLinkForSignInPINFlow` and `pairingPIN`. The user opens the link on the phone, signs in, and types the PIN. Pure text; works over SSH.
- **Timeouts.** Every code has an expiry the engine computes (`wire.rs:121-145`). A headless UI should print "expires in N min" and offer a refresh, for the challenge PIN only.

---

## 4. Persisted state

All of these are keys in the engine's `SecureStore`. **The same key names are used on macOS and in the CLI.** Primary-identity keys are prefixed `pl/` when the CDEH (`WEA`) identity is enrolled beside it; the CDEH identity uses the unprefixed keys (`engine/src/engine/mod.rs:114-116`, `wiring.rs` `primary_edges`).

| Key | Content | Secret? | Source |
|---|---|---|---|
| `auth/live/device` | MSA device credential: membername, password, device PUID, `SPLicenseBlock` (device RSA key) | **Yes** | `broker/mod.rs:30`, `device/mod.rs:27-35` |
| `auth/live/device-ticket` | DeviceDAToken, HMAC proof secret, expiry | **Yes** | `broker/mod.rs:31`, `123-132` |
| `auth/live/user` | account PUID, sign-in name, **master token** (or page DA token), expiry | **Yes**, the account credential | `broker/mod.rs:32`, `134-150` |
| `[pl/]auth/environment` | saved DCG environment | no | `auth/store.rs:28` |
| `[pl/]auth/account` | local account id, CID, PUID | identifier | `store.rs:30` |
| `[pl/]auth/{env}/identity` | identity record (dcgClientId, rotation times) | identifier | `store.rs:49-51` |
| `[pl/]auth/{env}/account-id` | account id per env | identifier | `store.rs:53-55` |
| `[pl/]auth/{env}/identity-pair` | **P-384 identity private key (PKCS#8) + cert** `CN=<dcgClientId>` | **Yes** | `store.rs:56-59` |
| `[pl/]auth/{env}/identity-pair-pending` | incoming key during rotation | **Yes** | `store.rs:60-66` |
| `[pl/]auth/{env}/trust-pair` | **trust private key + cert** `CN=trust_<id>` | **Yes** | `store.rs:67-70` |
| `[pl/]auth/trust-relationships` | trust records (partner certs) for account and phones | integrity-critical | `store.rs:32` |
| `[pl/]auth/account-info`, `auth/peer-cache`, `auth/own-entry` | enrollment state, last device list | no | `store.rs:34-38` |
| `auth/logical-device-id` | `DCG-LogicalDeviceId` | identifier | `core/src/identification/mod.rs:17` |
| `app/installation-id` | App-layer installation id | identifier | `engine/crates/app/src/phone_record/mod.rs:34` |
| `app/phone/<id>.<env>` | per-phone record | no | `phone_record/mod.rs:36`, `persist.rs:15` |
| `app/selected-phone` | selected phone `dcgClientId` | no | `engine/src/engine/mod.rs:119` |

**Not persisted** (READ):
- The DCG services token (`store.rs:10`).
- Scoped MSA access tokens (in-memory cache, `broker/mod.rs:179`).
- The inline flow token.
- Pairing sessions (`pairing/mod.rs:10`).

**Feature data** (messages, contacts, notifications, photos) lives in a separate data directory (`--data-dir`, `main.rs:29-32`). Message sync anchors are another agent's topic.

**Where macOS keeps it:** one login-Keychain generic-password item (legacy file keychain, not data-protection), service `dev.nlog.PhoneLink`, account `engine-store` (READ, `KeychainStore.swift:6-13`). The feature data sits in the app's data folder.

**Linux/Docker equivalent:**
- One mounted volume holding `state/` (secure store, the CLI's `FileStore` layout) and `data/` (feature stores).
- Run as a non-root UID, directory `0700`, files `0600` (already what `FileStore` does).
- Encryption at rest is not provided by the CLI store. Options, in order of simplicity:
  1. Rely on host disk encryption (LUKS) and volume permissions.
  2. Wrap `SecureStore` with an AEAD (e.g. age or XChaCha20-Poly1305) keyed from a Docker secret or environment-supplied key. The trait has only 4 methods (`edge.rs:40-47`), so a wrapper is easy.
  3. Use a TPM or keyring. Usually unavailable in containers.
- Back up the volume. Losing `auth/live/user` forces a re-login. Losing the identity or trust keys forces a new identity and possibly re-pairing.

---

## 5. Longevity

### What the code shows (READ)

| Item | Lifetime / renewal | Needs the user? |
|---|---|---|
| MSA device credential | No expiry in code; registered once | no |
| Device ticket | Server-set expiry; re-minted silently with 5-minute leeway (`broker/mod.rs:409-416`) | no |
| Scoped MSA tokens (DCG, SAPI) | `wst:Lifetime` from response, or 10 min if undated (`broker/mod.rs:42`, `360-366`); minted silently from the master token | no, unless refused |
| **Master token / user session** | Expiry from the response. **Nothing proactively renews it.** It is only replaced after a consent, when `Passport.NET/tb` is requested (`broker/mod.rs:269`, `274`, `375-389`). When expired, `ensure_session` goes straight to the interactive page (`:465-478`). A refused silent exchange also triggers one interactive sign-in (`:276-279`). | **yes, once it expires** |
| DCG services token | ~24 h; renewed via `/Auth/SignIn` with an MSA token (`constants/mod.rs:247-249`, `services_token.rs`) | no, while the MSA session lives |
| Identity cert / key | 365-day cert, automatic `RotateKeys` at 182.5 days (`constants/mod.rs:225-235`) | no |
| Identity inactivity | Local rule: expires 180 days after last access (`constants/mod.rs:223`) | no, if the service runs |
| Trust relationship | 180 days after last access; last access refreshed at most every 12 h (`constants/mod.rs:239-251`) | no, if used |
| Unlinked by the service | 403 + `categoryCode 13` → identity cleared, accounts deprovisioned (`dcg_rest/status.rs:24`, `77`; `auth/mod.rs:93-95`) | re-enroll (automatic if the MSA session is valid); re-pairing UNKNOWN |

**The one gap that decides unattended operation is the master token's lifetime.** The code does not hard-code it. A headless build could try requesting `http://Passport.NET/tb` alongside every silent exchange to roll the master token forward. Whether the service re-issues it on a silent exchange is UNKNOWN.

### What Microsoft documents

- Entra refresh tokens: 90 days by default, replaced on each use, with no configurable lifetime; token-lifetime policies are not supported for personal-account apps. https://learn.microsoft.com/en-us/entra/identity-platform/refresh-tokens and https://learn.microsoft.com/entra/identity-platform/configurable-token-lifetimes
  - This applies to the **OAuth path (3b/ZonD80)**, not to the broker master token.
  - The docs don't explicitly cover legacy `login.live.com` refresh tokens.
- Unlinking: a phone can be removed at `account.microsoft.com/devices/android-ios`, in Phone Link settings, or by signing out of Link to Windows. Microsoft says signing out removes devices. https://support.microsoft.com/en-us/topic/unlink-a-device-in-the-phone-link-9382f770-b203-7e0e-c81e-18d4053cf4e5
- No Microsoft document found on the lifetime of WAM/MSA device-bound DA or master tokens.

### UNKNOWN (needs live tests)

- `sDAExpires` of the page token, and the `Expires` of the `Passport.NET/tb` master token.
- Whether a password change, "sign out everywhere" (account.microsoft.com security), or removing the "device" from the account invalidates the master token or the device credential.
- Whether the phone side drops a PC that has been offline for N days.
- Whether DCG removes enrollments that stop calling `SetDeviceInfo`.

---

## 6. Risks

**Impersonation, all READ:**
- nnnlog presents itself as Microsoft's own Windows clients:
  - MSA client IDs of Phone Link and Cross Device Experience Host, and their package family names and versions (`constants/mod.rs:52-72`).
  - `DCG-OS: Windows`, `CLIENT_OS_NAME_WINDOWS` (`constants/mod.rs:77`).
  - User agent `MSAWindows/55 (OS 10.0.26100…)` (`live/consts.rs:8-9`).
  - The CloudExperienceHost `cxh-*` headers and a Windows Edge web-view user agent (`broker/mod.rs:650-674`).
- It registers a device at `deviceaddcredential.srf` with a **constant all-zero hardware fingerprint**. Every nnnlog install sends byte-identical CLEP blobs (`device/mod.rs:3-6`, `live/consts.rs:1-18`). That makes these clients trivially distinguishable if Microsoft looks. Whether Microsoft checks is UNKNOWN.
- The README disclaims any affiliation with Microsoft (`README.md`, top).
- ZonD80 / slaveitgr use client `000000004018945C`, whose owner I could not identify (web search found nothing).

**Terms, DOCUMENTED:**
- The Microsoft Services Agreement Code of Conduct says "Don't circumvent any restrictions on access to, usage, or availability of the Services". https://www.microsoft.com/en-us/servicesagreement (2025 PDF: https://www.microsoft.com/content/dam/microsoft/mlsd/documents/servicesagreement/MSA_2025_en-us.pdf)
- Whether using another app's client ID or a reimplemented client falls under this is a legal reading I can't settle. Treat it as a real ToS risk for the user's own account.

**Observed enforcement:** I found no public report of accounts flagged or locked for nnnlog, slaveitgr or similar clients. UNKNOWN; absence of reports is not evidence of safety. The projects are recent (nnnlog's first commit is 2026-11-01).

**Protocol drift:** ZonD80 says the protocol is undocumented and version-sensitive (`ZonD80/README.md:51-53`). nnnlog pins Phone Link 1.26092 (`constants/mod.rs:56`, commit `68365bb`, "Follow Phone Link 1.26092"). Expect breakage when Microsoft changes things.

**Account safety:** the store holds credentials that are equivalent to a signed-in Windows session for this account's MSA token scopes. Treat the volume like a password vault.

---

## 7. Recommendation

### Primary design: a headless engine with a "sign-in helper" handoff, then terminal pairing

Use the nnnlog engine's broker flow, the one known to work today per nnnlog's shipped app. Replace only the web-view edge.

```
$ docker run -it -v phonelink:/state sms-mcp login
[1/3] Registering this server with Microsoft…            (device add + ticket: automatic)
[2/3] Sign in to your Microsoft account.
      Run the sign-in helper on any computer with a browser:
         npx sms-mcp-signin      (or the macOS/Windows helper app)
      It opens Microsoft's sign-in page. When it finishes, it prints one line.
      Paste that line here: ▌
      → (if Microsoft asks for consent for a second app, the helper is run once more)
      Signed in as j…@outlook.com
[3/3] Phone
      Found linked phone "Galaxy S24". Use it? [Y/n]
      — or, if none —
      On your phone open Link to Windows → Add a computer → scan this code:
      ██▀▀▀▀██ … (terminal QR of pairingLink)
      Or open this link on the phone: https://…   (pairingLinkForSignInPINFlow)
      When asked, enter PIN 4 8 1 2 0 7 on the phone (expires in 9 min)
      Approve the permissions on the phone… paired.
$ docker run -d -v phonelink:/state sms-mcp serve
```

- The helper is about 100 lines: a web view or Playwright window that applies the URL, headers, user agent, bridge and `getContext` answer from `broker/mod.rs:588-683` / `WebSignInWebView.swift`, and prints the `DAProperty` JSON.
- The server calls `complete_web_sign_in` with it.
- When the master token later expires, the server marks "needs sign-in". The MCP tools return a clear error, and `docker exec … login` repeats step 2 only.

### Fallback A: copy state from a desktop

1. Sign in and pair with the nnnlog Mac app.
2. Export the Keychain item `dev.nlog.PhoneLink` / `engine-store` into the file layout.
3. Copy it into the volume.
4. Never run the Mac app again.

This needs no helper code, but every re-login means repeating it.

### Fallback B: OAuth with a pasted redirect URL

Only if the experiments below show `000000004018945C` (or device code) still works with DCG. It is more standard and refresh-token based, but needs new token plumbing in the engine; nnnlog has none.

### Experiments needed (real phone + throwaway Microsoft account)

1. **Broker page portability.** Run the helper on a laptop, paste the JSON into a server on a different IP. Does the `TokenBroker` exchange succeed? How long is the inline flow token valid (paste after 1, 5 and 15 minutes)?
2. **Consent count.** How many web pages does a first sign-in with `pl+wea` need (login, plus consent per client ID)?
3. **Master token lifetime.** Log `sDAExpires` and the `Passport.NET/tb` `Expires`. Does adding `Passport.NET/tb` to silent exchanges return a fresh master token?
4. **Plain-browser feasibility.** Does `InlineLogin.srf` finish in an ordinary browser without the `cxh-*` headers? Can `ServerData` be copied from DevTools?
5. **Headless Chromium.** Does the sign-in page work under Playwright headless (for option 3d-1)?
6. **Device code / OAuth.** The two anonymous requests in §3a; then, with an account, does DCG accept a `000000004018945C` or device-code token on `EnvironmentDiscovery` and `/Auth/SignIn`?
7. **Already-linked phone.** With a phone already linked to the account via a Windows PC, does the new headless PC reach a session without the QR step?
8. **Link instead of QR.** Does opening `pairingLink` directly on the phone (tapping it) work like scanning?
9. **State copy.** Mac → Linux volume; does `phonelink session` connect? What breaks if the Mac app is started again afterwards?
10. **Invalidation.** Password change, "sign out everywhere", removing the PC from account.microsoft.com/devices, and signing out of Link to Windows on the phone. For each, which error appears (`InteractionRequired`, 401, 403 cat 13) and is re-pairing needed?
11. **Idle survival.** Leave the server offline for 7, 30 and 90 days, then restart. Does it come back without the user?

---

## Sources (web)

- Microsoft identity platform device code: https://learn.microsoft.com/en-us/entra/identity-platform/v2-oauth2-device-code
- Refresh tokens: https://learn.microsoft.com/en-us/entra/identity-platform/refresh-tokens
- Configurable token lifetimes: https://learn.microsoft.com/entra/identity-platform/configurable-token-lifetimes
- Unlink a device: https://support.microsoft.com/en-us/topic/unlink-a-device-in-the-phone-link-9382f770-b203-7e0e-c81e-18d4053cf4e5
- Microsoft Services Agreement: https://www.microsoft.com/en-us/servicesagreement, https://www.microsoft.com/content/dam/microsoft/mlsd/documents/servicesagreement/MSA_2025_en-us.pdf
- `xal` crate (MSA `oauth20_connect.srf` device flow, community): https://docs.rs/crate/xal/latest/source/src/authenticator.rs
- MS Q&A on `oauth20_remoteconnect.srf`: https://learn.microsoft.com/en-nz/answers/questions/5828423/bug-on-https-login-live-com-oauth20-remoteconnect
- slaveitgr/Phone-Link-for-Linux: https://github.com/slaveitgr/Phone-Link-for-Linux (`src/msa_oauth.py`, `src/sapi_login.py`, `src/secret_store.py`)
- link-to-pane.com/from-pain-to-pane: fetched, but the page renders with JavaScript and only its title came back. No facts from it.
