//! The device-code state machine and token renewal, offline, over a scripted transport.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use phonelink_engine::edge::{Clock, EdgeError, MsaTokenError, MsaTokenProvider, SecureStore};
use sms_mcp::deviceauth::{
    CLIENT_ID, CONNECT_URL, DeviceAuth, DeviceAuthError, DeviceCodeStart, HttpReply,
    OAuthTransport, SCOPE, SESSION_KEY, TOKEN_URL,
};
use sms_mcp::engine_host::{USER_SESSION_KEY, has_stored_sign_in, uses_device_code};
use sms_mcp::signin::RUN_LOGIN_AGAIN;
use sms_mcp::store::FileStore;
use tokio::sync::watch;

type Sent = (String, BTreeMap<String, String>, tokio::time::Instant);

#[derive(Default)]
struct FakeTransport {
    replies: Mutex<VecDeque<Result<HttpReply, String>>>,
    sent: Mutex<Vec<Sent>>,
}

impl FakeTransport {
    fn script(replies: Vec<Result<HttpReply, String>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            sent: Mutex::default(),
        })
    }
    fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
}

#[async_trait]
impl OAuthTransport for FakeTransport {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<HttpReply, String> {
        self.sent.lock().unwrap().push((
            url.to_string(),
            form.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            tokio::time::Instant::now(),
        ));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted request was sent")
    }
}

#[derive(Default)]
struct MemoryStore(Mutex<BTreeMap<String, Vec<u8>>>);

impl SecureStore for MemoryStore {
    fn load(&self, key: String) -> Result<Option<Vec<u8>>, EdgeError> {
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
    fn store(&self, key: String, value: Vec<u8>) -> Result<(), EdgeError> {
        self.0.lock().unwrap().insert(key, value);
        Ok(())
    }
    fn delete(&self, key: String) -> Result<(), EdgeError> {
        self.0.lock().unwrap().remove(&key);
        Ok(())
    }
    fn keys_with_prefix(&self, prefix: String) -> Result<Vec<String>, EdgeError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect())
    }
}

struct FakeClock(Mutex<SystemTime>);

impl FakeClock {
    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

struct Rig {
    auth: DeviceAuth,
    transport: Arc<FakeTransport>,
    store: Arc<MemoryStore>,
    clock: Arc<FakeClock>,
}

fn rig(replies: Vec<Result<HttpReply, String>>) -> Rig {
    let transport = FakeTransport::script(replies);
    let store = Arc::new(MemoryStore::default());
    let clock = Arc::new(FakeClock(Mutex::new(
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
    )));
    Rig {
        auth: DeviceAuth::new(transport.clone(), store.clone(), clock.clone()),
        transport,
        store,
        clock,
    }
}

fn ok(body: &str) -> Result<HttpReply, String> {
    Ok(HttpReply {
        status: 200,
        body: body.into(),
    })
}

fn oauth_error(code: &str) -> Result<HttpReply, String> {
    Ok(HttpReply {
        status: 400,
        body: format!(r#"{{"error":"{code}"}}"#),
    })
}

const STARTED: &str = r#"{"device_code":"DEVICE-SECRET","user_code":"ABCD-1234",
    "verification_uri":"https://www.microsoft.com/link","expires_in":900,"interval":5}"#;
const TOKENS: &str =
    r#"{"access_token":"ACCESS-1","refresh_token":"REFRESH-1","expires_in":86400}"#;

async fn started(r: &Rig) -> DeviceCodeStart {
    r.auth.start().await.unwrap()
}

/// A rig holding an approved session, with the sign-in requests cleared from the script.
async fn signed_in(after: Vec<Result<HttpReply, String>>) -> Rig {
    let mut replies = vec![ok(STARTED), ok(TOKENS)];
    replies.extend(after);
    let r = rig(replies);
    let start = started(&r).await;
    r.auth.poll_once(&start).await.unwrap();
    r
}

#[tokio::test]
async fn start_sends_the_proven_request_and_hides_the_device_code() {
    let r = rig(vec![ok(STARTED)]);
    let start = started(&r).await;
    assert_eq!(start.user_code, "ABCD-1234");
    assert_eq!(start.interval, Duration::from_secs(5));
    assert!(!format!("{start:?}").contains("DEVICE-SECRET"));

    let sent = r.transport.sent();
    assert_eq!(sent[0].0, CONNECT_URL);
    assert_eq!(sent[0].1["client_id"], CLIENT_ID);
    assert_eq!(sent[0].1["scope"], SCOPE);
    assert_eq!(sent[0].1["response_type"], "device_code");
}

#[tokio::test]
async fn start_refuses_a_verification_address_that_is_not_https() {
    let r = rig(vec![ok(
        r#"{"device_code":"d","user_code":"u","verification_uri":"http://example.test","expires_in":900}"#,
    )]);
    assert!(matches!(
        r.auth.start().await,
        Err(DeviceAuthError::InvalidResponse(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn pending_then_slow_down_then_approved_honours_the_interval() {
    let r = rig(vec![
        ok(STARTED),
        oauth_error("authorization_pending"),
        oauth_error("slow_down"),
        ok(TOKENS),
    ]);
    let start = started(&r).await;
    let (tx, mut rx) = watch::channel(None);

    let (result, shown) = tokio::join!(r.auth.wait_for_approval(&start, &tx), async {
        rx.wait_for(|p| p.is_some()).await.unwrap().clone().unwrap()
    });
    result.unwrap();

    assert_eq!(shown.user_code, "ABCD-1234");
    assert_eq!(shown.verification_uri, "https://www.microsoft.com/link");
    assert!(tx.borrow().is_none(), "the prompt is withdrawn");

    let polls = &r.transport.sent()[1..];
    assert_eq!(polls[0].1["device_code"], "DEVICE-SECRET");
    assert_eq!(polls[0].0, TOKEN_URL);
    assert_eq!(polls[1].2 - polls[0].2, Duration::from_secs(5));
    assert_eq!(
        polls[2].2 - polls[1].2,
        Duration::from_secs(10),
        "slow_down adds 5 s"
    );
    assert!(r.auth.session().unwrap().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_network_failure_while_polling_is_retried() {
    let r = rig(vec![ok(STARTED), Err("offline".into()), ok(TOKENS)]);
    let start = started(&r).await;
    let (tx, _rx) = watch::channel(None);
    r.auth.wait_for_approval(&start, &tx).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn expired_and_declined_codes_end_the_wait_and_withdraw_the_prompt() {
    for (code, declined) in [("expired_token", false), ("authorization_declined", true)] {
        let r = rig(vec![ok(STARTED), oauth_error(code)]);
        let start = started(&r).await;
        let (tx, _rx) = watch::channel(None);
        let err = r.auth.wait_for_approval(&start, &tx).await.unwrap_err();
        assert_eq!(matches!(err, DeviceAuthError::Declined), declined, "{code}");
        assert_eq!(matches!(err, DeviceAuthError::Expired), !declined, "{code}");
        assert!(tx.borrow().is_none());
        assert!(r.auth.session().unwrap().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn the_wait_stops_at_the_code_expiry() {
    let short = r#"{"device_code":"d","user_code":"u",
        "verification_uri":"https://www.microsoft.com/link","expires_in":7,"interval":5}"#;
    let r = rig(vec![ok(short), oauth_error("authorization_pending")]);
    let start = started(&r).await;
    let (tx, _rx) = watch::channel(None);
    assert!(matches!(
        r.auth.wait_for_approval(&start, &tx).await,
        Err(DeviceAuthError::Expired)
    ));
    assert_eq!(
        r.transport.sent().len(),
        2,
        "one poll fits before the expiry"
    );
}

#[tokio::test]
async fn a_fresh_token_is_returned_without_a_request() {
    let r = signed_in(vec![]).await;
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-1");
    assert_eq!(r.transport.sent().len(), 2);
    assert!(!format!("{:?}", r.auth.session().unwrap()).contains("ACCESS-1"));
}

#[tokio::test]
async fn a_token_near_expiry_is_renewed_and_a_rotated_refresh_token_is_kept() {
    let r = signed_in(vec![
        ok(r#"{"access_token":"ACCESS-2","refresh_token":"REFRESH-2","expires_in":86400}"#),
        ok(r#"{"access_token":"ACCESS-3","expires_in":86400}"#),
        ok(r#"{"access_token":"ACCESS-4","expires_in":86400}"#),
    ])
    .await;

    r.clock.advance(Duration::from_secs(86_400 - 60));
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-2");
    let renewal = r.transport.sent().pop().unwrap();
    assert_eq!(renewal.1["grant_type"], "refresh_token");
    assert_eq!(renewal.1["refresh_token"], "REFRESH-1");

    r.clock.advance(Duration::from_secs(86_400));
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-3");
    assert_eq!(
        r.transport.sent().pop().unwrap().1["refresh_token"],
        "REFRESH-2"
    );

    // ACCESS-3's response had no refresh token: the rotated one is still used.
    r.clock.advance(Duration::from_secs(86_400));
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-4");
    assert_eq!(
        r.transport.sent().pop().unwrap().1["refresh_token"],
        "REFRESH-2"
    );
}

#[tokio::test]
async fn a_revoked_refresh_token_asks_for_a_new_login() {
    let r = signed_in(vec![oauth_error("invalid_grant")]).await;
    r.clock.advance(Duration::from_secs(90_000));

    let err = r.auth.access_token().await.unwrap_err();
    assert!(matches!(err, DeviceAuthError::NeedsLogin));
    assert!(err.to_string().contains(RUN_LOGIN_AGAIN));
    assert!(r.store.load(SESSION_KEY.into()).unwrap().is_none());
}

#[tokio::test]
async fn no_session_needs_login_without_contacting_microsoft() {
    let r = rig(vec![]);
    assert!(matches!(
        r.auth.access_token().await,
        Err(DeviceAuthError::NeedsLogin)
    ));
    assert!(r.transport.sent().is_empty());
}

#[tokio::test]
async fn network_trouble_keeps_the_session_and_uses_a_token_that_is_still_valid() {
    let r = signed_in(vec![Err("offline".into()), Err("offline".into())]).await;

    r.clock.advance(Duration::from_secs(86_400 - 60));
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-1");

    r.clock.advance(Duration::from_secs(120));
    assert!(matches!(
        r.auth.access_token().await,
        Err(DeviceAuthError::Network(_))
    ));
    assert!(r.auth.session().unwrap().is_some());
}

#[tokio::test]
async fn a_server_error_during_renewal_counts_as_network_trouble() {
    let r = signed_in(vec![Ok(HttpReply {
        status: 503,
        body: "unavailable".into(),
    })])
    .await;
    r.clock.advance(Duration::from_secs(90_000));
    assert!(matches!(
        r.auth.access_token().await,
        Err(DeviceAuthError::Network(_))
    ));
    assert!(r.auth.session().unwrap().is_some());
}

const TOKENS_WITH_ACCOUNT: &str = r#"{"access_token":"ACCESS-1","refresh_token":"REFRESH-1",
    "expires_in":86400,"user_id":"account-1"}"#;

#[tokio::test]
async fn the_account_id_comes_from_the_token_response_and_survives_a_renewal() {
    let r = rig(vec![
        ok(STARTED),
        ok(TOKENS_WITH_ACCOUNT),
        ok(r#"{"access_token":"ACCESS-2","expires_in":86400}"#),
    ]);
    assert_eq!(r.auth.account_puid(), None);
    let start = started(&r).await;
    r.auth.poll_once(&start).await.unwrap();
    assert_eq!(r.auth.account_puid().as_deref(), Some("account-1"));

    r.clock.advance(Duration::from_secs(90_000));
    r.auth.access_token().await.unwrap();
    assert_eq!(r.auth.account_puid().as_deref(), Some("account-1"));
}

#[tokio::test]
async fn a_response_without_an_account_id_leaves_the_account_unknown() {
    let r = signed_in(vec![]).await;
    assert_eq!(r.auth.account_puid(), None);
}

#[tokio::test]
async fn the_engine_gets_the_dcg_token_and_is_refused_other_scopes() {
    let r = signed_in(vec![]).await;
    assert_eq!(
        MsaTokenProvider::access_token(&r.auth, SCOPE)
            .await
            .unwrap(),
        "ACCESS-1"
    );

    let sent = r.transport.sent().len();
    let sapi = "service::msatoken.dcg.microsoft.com::SAPI";
    assert!(matches!(
        MsaTokenProvider::access_token(&r.auth, sapi).await,
        Err(MsaTokenError::Failed(_))
    ));
    assert_eq!(r.transport.sent().len(), sent, "nothing is requested");
}

#[tokio::test]
async fn the_engine_is_told_to_run_login_again_when_the_sign_in_ended() {
    let r = signed_in(vec![oauth_error("invalid_grant")]).await;
    r.clock.advance(Duration::from_secs(90_000));
    assert_eq!(
        MsaTokenProvider::access_token(&r.auth, SCOPE)
            .await
            .unwrap_err(),
        MsaTokenError::NeedsLogin(RUN_LOGIN_AGAIN.into())
    );
}

#[tokio::test]
async fn network_trouble_reaches_the_engine_as_a_network_error() {
    let r = signed_in(vec![Err("offline".into())]).await;
    r.clock.advance(Duration::from_secs(90_000));
    assert_eq!(
        MsaTokenProvider::access_token(&r.auth, SCOPE)
            .await
            .unwrap_err(),
        MsaTokenError::Network
    );
}

#[tokio::test]
async fn a_rejected_token_is_renewed_even_before_it_expires() {
    let r = signed_in(vec![
        Err("offline".into()),
        ok(r#"{"access_token":"ACCESS-2","expires_in":86400}"#),
    ])
    .await;

    r.auth.invalidate(SCOPE);
    // The renewal fails: the token is still returned and the renewal stays due.
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-1");
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-2");
    assert_eq!(r.auth.access_token().await.unwrap(), "ACCESS-2");
    assert_eq!(r.transport.sent().len(), 4);
}

#[test]
fn a_device_code_session_counts_as_signed_in_and_selects_the_provider() {
    let dir = tempfile::tempdir().unwrap();
    let store = FileStore::open(dir.path()).unwrap();
    assert!(!has_stored_sign_in(&store));
    assert!(
        uses_device_code(&store),
        "a signed-out host never reaches the broker"
    );

    store
        .store(USER_SESSION_KEY.into(), b"{}".to_vec())
        .unwrap();
    assert!(has_stored_sign_in(&store));
    assert!(
        !uses_device_code(&store),
        "an existing broker session keeps working"
    );

    store.store(SESSION_KEY.into(), b"{}".to_vec()).unwrap();
    assert!(uses_device_code(&store));
}
