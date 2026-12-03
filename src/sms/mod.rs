//! The SMS feature as the MCP layer sees it: [`SmsPhone`], a small trait over "the phone", and plain
//! data types. The engine-backed implementation lives in `crate::engine_host`; tests use
//! [`fake::FakePhone`]. Other phone features (calls, notifications, ...) would get their own module
//! and trait beside this one.

pub mod fake;
pub mod paging;

use async_trait::async_trait;
use serde::Serialize;

use crate::link::LinkState;

/// Why a phone operation could not run. Every message is meant to be shown to the MCP client as is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PhoneError {
    #[error(
        "not signed in: run `sms-mcp login` (with the service stopped), then `sms-mcp pair`, then start it again"
    )]
    NotSignedIn,
    #[error("{}", crate::signin::RUN_LOGIN_AGAIN)]
    NeedsLogin,
    #[error(
        "no phone is selected: run `sms-mcp pair` (with the service stopped), then start it again"
    )]
    NoPhone,
    #[error("the service is still connecting to the Microsoft services; try again in a moment")]
    Starting,
    #[error("the phone is not connected right now ({0}); nothing was done")]
    NotConnected(String),
    #[error("unknown conversation {0}")]
    UnknownConversation(i64),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("not available: {0}")]
    NotAvailable(String),
    #[error("phone link engine error: {0}")]
    Engine(String),
}

/// A conversation member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Participant {
    /// The phone number or address as the phone reports it.
    pub address: String,
    /// The contact name from the phone's contacts, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversation {
    pub thread_id: i64,
    pub participants: Vec<Participant>,
    pub is_group: bool,
    /// Unix milliseconds of the latest message.
    pub last_message_ms: i64,
    /// The latest message's text (may be empty for attachment-only messages).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Whether the latest message was received (`true`) or sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_incoming: Option<bool>,
    /// Unread messages, as counted on this PC.
    pub unread: i64,
    /// The phone allows replying here.
    pub can_reply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Sms,
    Mms,
    Rcs,
    /// Sent from this service; the phone has not confirmed it yet.
    PendingSend,
}

impl MessageKind {
    pub fn tag(self) -> &'static str {
        match self {
            MessageKind::Sms => "sms",
            MessageKind::Mms => "mms",
            MessageKind::Rcs => "rcs",
            MessageKind::PendingSend => "pending",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub kind: MessageKind,
    /// Unique within `kind` only.
    pub id: i64,
    pub timestamp_ms: i64,
    pub incoming: bool,
    /// The sender of a received message, the recipient of a sent one.
    pub contact: Participant,
    pub text: String,
    pub read: bool,
    /// Attachments are not served; this says how many there are.
    pub attachments: usize,
    /// For messages sent from this service: `sending`, `sent` or `failed: <reason>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_state: Option<String>,
    /// The SIM (subscription id) the message used; `-1` when unknown.
    pub sim_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sim {
    pub id: i64,
    pub slot: i64,
    pub name: String,
    pub is_default_sms: bool,
}

/// Where a message goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTarget {
    Thread(i64),
    NewConversation(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    pub target: SendTarget,
    pub text: String,
    /// Only for an existing thread: the SIM to send from (it stays selected for that thread).
    pub sim_id: Option<i64>,
}

/// What a send did. A send is never retried automatically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SendReport {
    /// The engine's pending-send id.
    pub send_id: i64,
    /// `sending`, `sent` or `failed: <reason>`.
    pub state: String,
    /// The phone's answer to the request (`Success`, `TimedOut`, ...), as the engine names it.
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkReadReport {
    pub thread_id: i64,
    pub unread_before: i64,
    pub unread_after: i64,
    /// What was done: the PC count is cleared and the phone is asked to mark the conversation read
    /// when it supports that; the phone's answer is not reported by the engine.
    pub note: String,
}

/// The service's view of the phone, for `get_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PhoneStatus {
    pub link: LinkState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_model: Option<String>,
    pub connected: bool,
    /// The phone allows messages on this PC (`None` while unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_permission: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syncing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_ms: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sims: Vec<Sim>,
}

/// The phone's SMS, as the MCP tools use it.
#[async_trait]
pub trait SmsPhone: Send + Sync + 'static {
    async fn status(&self) -> PhoneStatus;
    /// Newest first. Reads the local copy; asks for fresh data first when it is old.
    async fn conversations(&self) -> Result<Vec<Conversation>, PhoneError>;
    /// Oldest first, all of them (the tool layer pages).
    async fn messages(&self, thread_id: i64) -> Result<Vec<Message>, PhoneError>;
    /// Sends once. Must not retry.
    async fn send(&self, request: SendRequest) -> Result<SendReport, PhoneError>;
    async fn mark_read(&self, thread_id: i64) -> Result<MarkReadReport, PhoneError>;
}

/// Unix milliseconds as RFC 3339 UTC (`2026-11-17T10:00:00.000Z`).
pub fn rfc3339_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_times() {
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_763_373_600_123), "2025-11-17T10:00:00.123Z");
        assert_eq!(rfc3339_ms(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }
}
