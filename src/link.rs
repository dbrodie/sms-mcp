//! Keeping the phone session up: an explicit reconnect policy.
//!
//! The engine reconnects the relay hub by itself, but when the hub reports that the phone left it
//! does not reconnect on its own (upstream `relay.automatic_reconnects_enabled` is `false`). A
//! connect has to be triggered: `Engine::refresh()` (an immediate connect message) or, as a stronger
//! kick, `Engine::system_event(DidWake)` (also resets the wake circuit breakers and the relay).
//!
//! [`Policy`] is a pure state machine (inputs + "now" → state and the next action with its time),
//! so it is tested with a fake clock. [`Supervisor`] runs it against an [`EngineControl`] and the
//! engine's events.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// What the service knows about its link to the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    /// No stored Microsoft sign-in: `sms-mcp login` was never run (or was signed out).
    NotSignedIn,
    /// The engine asked for an interactive sign-in: the stored one expired or was refused.
    NeedsLogin,
    /// Signing in, provisioning, trust sync (network calls to Microsoft).
    Starting,
    /// Signed in, but no phone is selected: `sms-mcp pair`.
    NoPhoneSelected,
    /// Started with a phone, waiting for the session.
    Connecting,
    Connected,
    /// The session dropped; reconnect attempts are scheduled.
    Disconnected,
    /// The start failed for another reason; it is retried with back-off.
    StartFailed,
}

/// Something the supervisor does to the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Refresh,
    Wake,
}

/// What the policy reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    StartOk {
        phone_selected: bool,
        connected: bool,
    },
    StartFailed {
        needs_login: bool,
        reason: String,
    },
    SessionUp,
    SessionDown,
    /// The account was removed or the phone unlinked: the engine needs a new start.
    Restart,
    /// The engine asked for an interactive sign-in while running.
    NeedsLogin,
    /// A tool is about to read or write data.
    DataWanted,
    /// The supervisor ran this action.
    Fired(Action),
}

#[derive(Debug, Clone)]
pub struct PolicyConfig {
    /// While connected: a refresh this often keeps the sync fresh.
    pub keepalive: Duration,
    /// While disconnected or after a failed start: delays between attempts (the last repeats).
    pub backoff: Vec<Duration>,
    /// Every `wake_every`-th reconnect attempt is a wake instead of a refresh.
    pub wake_every: u32,
    /// A tool call triggers a refresh only if the last one is older than this.
    pub fresh_after: Duration,
    /// While no phone is selected: re-check this often (a phone may have been selected elsewhere).
    pub no_phone_recheck: Duration,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(15 * 60),
            backoff: [5, 15, 30, 60, 120, 300]
                .into_iter()
                .map(Duration::from_secs)
                .collect(),
            wake_every: 3,
            fresh_after: Duration::from_secs(60),
            no_phone_recheck: Duration::from_secs(30 * 60),
        }
    }
}

#[derive(Debug)]
pub struct Policy {
    cfg: PolicyConfig,
    state: LinkState,
    detail: Option<String>,
    /// Consecutive failed attempts (start or reconnect) since the last success.
    failures: u32,
    next: Option<(Instant, Action)>,
    last_refresh: Option<Instant>,
}

impl Policy {
    /// `signed_in`: a stored sign-in exists. Without one nothing is scheduled.
    pub fn new(cfg: PolicyConfig, signed_in: bool, now: Instant) -> Self {
        let (state, next) = if signed_in {
            (LinkState::Starting, Some((now, Action::Start)))
        } else {
            (LinkState::NotSignedIn, None)
        };
        Self {
            cfg,
            state,
            detail: None,
            failures: 0,
            next,
            last_refresh: None,
        }
    }

    pub fn state(&self) -> LinkState {
        self.state
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    pub fn next(&self) -> Option<(Instant, Action)> {
        self.next
    }

    /// The action due at `now`, if any.
    pub fn due(&self, now: Instant) -> Option<Action> {
        self.next.filter(|(at, _)| *at <= now).map(|(_, a)| a)
    }

    fn backoff(&self) -> Duration {
        let i = (self.failures as usize).min(self.cfg.backoff.len().saturating_sub(1));
        self.cfg
            .backoff
            .get(i)
            .copied()
            .unwrap_or(Duration::from_secs(60))
    }

    fn reconnect_action(&self) -> Action {
        if self.cfg.wake_every > 0
            && self.failures > 0
            && self.failures.is_multiple_of(self.cfg.wake_every)
        {
            Action::Wake
        } else {
            Action::Refresh
        }
    }

    fn schedule_reconnect(&mut self, now: Instant) {
        self.next = Some((now + self.backoff(), self.reconnect_action()));
    }

    fn terminal(&self) -> bool {
        matches!(self.state, LinkState::NotSignedIn | LinkState::NeedsLogin)
    }

    pub fn on(&mut self, input: Input, now: Instant) {
        if self.terminal() {
            // Only a new `login` (with the service restarted) leaves these states.
            return;
        }
        match input {
            Input::StartOk {
                phone_selected: true,
                connected,
            } => {
                self.detail = None;
                self.failures = 0;
                if connected || self.state == LinkState::Connected {
                    // The session came up during the start (its event may have arrived first).
                    self.state = LinkState::Connected;
                    self.next = Some((now + self.cfg.keepalive, Action::Refresh));
                } else {
                    // The start sends its own connect; check back after the first back-off step.
                    self.state = LinkState::Connecting;
                    self.schedule_reconnect(now);
                }
            }
            Input::StartOk {
                phone_selected: false,
                ..
            } => {
                self.state = LinkState::NoPhoneSelected;
                self.detail = None;
                self.failures = 0;
                self.next = Some((now + self.cfg.no_phone_recheck, Action::Start));
            }
            Input::StartFailed {
                needs_login,
                reason,
            } => {
                if needs_login || input_needs_login(&reason) {
                    self.enter_needs_login(reason);
                    return;
                }
                self.state = LinkState::StartFailed;
                self.detail = Some(reason);
                self.next = Some((now + self.backoff(), Action::Start));
                self.failures = self.failures.saturating_add(1);
            }
            Input::NeedsLogin => self.enter_needs_login(crate::signin::RUN_LOGIN_AGAIN.into()),
            Input::SessionUp => {
                self.state = LinkState::Connected;
                self.detail = None;
                self.failures = 0;
                self.next = Some((now + self.cfg.keepalive, Action::Refresh));
            }
            Input::SessionDown => {
                if matches!(
                    self.state,
                    LinkState::Connected | LinkState::Connecting | LinkState::Disconnected
                ) {
                    self.state = LinkState::Disconnected;
                    self.schedule_reconnect(now);
                }
            }
            Input::Restart => {
                self.state = LinkState::Starting;
                self.next = Some((now, Action::Start));
            }
            Input::DataWanted => match self.state {
                LinkState::Connected => {
                    let stale = self
                        .last_refresh
                        .is_none_or(|t| now.duration_since(t) >= self.cfg.fresh_after);
                    if stale {
                        self.next = Some((now, Action::Refresh));
                    }
                }
                LinkState::Disconnected | LinkState::Connecting => {
                    // Try now, but never faster than the first back-off step since the last refresh.
                    let floor = self.cfg.backoff.first().copied().unwrap_or_default();
                    let at = self.last_refresh.map_or(now, |t| (t + floor).max(now));
                    if self.next.is_none_or(|(n, _)| at < n) {
                        self.next = Some((at, Action::Refresh));
                    }
                }
                _ => {}
            },
            Input::Fired(action) => match action {
                Action::Start => {
                    self.state = LinkState::Starting;
                    self.next = None; // the start's outcome schedules what follows
                }
                Action::Refresh | Action::Wake => {
                    self.last_refresh = Some(now);
                    match self.state {
                        LinkState::Connected => {
                            self.next = Some((now + self.cfg.keepalive, Action::Refresh))
                        }
                        LinkState::Disconnected | LinkState::Connecting => {
                            self.failures = self.failures.saturating_add(1);
                            self.schedule_reconnect(now);
                        }
                        _ => self.next = None,
                    }
                }
            },
        }
    }

    fn enter_needs_login(&mut self, reason: String) {
        self.state = LinkState::NeedsLogin;
        self.detail = Some(reason);
        self.next = None;
    }
}

/// A start error that means "the user must sign in again", by its text. The engine reports
/// interactive sign-in needs as `EngineError::Auth { message }`; our refusing web-sign-in edge puts
/// [`crate::signin::RUN_LOGIN_AGAIN`] into it, so this also catches errors raised before the
/// provider flag is read.
fn input_needs_login(reason: &str) -> bool {
    reason.contains(crate::signin::RUN_LOGIN_AGAIN)
}

/// What the supervisor needs from the engine (faked in tests).
#[async_trait]
pub trait EngineControl: Send + Sync + 'static {
    /// Runs the engine's start sequence.
    async fn start(&self) -> Result<StartInfo, String>;
    fn refresh(&self) -> Result<(), String>;
    fn wake(&self);
    /// The engine asked for an interactive sign-in since the last check.
    fn needs_login(&self) -> bool;
}

/// What a successful start established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartInfo {
    pub phone_selected: bool,
    pub connected: bool,
}

/// Events the supervisor consumes (from the engine's event sink and from tool calls).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkEvent {
    SessionUp,
    SessionDown,
    Restart,
    DataWanted,
}

/// The status the supervisor publishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStatus {
    pub state: LinkState,
    pub detail: Option<String>,
}

/// A handle to the running supervisor: its status, and a way to ask for fresh data.
#[derive(Clone)]
pub struct LinkHandle {
    pub status: watch::Receiver<LinkStatus>,
    pub events: mpsc::UnboundedSender<LinkEvent>,
}

impl LinkHandle {
    pub fn current(&self) -> LinkStatus {
        self.status.borrow().clone()
    }

    /// Asks for fresh data and waits (at most `wait`) until the link is connected or can no
    /// longer get there by waiting. Returns the state it ended in.
    pub async fn want_data(&self, wait: Duration) -> LinkStatus {
        let _ = self.events.send(LinkEvent::DataWanted);
        let mut rx = self.status.clone();
        let settled = |s: &LinkStatus| {
            !matches!(
                s.state,
                LinkState::Starting | LinkState::Connecting | LinkState::Disconnected
            )
        };
        let _ = tokio::time::timeout(wait, rx.wait_for(settled)).await;
        rx.borrow().clone()
    }
}

pub struct Supervisor<C: EngineControl> {
    control: Arc<C>,
    policy: Policy,
    events: mpsc::UnboundedReceiver<LinkEvent>,
    status: watch::Sender<LinkStatus>,
}

impl<C: EngineControl> Supervisor<C> {
    pub fn new(control: Arc<C>, cfg: PolicyConfig, signed_in: bool) -> (Self, LinkHandle) {
        let policy = Policy::new(cfg, signed_in, Instant::now());
        let (tx, rx) = mpsc::unbounded_channel();
        let (status_tx, status_rx) = watch::channel(LinkStatus {
            state: policy.state(),
            detail: policy.detail().map(Into::into),
        });
        (
            Self {
                control,
                policy,
                events: rx,
                status: status_tx,
            },
            LinkHandle {
                status: status_rx,
                events: tx,
            },
        )
    }

    fn publish(&self) {
        let s = LinkStatus {
            state: self.policy.state(),
            detail: self.policy.detail().map(Into::into),
        };
        self.status.send_if_modified(|cur| {
            if *cur != s {
                tracing::info!(state = ?s.state, "phone link state");
                *cur = s;
                true
            } else {
                false
            }
        });
    }

    fn check_login(&mut self) {
        if self.control.needs_login() {
            self.policy.on(Input::NeedsLogin, Instant::now());
        }
    }

    async fn fire(&mut self, action: Action) {
        let now = Instant::now();
        self.policy.on(Input::Fired(action), now);
        self.publish();
        match action {
            Action::Start => {
                let input = match self.control.start().await {
                    Ok(i) => Input::StartOk {
                        phone_selected: i.phone_selected,
                        connected: i.connected,
                    },
                    Err(reason) => Input::StartFailed {
                        needs_login: self.control.needs_login(),
                        reason,
                    },
                };
                if let Input::StartFailed { reason, .. } = &input {
                    tracing::warn!(error = %reason, "engine start failed");
                }
                self.policy.on(input, Instant::now());
            }
            Action::Refresh => {
                tracing::debug!("refresh (connect trigger)");
                if let Err(e) = self.control.refresh() {
                    tracing::warn!(error = %e, "refresh failed");
                }
            }
            Action::Wake => {
                tracing::info!("wake (resets the wake breakers and the relay)");
                self.control.wake();
            }
        }
        self.check_login();
    }

    /// Runs until the event senders are all dropped.
    pub async fn run(mut self) {
        loop {
            self.check_login();
            self.publish();
            let now = Instant::now();
            if let Some(action) = self.policy.due(now) {
                self.fire(action).await;
                continue;
            }
            let deadline = self.policy.next().map(|(at, _)| at);
            tokio::select! {
                ev = self.events.recv() => {
                    let Some(ev) = ev else { return };
                    let input = match ev {
                        LinkEvent::SessionUp => Input::SessionUp,
                        LinkEvent::SessionDown => Input::SessionDown,
                        LinkEvent::Restart => Input::Restart,
                        LinkEvent::DataWanted => Input::DataWanted,
                    };
                    self.policy.on(input, Instant::now());
                }
                _ = async {
                    match deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn cfg() -> PolicyConfig {
        PolicyConfig {
            keepalive: Duration::from_secs(600),
            backoff: vec![
                Duration::from_secs(5),
                Duration::from_secs(10),
                Duration::from_secs(20),
            ],
            wake_every: 3,
            fresh_after: Duration::from_secs(60),
            no_phone_recheck: Duration::from_secs(1800),
        }
    }

    #[test]
    fn not_signed_in_schedules_nothing() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), false, t0);
        assert_eq!(p.state(), LinkState::NotSignedIn);
        assert_eq!(p.next(), None);
        p.on(Input::DataWanted, t0);
        p.on(Input::SessionUp, t0);
        assert_eq!(p.state(), LinkState::NotSignedIn, "terminal");
    }

    #[test]
    fn reconnect_backs_off_and_escalates_to_wake() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), true, t0);
        assert_eq!(p.due(t0), Some(Action::Start));
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartOk {
                phone_selected: true,
                connected: false,
            },
            t0,
        );
        assert_eq!(p.state(), LinkState::Connecting);
        p.on(Input::SessionUp, t0);
        assert_eq!(p.state(), LinkState::Connected);
        assert_eq!(
            p.next(),
            Some((t0 + Duration::from_secs(600), Action::Refresh)),
            "keepalive"
        );

        // The phone leaves.
        let t1 = t0 + Duration::from_secs(100);
        p.on(Input::SessionDown, t1);
        assert_eq!(p.state(), LinkState::Disconnected);
        let mut at = t1;
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (when, action) = p.next().unwrap();
            seen.push((when.duration_since(at).as_secs(), action));
            at = when;
            p.on(Input::Fired(action), at);
        }
        assert_eq!(
            seen,
            vec![
                (5, Action::Refresh),
                (10, Action::Refresh),
                (20, Action::Refresh),
                (20, Action::Wake),
                (20, Action::Refresh),
                (20, Action::Refresh),
            ]
        );
        // Back up: the failures reset.
        p.on(Input::SessionUp, at);
        p.on(Input::SessionDown, at);
        assert_eq!(
            p.next(),
            Some((at + Duration::from_secs(5), Action::Refresh))
        );
    }

    #[test]
    fn start_failure_retries_and_login_failure_stops() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), true, t0);
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartFailed {
                needs_login: false,
                reason: "network".into(),
            },
            t0,
        );
        assert_eq!(p.state(), LinkState::StartFailed);
        assert_eq!(p.next(), Some((t0 + Duration::from_secs(5), Action::Start)));
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartFailed {
                needs_login: false,
                reason: "network".into(),
            },
            t0,
        );
        assert_eq!(
            p.next(),
            Some((t0 + Duration::from_secs(10), Action::Start))
        );

        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartFailed {
                needs_login: true,
                reason: "auth".into(),
            },
            t0,
        );
        assert_eq!(p.state(), LinkState::NeedsLogin);
        assert_eq!(p.next(), None);

        // The refusing edge's text alone is enough.
        let mut p = Policy::new(cfg(), true, t0);
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartFailed {
                needs_login: false,
                reason: format!("auth: {}", crate::signin::RUN_LOGIN_AGAIN),
            },
            t0,
        );
        assert_eq!(p.state(), LinkState::NeedsLogin);
    }

    #[test]
    fn data_wanted_refreshes_when_stale_only() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), true, t0);
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartOk {
                phone_selected: true,
                connected: false,
            },
            t0,
        );
        p.on(Input::SessionUp, t0);
        p.on(Input::DataWanted, t0);
        assert_eq!(p.due(t0), Some(Action::Refresh), "never refreshed yet");
        p.on(Input::Fired(Action::Refresh), t0);
        p.on(Input::DataWanted, t0 + Duration::from_secs(30));
        assert_eq!(p.due(t0 + Duration::from_secs(30)), None, "fresh enough");
        p.on(Input::DataWanted, t0 + Duration::from_secs(61));
        assert_eq!(p.due(t0 + Duration::from_secs(61)), Some(Action::Refresh));
    }

    #[test]
    fn data_wanted_while_disconnected_is_rate_limited() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), true, t0);
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartOk {
                phone_selected: true,
                connected: false,
            },
            t0,
        );
        p.on(Input::Fired(Action::Refresh), t0 + Duration::from_secs(5));
        let t = t0 + Duration::from_secs(6);
        p.on(Input::DataWanted, t);
        assert_eq!(p.due(t), None, "refreshed 1 s ago");
        assert_eq!(p.next().unwrap().0, t0 + Duration::from_secs(10));
    }

    #[test]
    fn no_phone_rechecks_slowly_and_restart_starts_now() {
        let t0 = Instant::now();
        let mut p = Policy::new(cfg(), true, t0);
        p.on(Input::Fired(Action::Start), t0);
        p.on(
            Input::StartOk {
                phone_selected: false,
                connected: false,
            },
            t0,
        );
        assert_eq!(p.state(), LinkState::NoPhoneSelected);
        assert_eq!(
            p.next(),
            Some((t0 + Duration::from_secs(1800), Action::Start))
        );
        p.on(Input::Restart, t0);
        assert_eq!(p.due(t0), Some(Action::Start));
    }

    // ---- the supervisor, against a fake engine and tokio's paused clock ----

    #[derive(Default)]
    struct FakeControl {
        log: Mutex<Vec<(u64, &'static str)>>,
        start_results: Mutex<Vec<Result<StartInfo, String>>>,
        login: AtomicBool,
        t0: Mutex<Option<Instant>>,
    }

    impl FakeControl {
        fn note(&self, what: &'static str) {
            let t0 = *self.t0.lock().unwrap().get_or_insert_with(Instant::now);
            self.log
                .lock()
                .unwrap()
                .push((Instant::now().duration_since(t0).as_secs(), what));
        }
    }

    #[async_trait]
    impl EngineControl for FakeControl {
        async fn start(&self) -> Result<StartInfo, String> {
            self.note("start");
            let mut r = self.start_results.lock().unwrap();
            if r.is_empty() {
                Ok(StartInfo {
                    phone_selected: true,
                    connected: false,
                })
            } else {
                r.remove(0)
            }
        }
        fn refresh(&self) -> Result<(), String> {
            self.note("refresh");
            Ok(())
        }
        fn wake(&self) {
            self.note("wake");
        }
        fn needs_login(&self) -> bool {
            self.login.load(Ordering::SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_reconnects_on_its_own_and_publishes_state() {
        let control = Arc::new(FakeControl::default());
        *control.t0.lock().unwrap() = Some(Instant::now());
        control
            .start_results
            .lock()
            .unwrap()
            .push(Err("network down".into()));
        let (sup, handle) = Supervisor::new(control.clone(), cfg(), true);
        let task = tokio::spawn(sup.run());

        // First start fails, the second (after 5 s) succeeds.
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(handle.current().state, LinkState::Connecting);
        handle.events.send(LinkEvent::SessionUp).unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(handle.current().state, LinkState::Connected);

        // The phone leaves at t≈6; refreshes follow at +5, +10, +20, then a wake at +20.
        handle.events.send(LinkEvent::SessionDown).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(handle.current().state, LinkState::Disconnected);
        let log = control.log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                (0, "start"),
                (5, "start"),
                (11, "refresh"),
                (21, "refresh"),
                (41, "refresh"),
                (61, "wake")
            ]
        );

        // A tool call while disconnected waits at most its limit.
        let s = handle.want_data(Duration::from_secs(2)).await;
        assert_eq!(s.state, LinkState::Disconnected);

        // The engine asks for a sign-in: the supervisor stops trying.
        control.login.store(true, Ordering::SeqCst);
        handle.events.send(LinkEvent::DataWanted).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(handle.current().state, LinkState::NeedsLogin);
        let n = control.log.lock().unwrap().len();
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            control.log.lock().unwrap().len(),
            n,
            "nothing after NeedsLogin"
        );
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn want_data_returns_once_connected() {
        let control = Arc::new(FakeControl::default());
        let (sup, handle) = Supervisor::new(control.clone(), cfg(), true);
        let task = tokio::spawn(sup.run());
        tokio::time::sleep(Duration::from_millis(10)).await;
        let h = handle.clone();
        let waiter = tokio::spawn(async move { h.want_data(Duration::from_secs(30)).await });
        tokio::time::sleep(Duration::from_secs(2)).await;
        handle.events.send(LinkEvent::SessionUp).unwrap();
        let s = waiter.await.unwrap();
        assert_eq!(s.state, LinkState::Connected);
        task.abort();
    }
}
