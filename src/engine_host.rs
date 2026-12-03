//! The real engine: building it with this host's edges, the event sink, the supervisor's
//! [`EngineControl`], and [`SmsPhone`] over `phonelink_engine::api`.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use phonelink_engine::api::FeatureApiError;
use phonelink_engine::api::engine::Engine;
use phonelink_engine::api::events::{EngineEvent, EventSink};
use phonelink_engine::api::messaging::{
    Conversation as EConversation, Message as EMessage, MessageSendState, MessageTarget,
    MessageType, MessagingChange,
};
use phonelink_engine::config::EngineConfig;
use phonelink_engine::edge::standins::{FixedLock, FixedReachability};
use phonelink_engine::edge::{
    EdgeError, Edges, HostInfo, LockState, MsaTokenProvider, SystemClock,
};
use phonelink_engine::engine::standins::{FixedPcStatus, PcState, RefusingPowerControl};
use phonelink_engine::engine::{
    FeatureEdges, StoreLocation, SystemEvent, SystemNotification, SystemNotifier,
};
use tokio::sync::broadcast;

use crate::deviceauth::{DeviceAuth, HttpsTransport, SESSION_KEY};
use crate::link::{EngineControl, LinkEvent, LinkHandle, LinkState, StartInfo};
use crate::paths::Dirs;
use crate::signin::{ProviderEdge, RefusingProvider, SignInProvider};
use crate::sms::{
    Conversation, MarkReadReport, Message, MessageKind, Participant, PhoneError, PhoneStatus,
    SendReport, SendRequest, SendTarget, Sim, SmsPhone,
};
use crate::store::FileStore;

/// The store key of the signed-in user's session (engine `auth/live/user`).
pub const USER_SESSION_KEY: &str = "auth/live/user";
/// The store key of the selected phone (engine `app/selected-phone`).
pub const SELECTED_PHONE_KEY: &str = "app/selected-phone";

/// Whether a sign-in is stored: a device-code session or the engine's own.
pub fn has_stored_sign_in(store: &FileStore) -> bool {
    store.has(SESSION_KEY) || store.has(USER_SESSION_KEY)
}

/// Whether the engine takes its tokens from the device-code sign-in. Only a store that holds nothing
/// but the engine's own session keeps using the broker, so a signed-out host never reaches the
/// broker's device registration.
pub fn uses_device_code(store: &FileStore) -> bool {
    store.has(SESSION_KEY) || !store.has(USER_SESSION_KEY)
}

/// The PC name the phone shows: `SMS_MCP_DEVICE_NAME`, else the host name.
pub struct ServiceHost;

impl HostInfo for ServiceHost {
    fn host_name(&self) -> String {
        if let Ok(n) = std::env::var("SMS_MCP_DEVICE_NAME")
            && !n.trim().is_empty()
        {
            return n.trim().to_string();
        }
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most buf.len() bytes into buf.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
            if !name.is_empty() {
                return name;
            }
        }
        "sms-mcp".into()
    }

    /// The region of the POSIX locale (`LC_ALL`, else `LANG`: `en_GB.UTF-8` → `GB`), as the
    /// upstream CLI does.
    fn region_code(&self) -> Option<String> {
        ["LC_ALL", "LANG"].iter().find_map(|var| {
            let value = std::env::var(var).ok()?;
            let region = value.split('.').next()?.split('_').nth(1)?;
            (region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()))
                .then(|| region.to_ascii_uppercase())
        })
    }
}

/// System notifications (new-message alerts) are logged without their content.
pub struct QuietNotifier;

impl SystemNotifier for QuietNotifier {
    fn post(&self, n: SystemNotification) -> Result<(), EdgeError> {
        let feature = n.id.split('/').next().unwrap_or("?");
        tracing::debug!(
            feature,
            alert = n.alert,
            "phone notification (content not logged)"
        );
        Ok(())
    }
    fn withdraw(&self, _ids: Vec<String>) -> Result<(), EdgeError> {
        Ok(())
    }
    fn is_authorized(&self) -> bool {
        true
    }
}

/// Forwards every engine event to a broadcast channel and logs its kind only.
pub struct BroadcastSink(pub broadcast::Sender<EngineEvent>);

pub fn event_name(e: &EngineEvent) -> &'static str {
    match e {
        EngineEvent::WebSignInRequested { .. } => "web_sign_in_requested",
        EngineEvent::PhoneSession { .. } => "phone_session",
        EngineEvent::PhoneUnlinked => "phone_unlinked",
        EngineEvent::AccountRemoved => "account_removed",
        EngineEvent::BringWindowForward { .. } => "bring_window_forward",
        EngineEvent::AllFeaturesDisabled { .. } => "all_features_disabled",
        EngineEvent::PhoneChanged => "phone_changed",
        EngineEvent::ConnectCompleted { .. } => "connect_completed",
        EngineEvent::Messaging { .. } => "messaging",
        EngineEvent::Pairing { .. } => "pairing",
        EngineEvent::Resync { .. } => "resync",
        _ => "other_feature",
    }
}

impl EventSink for BroadcastSink {
    fn on_event(&self, event: EngineEvent) {
        match &event {
            EngineEvent::PhoneSession { connected, failure } => {
                tracing::info!(
                    connected,
                    failure = failure.as_deref().unwrap_or(""),
                    "phone session"
                );
            }
            EngineEvent::Messaging {
                change: MessagingChange::ContentChanged { threads },
            } => {
                tracing::debug!(threads = threads.len(), "messages changed");
            }
            EngineEvent::AccountRemoved | EngineEvent::PhoneUnlinked => {
                tracing::warn!(event = event_name(&event), "account/phone change");
            }
            other => tracing::trace!(event = event_name(other), "engine event"),
        }
        let _ = self.0.send(event);
    }
}

/// An engine wired with this host's edges.
pub struct Host {
    pub engine: Arc<Engine>,
    pub store: Arc<FileStore>,
    pub events: broadcast::Sender<EngineEvent>,
}

/// The edges this host gives the engine.
pub struct Parts {
    pub store: Arc<FileStore>,
    pub edges: Edges,
    pub features: FeatureEdges,
}

impl Parts {
    pub fn new(dirs: &Dirs, sign_in: Arc<dyn SignInProvider>) -> Result<Self> {
        dirs.ensure()?;
        let store = Arc::new(FileStore::open(&dirs.state).context("opening the state directory")?);
        let msa_token_provider: Option<Arc<dyn MsaTokenProvider>> = if uses_device_code(&store) {
            Some(Arc::new(DeviceAuth::new(
                Arc::new(HttpsTransport::new()?),
                store.clone(),
                Arc::new(SystemClock),
            )))
        } else {
            None
        };
        let edges = Edges {
            store: store.clone(),
            // A screen lock stops the session that carries messages: always unlocked.
            lock: Arc::new(FixedLock::new(LockState::Unlocked)),
            host: Arc::new(ServiceHost),
            reachability: Arc::new(FixedReachability::online()),
            clock: Arc::new(SystemClock),
            web_sign_in: Arc::new(ProviderEdge(sign_in)),
            token_transport: None,
            msa_token_provider,
        };
        // As the upstream CLI: inert stand-ins for the desktop features; the PC status is reported
        // as unreadable instead of invented, and the phone may not lock/shut down this host.
        let mut features = FeatureEdges::stand_ins(
            StoreLocation::Directory(dirs.data.clone()),
            Arc::new(QuietNotifier),
        );
        features.pc_status = FixedPcStatus::new(PcState {
            failing: true,
            ..PcState::default()
        });
        features.pc_power = Arc::new(RefusingPowerControl);
        Ok(Self {
            store,
            edges,
            features,
        })
    }
}

impl Host {
    pub fn build(dirs: &Dirs, sign_in: Arc<dyn SignInProvider>) -> Result<Self> {
        let Parts {
            store,
            edges,
            features,
        } = Parts::new(dirs, sign_in)?;
        let (tx, _) = broadcast::channel(256);
        let engine = Engine::with_config(
            EngineConfig::production(),
            edges,
            features,
            Arc::new(BroadcastSink(tx.clone())),
        );
        Ok(Self {
            engine,
            store,
            events: tx,
        })
    }

    pub fn signed_in(&self) -> bool {
        has_stored_sign_in(&self.store)
    }
}

/// The supervisor's view of the engine.
pub struct EngineCtl {
    pub engine: Arc<Engine>,
    pub refusing: Arc<RefusingProvider>,
}

#[async_trait]
impl EngineControl for EngineCtl {
    async fn start(&self) -> Result<StartInfo, String> {
        let status = self.engine.start().await.map_err(|e| e.to_string())?;
        Ok(StartInfo {
            phone_selected: status.phone_id.is_some(),
            connected: status.phone_connected,
        })
    }

    fn refresh(&self) -> Result<(), String> {
        self.engine.refresh().map_err(|e| e.to_string())
    }

    fn wake(&self) {
        self.engine.system_event(SystemEvent::DidWake);
    }

    fn needs_login(&self) -> bool {
        self.refusing.needs_login()
            || self
                .engine
                .current_core()
                .is_some_and(|core| core.auth.needs_user_attention())
    }
}

/// Feeds the engine's session events to the supervisor.
pub fn bridge_events(
    mut rx: broadcast::Receiver<EngineEvent>,
    link: tokio::sync::mpsc::UnboundedSender<LinkEvent>,
) {
    tokio::spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            };
            let mapped = match ev {
                EngineEvent::PhoneSession {
                    connected: true, ..
                } => Some(LinkEvent::SessionUp),
                EngineEvent::PhoneSession {
                    connected: false, ..
                } => Some(LinkEvent::SessionDown),
                EngineEvent::AccountRemoved | EngineEvent::PhoneUnlinked => {
                    Some(LinkEvent::Restart)
                }
                _ => None,
            };
            if let Some(m) = mapped
                && link.send(m).is_err()
            {
                return;
            }
        }
    });
}

#[derive(Debug, Clone)]
pub struct PhoneConfig {
    /// How long a tool call waits for the phone to (re)connect before it reads the local copy.
    pub fresh_wait: Duration,
    /// How long `mark_read` waits to see the unread count drop.
    pub mark_read_wait: Duration,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self {
            fresh_wait: Duration::from_secs(8),
            mark_read_wait: Duration::from_secs(3),
        }
    }
}

/// [`SmsPhone`] over the real engine.
pub struct EnginePhone {
    engine: Arc<Engine>,
    link: LinkHandle,
    cfg: PhoneConfig,
    /// The mark-read emulation drives shared UI state: one at a time.
    mark_lock: tokio::sync::Mutex<()>,
}

fn map_err(e: FeatureApiError) -> PhoneError {
    match e {
        FeatureApiError::NotStarted => PhoneError::Starting,
        FeatureApiError::NoPhone => PhoneError::NoPhone,
        FeatureApiError::UnknownItem { what } => {
            PhoneError::NotAvailable(format!("unknown {what}"))
        }
        FeatureApiError::NotAvailable { reason } => PhoneError::NotAvailable(reason),
        FeatureApiError::InvalidInput { reason } => PhoneError::Invalid(reason),
        FeatureApiError::Store { message } | FeatureApiError::Internal { message } => {
            PhoneError::Engine(message)
        }
    }
}

fn state_error(state: LinkState, detail: Option<String>) -> Option<PhoneError> {
    match state {
        LinkState::NotSignedIn => Some(PhoneError::NotSignedIn),
        LinkState::NeedsLogin => Some(PhoneError::NeedsLogin),
        LinkState::NoPhoneSelected => Some(PhoneError::NoPhone),
        LinkState::Starting => Some(PhoneError::Starting),
        LinkState::StartFailed => Some(PhoneError::NotConnected(format!(
            "start failed: {}; retrying",
            detail.unwrap_or_default()
        ))),
        LinkState::Connecting | LinkState::Connected | LinkState::Disconnected => None,
    }
}

fn state_name(s: LinkState) -> &'static str {
    match s {
        LinkState::NotSignedIn => "not signed in",
        LinkState::NeedsLogin => "needs sign-in",
        LinkState::Starting => "starting",
        LinkState::NoPhoneSelected => "no phone selected",
        LinkState::Connecting => "connecting",
        LinkState::Connected => "connected",
        LinkState::Disconnected => "disconnected; reconnecting",
        LinkState::StartFailed => "start failed; retrying",
    }
}

fn participant(c: &phonelink_engine::api::messaging::MessageContact) -> Participant {
    Participant {
        address: c.address.clone(),
        name: c.name.clone(),
    }
}

fn conversation(c: &EConversation) -> Conversation {
    Conversation {
        thread_id: c.thread_id,
        participants: c.recipients.iter().map(participant).collect(),
        is_group: c.is_group,
        last_message_ms: c.latest_ms,
        preview: c.preview.as_ref().map(|p| p.body.clone()),
        preview_incoming: c.preview.as_ref().map(|p| p.from.is_some()),
        unread: c.unread,
        can_reply: c.can_reply,
    }
}

fn send_state(s: &MessageSendState) -> String {
    match s {
        MessageSendState::Sending => "sending".into(),
        MessageSendState::Sent => "sent".into(),
        MessageSendState::Failed { reason } => format!("failed: {reason:?}"),
    }
}

/// `None` for RCS group events ("X joined"), which are not messages.
fn message(m: &EMessage) -> Option<Message> {
    if m.group_event.is_some() {
        return None;
    }
    Some(Message {
        kind: match m.kind {
            MessageType::Sms => MessageKind::Sms,
            MessageType::Mms => MessageKind::Mms,
            MessageType::RcsChat | MessageType::RcsFileTransfer => MessageKind::Rcs,
            MessageType::PendingSend => MessageKind::PendingSend,
        },
        id: m.id,
        timestamp_ms: m.timestamp_ms,
        incoming: m.incoming,
        contact: participant(&m.contact),
        text: m.body.clone(),
        read: m.read,
        attachments: m.parts.len(),
        send_state: m.send_state.as_ref().map(send_state),
        sim_id: m.subscription_id,
    })
}

impl EnginePhone {
    pub fn new(engine: Arc<Engine>, link: LinkHandle, cfg: PhoneConfig) -> Self {
        Self {
            engine,
            link,
            cfg,
            mark_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Asks for fresh data (bounded wait), then says whether the local copy can be read.
    async fn ready_to_read(&self) -> Result<(), PhoneError> {
        let s = self.link.want_data(self.cfg.fresh_wait).await;
        match state_error(s.state, s.detail) {
            // A start that failed after an earlier success still has the local copy.
            Some(PhoneError::NotConnected(_)) | Some(PhoneError::Starting)
                if self.engine.current_core().is_some() =>
            {
                Ok(())
            }
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Asks for the connection and fails unless the phone is connected now.
    async fn connected(&self) -> Result<(), PhoneError> {
        let s = self.link.want_data(self.cfg.fresh_wait).await;
        if let Some(e) = state_error(s.state, s.detail) {
            return Err(e);
        }
        if s.state != LinkState::Connected || !self.engine.status().phone_connected {
            return Err(PhoneError::NotConnected(state_name(s.state).into()));
        }
        Ok(())
    }

    fn unread_of(&self, thread_id: i64) -> Result<i64, PhoneError> {
        let convs = self
            .engine
            .clone()
            .messaging()
            .conversations()
            .map_err(map_err)?;
        convs
            .iter()
            .find(|c| c.thread_id == thread_id)
            .map(|c| c.unread)
            .ok_or(PhoneError::UnknownConversation(thread_id))
    }
}

#[async_trait]
impl SmsPhone for EnginePhone {
    async fn status(&self) -> PhoneStatus {
        let link = self.link.current();
        let engine_status = self.engine.status();
        let mut out = PhoneStatus {
            link: link.state,
            detail: link
                .detail
                .clone()
                .or_else(|| state_error(link.state, None).map(|e| e.to_string())),
            phone_name: None,
            phone_model: None,
            connected: engine_status.phone_connected,
            messages_permission: None,
            syncing: None,
            last_sync_ms: None,
            sims: Vec::new(),
        };
        if let Ok(info) = self.engine.clone().phone().info() {
            out.phone_name = Some(info.name);
            out.phone_model = info.model;
            out.connected = info.connected;
        }
        let m = self.engine.clone().messaging();
        if let Ok(state) = m.state() {
            out.messages_permission = Some(state.phone_permission);
            out.syncing = Some(state.syncing);
            out.last_sync_ms = state.last_updated_ms;
        }
        if let Ok(subs) = m.subscriptions() {
            out.sims = subs
                .into_iter()
                .map(|s| Sim {
                    id: s.id,
                    slot: s.sim_slot_index,
                    name: s.name,
                    is_default_sms: s.is_default_sms,
                })
                .collect();
        }
        out
    }

    async fn conversations(&self) -> Result<Vec<Conversation>, PhoneError> {
        self.ready_to_read().await?;
        let convs = self
            .engine
            .clone()
            .messaging()
            .conversations()
            .map_err(map_err)?;
        Ok(convs.iter().map(conversation).collect())
    }

    async fn messages(&self, thread_id: i64) -> Result<Vec<Message>, PhoneError> {
        self.ready_to_read().await?;
        let m = self.engine.clone().messaging();
        let msgs = m.messages(thread_id).map_err(|e| match e {
            FeatureApiError::UnknownItem { .. } => PhoneError::UnknownConversation(thread_id),
            e => map_err(e),
        })?;
        // The engine returns an empty list for a thread it does not know: tell the caller.
        if msgs.is_empty()
            && !m
                .conversations()
                .map_err(map_err)?
                .iter()
                .any(|c| c.thread_id == thread_id)
        {
            return Err(PhoneError::UnknownConversation(thread_id));
        }
        Ok(msgs.iter().filter_map(message).collect())
    }

    async fn send(&self, request: SendRequest) -> Result<SendReport, PhoneError> {
        self.connected().await?;
        let m = self.engine.clone().messaging();
        let target = match &request.target {
            SendTarget::Thread(t) => {
                if !m
                    .conversations()
                    .map_err(map_err)?
                    .iter()
                    .any(|c| c.thread_id == *t)
                {
                    return Err(PhoneError::UnknownConversation(*t));
                }
                if let Some(sim) = request.sim_id {
                    let subs = m.subscriptions().map_err(map_err)?;
                    if !subs.iter().any(|s| s.id == sim) {
                        return Err(PhoneError::Invalid(format!(
                            "unknown SIM {sim}; the phone's SIMs are {:?}",
                            subs.iter().map(|s| s.id).collect::<Vec<_>>()
                        )));
                    }
                    m.select_subscription(*t, Some(sim)).map_err(map_err)?;
                }
                MessageTarget::Conversation { thread_id: *t }
            }
            SendTarget::NewConversation(recipients) => {
                if request.sim_id.is_some() {
                    return Err(PhoneError::Invalid(
                        "a new conversation sends from the phone's default SIM; choosing a SIM needs an existing thread"
                            .into(),
                    ));
                }
                MessageTarget::NewConversation {
                    recipients: recipients.clone(),
                }
            }
        };
        tracing::info!(
            new_conversation = matches!(request.target, SendTarget::NewConversation(_)),
            chars = request.text.chars().count(),
            "sending a text message (content not logged)"
        );
        let r = m
            .send(target, request.text, Vec::new())
            .await
            .map_err(|e| match e {
                FeatureApiError::UnknownItem { .. } => match request.target {
                    SendTarget::Thread(t) => PhoneError::UnknownConversation(t),
                    SendTarget::NewConversation(_) => {
                        PhoneError::NotAvailable("unknown item".into())
                    }
                },
                e => map_err(e),
            })?;
        let report = SendReport {
            send_id: r.send_id,
            state: send_state(&r.state),
            outcome: format!("{:?}", r.outcome),
        };
        tracing::info!(send_id = report.send_id, state = %report.state, "send finished");
        Ok(report)
    }

    async fn mark_read(&self, thread_id: i64) -> Result<MarkReadReport, PhoneError> {
        let _one_at_a_time = self.mark_lock.lock().await;
        // The engine marks read only while the phone is connected (it silently skips otherwise).
        self.connected().await?;
        let before = self.unread_of(thread_id)?;
        let m = self.engine.clone().messaging();

        // Upstream has no public mark-read call. Emulate the UI's "navigated to the messages view
        // with this conversation selected", which marks it read at once. The window is never reported
        // focused, so neither the 500 ms selection timer nor the "selected conversation in a focused
        // window" rule can fire later; the selection and the view are reset right after, even when
        // a step fails.
        let drive = || -> Result<(), FeatureApiError> {
            m.window_focused(false)?;
            m.conversation_selected(Some(thread_id))?;
            m.messages_view_changed(true)
        };
        let driven = drive();
        let reset_view = m.messages_view_changed(false);
        let reset_selection = m.conversation_selected(None);
        driven.map_err(map_err)?;
        reset_view.map_err(map_err)?;
        reset_selection.map_err(map_err)?;

        // The engine applies it on a task: wait (bounded) to see the PC count drop.
        let deadline = tokio::time::Instant::now() + self.cfg.mark_read_wait;
        let mut after = before;
        while after > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            after = self.unread_of(thread_id)?;
        }
        Ok(MarkReadReport {
            thread_id,
            unread_before: before,
            unread_after: after,
            note: "cleared on this PC; the phone is asked to mark the conversation read when it supports that \
                   (the engine does not report the phone's answer)"
                .into(),
        })
    }
}
