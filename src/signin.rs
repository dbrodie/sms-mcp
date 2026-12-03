//! The Microsoft-account web step of sign-in, behind one small trait.
//!
//! The engine asks its `WebSignIn` edge to "show" a page (`WebSignInRequest`: URL, headers, user
//! agent, bridge script) and waits for the string the page produced: for the login page, the JSON
//! object the page posts (`DAProperty`: `sDAToken`, `K`, ...); for a consent page, that JSON or the
//! URL the page ended on. There is no OAuth redirect and no refresh token.
//!
//! How the string is obtained is not decided yet. [`SignInProvider`] is the seam: a provider gets the
//! request and returns the string. Implemented today:
//! - [`PasteJsonProvider`]: prints the request and reads one pasted line from the terminal.
//! - [`RefusingProvider`]: used by `serve`; records that a new sign-in is needed and refuses at once
//!   (a background service must never wait for a human).
//!
//! Possible later providers: an in-container browser, a helper app talking over a socket, or an
//! import of state signed in elsewhere.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use phonelink_engine::edge::{WebSignIn, WebSignInError, WebSignInKind, WebSignInRequest};
use serde::Serialize;

/// Produces the result of one sign-in web page.
#[async_trait]
pub trait SignInProvider: Send + Sync {
    /// A short name for messages ("paste", "refuse", ...).
    fn name(&self) -> &'static str;
    /// Runs (or delegates) the page of `request`; returns the page's result string.
    async fn complete(&self, request: WebSignInRequest) -> Result<String, WebSignInError>;
}

/// The engine edge over a provider.
pub struct ProviderEdge(pub Arc<dyn SignInProvider>);

#[async_trait]
impl WebSignIn for ProviderEdge {
    async fn present(&self, request: WebSignInRequest) -> Result<String, WebSignInError> {
        tracing::info!(provider = self.0.name(), kind = ?request.kind, "the engine asks for the sign-in web step");
        self.0.complete(request).await
    }
}

/// A serialisable copy of the request: the one line a future helper would read. It holds no
/// secret (a fixed URL, fixed `cxh-*` headers with a random correlation id, the user agent, and
/// the bridge script).
#[derive(Serialize)]
pub struct RequestLine<'a> {
    pub kind: &'static str,
    pub url: &'a str,
    pub headers: BTreeMap<&'a str, &'a str>,
    pub user_agent: &'a str,
    pub bridge_script: &'a str,
    pub end_url_prefix: Option<&'a str>,
}

pub fn kind_name(kind: WebSignInKind) -> &'static str {
    match kind {
        WebSignInKind::Login => "login",
        WebSignInKind::Consent => "consent",
    }
}

impl<'a> RequestLine<'a> {
    pub fn of(r: &'a WebSignInRequest) -> Self {
        Self {
            kind: kind_name(r.kind),
            url: &r.url,
            headers: r
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
            user_agent: &r.user_agent,
            bridge_script: &r.bridge_script,
            end_url_prefix: r.end_url_prefix.as_deref(),
        }
    }
}

/// Whether `json` holds an object with both `sDAToken` and `K`, at the top or nested (the same
/// search the engine's `parse_da_property` does).
pub fn looks_like_sign_in_result(json: &serde_json::Value) -> bool {
    match json {
        serde_json::Value::Object(map) => {
            (map.contains_key("sDAToken") && map.contains_key("K"))
                || map.values().any(looks_like_sign_in_result)
        }
        _ => false,
    }
}

/// Checks one pasted answer for a page of `kind`; returns the string to hand to the engine.
pub fn validate_answer(kind: WebSignInKind, line: &str) -> Result<String, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("nothing was pasted".into());
    }
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(v) if looks_like_sign_in_result(&v) => Ok(line.to_string()),
        Ok(_) if kind == WebSignInKind::Consent => Ok(line.to_string()),
        Ok(_) => {
            Err("the pasted JSON has no sign-in result (no object with `sDAToken` and `K`)".into())
        }
        Err(_) if kind == WebSignInKind::Consent && line.starts_with("https://") => {
            Ok(line.to_string())
        }
        Err(_) => Err("the pasted line is not JSON".into()),
    }
}

/// Reads the answer from an interactive terminal.
pub struct PasteJsonProvider;

impl PasteJsonProvider {
    /// `login` checks this before it starts the engine: the paste flow needs a terminal.
    pub fn stdin_is_terminal() -> bool {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal()
    }
}

#[async_trait]
impl SignInProvider for PasteJsonProvider {
    fn name(&self) -> &'static str {
        "paste"
    }

    async fn complete(&self, request: WebSignInRequest) -> Result<String, WebSignInError> {
        if !Self::stdin_is_terminal() {
            return Err(WebSignInError::Failed {
                reason: "the sign-in needs an interactive terminal (stdin is not a TTY)".into(),
            });
        }
        let kind = request.kind;
        let line = serde_json::to_string(&RequestLine::of(&request)).unwrap_or_default();
        tokio::task::spawn_blocking(move || prompt_for_answer(kind, &line))
            .await
            .map_err(|e| WebSignInError::Failed {
                reason: e.to_string(),
            })?
    }
}

fn prompt_for_answer(kind: WebSignInKind, request_line: &str) -> Result<String, WebSignInError> {
    let mut err = std::io::stderr();
    let what = match kind {
        WebSignInKind::Login => "Sign in to your Microsoft account",
        WebSignInKind::Consent => {
            "Microsoft asks for consent for a second app (this can happen once more)"
        }
    };
    let _ = writeln!(err, "\n== {what} ==");
    let _ = writeln!(
        err,
        "This step needs a web page hosted the way the Windows sign-in broker hosts it. Give the\n\
         request line below to the sign-in helper; it prints one line of JSON when you are done.\n\
         (The helper is not part of this build yet.)\n"
    );
    let _ = writeln!(err, "SIGNIN-REQUEST {request_line}\n");
    loop {
        let _ = write!(
            err,
            "Paste the helper's line and press Enter (empty line to cancel): "
        );
        let _ = err.flush();
        let line = read_line_raw().map_err(|e| WebSignInError::Failed {
            reason: format!("reading stdin: {e}"),
        })?;
        if line.trim().is_empty() {
            let _ = writeln!(err, "cancelled");
            return Err(WebSignInError::Declined);
        }
        match validate_answer(kind, &line) {
            Ok(answer) => {
                let _ = writeln!(err, "received {} characters", answer.len());
                return Ok(answer);
            }
            Err(why) => {
                let _ = writeln!(err, "not accepted: {why}");
            }
        }
    }
}

/// Reads one line from the terminal without echo and without the canonical-mode line limit
/// (macOS cuts a canonical line at 1024 bytes; a sign-in result is longer). Restores the terminal.
fn read_line_raw() -> std::io::Result<String> {
    use std::os::unix::io::AsRawFd;
    let fd = std::io::stdin().as_raw_fd();
    // SAFETY: plain termios calls on stdin; the original settings are restored below.
    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    let have_tty = unsafe { libc::tcgetattr(fd, &mut original) } == 0;
    if have_tty {
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) };
    }
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    let mut stdin = std::io::stdin().lock();
    let result = loop {
        match stdin.read(&mut byte) {
            Ok(0) => break Ok(()),
            Ok(_) if byte[0] == b'\n' || byte[0] == b'\r' => break Ok(()),
            Ok(_) if byte[0] == 0x03 || byte[0] == 0x04 => {
                out.clear();
                break Ok(());
            }
            Ok(_) => out.push(byte[0]),
            Err(e) => break Err(e),
        }
    };
    if have_tty {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
        eprintln!();
    }
    result.map(|()| String::from_utf8_lossy(&out).into_owned())
}

/// For `serve`: never waits for a human. Records that the account needs a new sign-in.
#[derive(Default)]
pub struct RefusingProvider {
    needs_login: AtomicBool,
}

impl RefusingProvider {
    pub fn needs_login(&self) -> bool {
        self.needs_login.load(Ordering::SeqCst)
    }

    pub fn clear(&self) {
        self.needs_login.store(false, Ordering::SeqCst);
    }
}

pub const RUN_LOGIN_AGAIN: &str = "the Microsoft account needs a new sign-in: stop the service, run `sms-mcp login`, then start it again";

#[async_trait]
impl SignInProvider for RefusingProvider {
    fn name(&self) -> &'static str {
        "refuse"
    }

    async fn complete(&self, request: WebSignInRequest) -> Result<String, WebSignInError> {
        self.needs_login.store(true, Ordering::SeqCst);
        tracing::warn!(kind = kind_name(request.kind), "{RUN_LOGIN_AGAIN}");
        Err(WebSignInError::Failed {
            reason: RUN_LOGIN_AGAIN.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn request(kind: WebSignInKind) -> WebSignInRequest {
        WebSignInRequest {
            kind,
            url: "https://login.example/".into(),
            headers: HashMap::from([("hostApp".to_string(), "CloudExperienceHost".to_string())]),
            user_agent: "ua".into(),
            bridge_script: "s".into(),
            end_url_prefix: None,
        }
    }

    #[test]
    fn validates_login_answers() {
        let ok = r#"{"sDAToken":"t","K":"1","sSigninName":"x"}"#;
        assert!(validate_answer(WebSignInKind::Login, ok).is_ok());
        let nested = r#"{"ServerData":{"sDAToken":"t","K":"1"}}"#;
        assert!(validate_answer(WebSignInKind::Login, nested).is_ok());
        assert!(validate_answer(WebSignInKind::Login, r#"{"a":1}"#).is_err());
        assert!(validate_answer(WebSignInKind::Login, "not json").is_err());
        assert!(validate_answer(WebSignInKind::Login, "  ").is_err());
        // A consent page may end without a new result: any JSON or the end URL is accepted.
        assert!(validate_answer(WebSignInKind::Consent, r#"{"a":1}"#).is_ok());
        assert!(
            validate_answer(
                WebSignInKind::Consent,
                "https://login.live.com/ppsecure/InlineDesktop.srf"
            )
            .is_ok()
        );
    }

    #[test]
    fn request_line_is_one_json_line() {
        let r = request(WebSignInKind::Login);
        let line = serde_json::to_string(&RequestLine::of(&r)).unwrap();
        assert!(!line.contains('\n'));
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["kind"], "login");
        assert_eq!(v["headers"]["hostApp"], "CloudExperienceHost");
    }

    #[tokio::test]
    async fn refusing_provider_flags_and_refuses_at_once() {
        let p = Arc::new(RefusingProvider::default());
        let edge = ProviderEdge(p.clone());
        let err = edge
            .present(request(WebSignInKind::Login))
            .await
            .unwrap_err();
        assert!(matches!(err, WebSignInError::Failed { .. }));
        assert!(p.needs_login());
        p.clear();
        assert!(!p.needs_login());
    }
}
