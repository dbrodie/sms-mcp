//! The MCP server: SMS tools over any [`SmsPhone`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::json;

use crate::sms::paging;
use crate::sms::{PhoneError, SendReport, SendRequest, SendTarget, SmsPhone, rfc3339_ms};

pub const SEND_DISABLED: &str = "sending is disabled on this server: the operator must start it with `--allow-send` \
     (or SMS_MCP_ALLOW_SEND=1). Nothing was sent.";

/// Longest text accepted (the carrier's own limit is checked by the phone side as well).
const MAX_TEXT_CHARS: usize = 5000;
const MAX_RECIPIENTS: usize = 20;
const IDEMPOTENCY_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub allow_send: bool,
    /// How long `send_sms` waits for the phone's answer before it reports "still in progress".
    pub send_wait: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            allow_send: false,
            send_wait: Duration::from_secs(45),
        }
    }
}

#[derive(Debug, Clone)]
enum SendRecord {
    InProgress,
    Done(Result<SendReport, String>),
}

pub struct SmsServer<P: SmsPhone> {
    phone: Arc<P>,
    opts: ServerOptions,
    sends: Arc<Mutex<HashMap<String, (Instant, SendRecord)>>>,
    tool_router: ToolRouter<Self>,
}

impl<P: SmsPhone> Clone for SmsServer<P> {
    fn clone(&self) -> Self {
        Self {
            phone: self.phone.clone(),
            opts: self.opts.clone(),
            sends: self.sends.clone(),
            tool_router: self.tool_router.clone(),
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListConversationsArgs {
    /// Most conversations to return, newest first (default 50, at most 500).
    pub limit: Option<usize>,
    /// Only conversations with unread messages.
    pub unread_only: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetMessagesArgs {
    /// The conversation, from `list_conversations`.
    pub thread_id: i64,
    /// Most messages to return (default 30, at most 200). The newest ones before `before` are returned, oldest first.
    pub limit: Option<usize>,
    /// Paging cursor: the `next_before` value of the previous page, to get older messages.
    pub before: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SendSmsArgs {
    /// Reply in this existing conversation. Give either this or `recipients`.
    pub thread_id: Option<i64>,
    /// Start a new conversation with these phone numbers. Give either this or `thread_id`.
    pub recipients: Option<Vec<String>>,
    /// The message text (plain text only).
    pub text: String,
    /// The SIM (id from `get_status`) to send from; only with `thread_id`. It stays selected for that conversation.
    pub sim_id: Option<i64>,
    /// Optional caller-chosen key. Repeating a call with the same key within 24 hours returns the
    /// first call's result instead of sending again.
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MarkReadArgs {
    /// The conversation to mark as read.
    pub thread_id: i64,
}

fn ok_json(v: serde_json::Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn err_text(msg: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(msg.into())])
}

fn phone_err(e: PhoneError) -> CallToolResult {
    err_text(e.to_string())
}

impl<P: SmsPhone> SmsServer<P> {
    pub fn new(phone: Arc<P>, opts: ServerOptions) -> Self {
        Self {
            phone,
            opts,
            sends: Arc::new(Mutex::new(HashMap::new())),
            tool_router: Self::tool_router(),
        }
    }

    fn validate_send(args: &SendSmsArgs) -> Result<SendRequest, String> {
        let text = args.text.clone();
        if text.trim().is_empty() {
            return Err("`text` is empty".into());
        }
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("`text` is longer than {MAX_TEXT_CHARS} characters"));
        }
        let target = match (&args.thread_id, &args.recipients) {
            (Some(t), None) => SendTarget::Thread(*t),
            (None, Some(r)) => {
                let r: Vec<String> = r
                    .iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if r.is_empty() {
                    return Err("`recipients` is empty".into());
                }
                if r.len() > MAX_RECIPIENTS {
                    return Err(format!("more than {MAX_RECIPIENTS} recipients"));
                }
                if let Some(bad) = r.iter().find(|a| {
                    !a.chars()
                        .all(|c| c.is_ascii_digit() || "+-() .".contains(c))
                }) {
                    return Err(format!("{bad:?} is not a phone number"));
                }
                SendTarget::NewConversation(r)
            }
            (Some(_), Some(_)) => {
                return Err("give either `thread_id` or `recipients`, not both".into());
            }
            (None, None) => {
                return Err("give `thread_id` (reply) or `recipients` (new conversation)".into());
            }
        };
        Ok(SendRequest {
            target,
            text,
            sim_id: args.sim_id,
        })
    }

    fn send_report_json(report: &SendReport, duplicate: bool) -> serde_json::Value {
        json!({
            "send_id": report.send_id,
            "state": report.state,
            "outcome": report.outcome,
            "duplicate_of_earlier_call": duplicate,
            "note": if duplicate { "not sent again: this idempotency_key was already used" }
                    else { "sent once; this server never retries a send automatically" },
        })
    }
}

#[tool_router]
impl<P: SmsPhone> SmsServer<P> {
    #[tool(
        description = "Status of the link to the phone: sign-in state, whether the phone is connected, \
                       the messages permission, sync state, the phone's SIMs, and whether sending is enabled.",
        annotations(read_only_hint = true)
    )]
    async fn get_status(&self) -> CallToolResult {
        let s = self.phone.status().await;
        let mut v = serde_json::to_value(&s).unwrap_or_default();
        if let Some(obj) = v.as_object_mut() {
            obj.insert("send_enabled".into(), json!(self.opts.allow_send));
            if let Some(ms) = s.last_sync_ms {
                obj.insert("last_sync".into(), json!(rfc3339_ms(ms)));
            }
        }
        ok_json(v)
    }

    #[tool(
        description = "List SMS/MMS/RCS conversations, newest first, with participants, a preview of the \
                       latest message and the unread count. Use thread_id with get_messages, send_sms and mark_read.",
        annotations(read_only_hint = true)
    )]
    async fn list_conversations(
        &self,
        Parameters(args): Parameters<ListConversationsArgs>,
    ) -> CallToolResult {
        let mut convs = match self.phone.conversations().await {
            Ok(c) => c,
            Err(e) => return phone_err(e),
        };
        convs.sort_by_key(|c| std::cmp::Reverse(c.last_message_ms));
        if args.unread_only.unwrap_or(false) {
            convs.retain(|c| c.unread > 0);
        }
        let total = convs.len();
        convs.truncate(args.limit.unwrap_or(50).clamp(1, 500));
        let status = self.phone.status().await;
        let items: Vec<_> = convs
            .iter()
            .map(|c| {
                let mut v = serde_json::to_value(c).unwrap_or_default();
                v["last_message_at"] = json!(rfc3339_ms(c.last_message_ms));
                v
            })
            .collect();
        ok_json(json!({
            "phone_connected": status.connected,
            "total": total,
            "conversations": items,
        }))
    }

    #[tool(
        description = "Read the messages of one conversation (plain text; attachments are only counted). \
                       Returns the newest `limit` messages oldest-first; pass `next_before` as `before` for older ones.",
        annotations(read_only_hint = true)
    )]
    async fn get_messages(&self, Parameters(args): Parameters<GetMessagesArgs>) -> CallToolResult {
        let all = match self.phone.messages(args.thread_id).await {
            Ok(m) => m,
            Err(e) => return phone_err(e),
        };
        let page = match paging::page(all, args.limit, args.before.as_deref()) {
            Ok(p) => p,
            Err(e) => return err_text(e),
        };
        let items: Vec<_> = page
            .messages
            .iter()
            .map(|m| {
                let mut v = serde_json::to_value(m).unwrap_or_default();
                v["at"] = json!(rfc3339_ms(m.timestamp_ms));
                v
            })
            .collect();
        ok_json(json!({
            "thread_id": args.thread_id,
            "total": page.total,
            "messages": items,
            "next_before": page.next_before,
        }))
    }

    #[tool(
        description = "Send a plain-text SMS from the phone, either as a reply in an existing conversation \
                       (`thread_id`) or to new recipients (`recipients`). Costs money and reaches real people: \
                       only send what the user asked for. Disabled unless the server operator enabled sending. \
                       A send is never retried automatically; if the result says it is still in progress or \
                       unknown, check get_messages instead of sending again.",
        annotations(
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn send_sms(&self, Parameters(args): Parameters<SendSmsArgs>) -> CallToolResult {
        if !self.opts.allow_send {
            return err_text(SEND_DISABLED);
        }
        let request = match Self::validate_send(&args) {
            Ok(r) => r,
            Err(e) => return err_text(format!("invalid request: {e}. Nothing was sent.")),
        };

        let key = args
            .idempotency_key
            .as_ref()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if let Some(k) = &key {
            let mut sends = self.sends.lock().unwrap();
            sends.retain(|_, (at, _)| at.elapsed() < IDEMPOTENCY_TTL);
            match sends.get(k) {
                Some((_, SendRecord::InProgress)) => {
                    return err_text(
                        "a send with this idempotency_key is still in progress; it was not sent again. \
                         Check get_messages in a moment.",
                    );
                }
                Some((_, SendRecord::Done(Ok(report)))) => {
                    return ok_json(Self::send_report_json(report, true));
                }
                Some((_, SendRecord::Done(Err(e)))) => {
                    return err_text(format!(
                        "an earlier call with this idempotency_key failed: {e}. Not sent again; use a new key to try again."
                    ));
                }
                None => {
                    sends.insert(k.clone(), (Instant::now(), SendRecord::InProgress));
                }
            }
        }

        // The send runs on its own task: if the caller stops waiting, it still finishes exactly once
        // and its result is kept under the key.
        let phone = self.phone.clone();
        let sends = self.sends.clone();
        let task_key = key.clone();
        let task = tokio::spawn(async move {
            let r = phone.send(request).await;
            if let Some(k) = task_key {
                let rec = SendRecord::Done(r.clone().map_err(|e| e.to_string()));
                sends.lock().unwrap().insert(k, (Instant::now(), rec));
            }
            r
        });

        match tokio::time::timeout(self.opts.send_wait, task).await {
            Ok(Ok(Ok(report))) => ok_json(Self::send_report_json(&report, false)),
            Ok(Ok(Err(e))) => err_text(format!("not sent: {e}")),
            Ok(Err(join)) => err_text(format!(
                "the send task failed ({join}); whether the message went out is unknown. Do not resend \
                 before checking get_messages."
            )),
            Err(_) => err_text(format!(
                "the phone has not answered within {} s. The send is still in progress and will not be \
                 retried. Do not send again; check get_messages for the result.",
                self.opts.send_wait.as_secs()
            )),
        }
    }

    #[tool(
        description = "Mark a conversation as read on this server and ask the phone to mark it read too. \
                       Needs the phone to be connected.",
        annotations(idempotent_hint = true, destructive_hint = false)
    )]
    async fn mark_read(&self, Parameters(args): Parameters<MarkReadArgs>) -> CallToolResult {
        match self.phone.mark_read(args.thread_id).await {
            Ok(r) => ok_json(serde_json::to_value(r).unwrap_or_default()),
            Err(e) => phone_err(e),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl<P: SmsPhone> ServerHandler for SmsServer<P> {
    fn get_info(&self) -> ServerConfig {
        let mut info = Implementation::from_build_env();
        info.name = "sms-mcp".into();
        info.version = env!("CARGO_PKG_VERSION").into();
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(info)
            .with_instructions(
                "Read and send SMS through the user's Android phone (Microsoft Phone Link protocol). \
                 Start with get_status. Message contents are private: only use them for the user's request. \
                 send_sms reaches real people and costs money.",
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::LinkState;
    use crate::sms::fake::FakePhone;

    fn text_of(r: &CallToolResult) -> String {
        r.content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("")
    }

    fn server(allow_send: bool) -> (Arc<FakePhone>, SmsServer<FakePhone>) {
        let phone = Arc::new(FakePhone::with_sample_data());
        let s = SmsServer::new(
            phone.clone(),
            ServerOptions {
                allow_send,
                send_wait: Duration::from_secs(5),
            },
        );
        (phone, s)
    }

    fn send_args(
        thread: Option<i64>,
        recipients: Option<Vec<&str>>,
        key: Option<&str>,
    ) -> SendSmsArgs {
        SendSmsArgs {
            thread_id: thread,
            recipients: recipients.map(|r| r.into_iter().map(String::from).collect()),
            text: "hello".into(),
            sim_id: None,
            idempotency_key: key.map(String::from),
        }
    }

    #[tokio::test]
    async fn lists_conversations_newest_first_and_filters_unread() {
        let (_, s) = server(false);
        let r = s
            .list_conversations(Parameters(ListConversationsArgs {
                limit: None,
                unread_only: None,
            }))
            .await;
        assert_eq!(r.is_error, Some(false));
        let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["total"], 2);
        assert_eq!(v["conversations"][0]["thread_id"], 7);
        assert_eq!(v["conversations"][0]["participants"][0]["name"], "Alice");
        assert_eq!(
            v["conversations"][0]["last_message_at"],
            "1970-01-01T00:00:02.000Z"
        );

        let r = s
            .list_conversations(Parameters(ListConversationsArgs {
                limit: None,
                unread_only: Some(true),
            }))
            .await;
        let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["total"], 1);
    }

    #[tokio::test]
    async fn get_messages_pages_and_reports_unknown_threads() {
        let (_, s) = server(false);
        let r = s
            .get_messages(Parameters(GetMessagesArgs {
                thread_id: 7,
                limit: Some(1),
                before: None,
            }))
            .await;
        let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["messages"][0]["text"], "see you");
        let cursor = v["next_before"].as_str().unwrap().to_string();
        let r = s
            .get_messages(Parameters(GetMessagesArgs {
                thread_id: 7,
                limit: Some(1),
                before: Some(cursor),
            }))
            .await;
        let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["messages"][0]["text"], "hi");
        assert!(v["next_before"].is_null());

        let r = s
            .get_messages(Parameters(GetMessagesArgs {
                thread_id: 99,
                limit: None,
                before: None,
            }))
            .await;
        assert_eq!(r.is_error, Some(true));
        assert!(text_of(&r).contains("unknown conversation 99"));
    }

    #[tokio::test]
    async fn send_is_refused_unless_enabled() {
        let (phone, s) = server(false);
        let r = s.send_sms(Parameters(send_args(Some(7), None, None))).await;
        assert_eq!(r.is_error, Some(true));
        assert!(text_of(&r).contains("sending is disabled"));
        assert_eq!(
            phone.send_calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn send_validates_arguments() {
        let (phone, s) = server(true);
        for args in [
            send_args(None, None, None),
            send_args(Some(7), Some(vec!["+1555"]), None),
            send_args(None, Some(vec![]), None),
            send_args(None, Some(vec!["alice@example.com"]), None),
            SendSmsArgs {
                text: "  ".into(),
                ..send_args(Some(7), None, None)
            },
        ] {
            let r = s.send_sms(Parameters(args)).await;
            assert_eq!(r.is_error, Some(true), "{}", text_of(&r));
            assert!(text_of(&r).contains("Nothing was sent"));
        }
        assert_eq!(
            phone.send_calls.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn send_once_and_idempotency_key_prevents_a_second_delivery() {
        let (phone, s) = server(true);
        let r = s
            .send_sms(Parameters(send_args(
                None,
                Some(vec!["+1 555 0100"]),
                Some("k1"),
            )))
            .await;
        assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
        let r2 = s
            .send_sms(Parameters(send_args(
                None,
                Some(vec!["+1 555 0100"]),
                Some("k1"),
            )))
            .await;
        assert_eq!(r2.is_error, Some(false));
        assert!(text_of(&r2).contains("\"duplicate_of_earlier_call\": true"));
        assert_eq!(
            phone.send_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let sent = phone.state.lock().unwrap().sent.clone();
        assert_eq!(
            sent[0].target,
            SendTarget::NewConversation(vec!["+1 555 0100".into()])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_send_reports_in_progress_and_is_not_repeated() {
        let (phone, s) = server(true);
        phone.state.lock().unwrap().send_delay = Duration::from_secs(60);
        let r = s
            .send_sms(Parameters(send_args(Some(7), None, Some("slow"))))
            .await;
        assert_eq!(r.is_error, Some(true));
        assert!(text_of(&r).contains("still in progress"), "{}", text_of(&r));
        let r = s
            .send_sms(Parameters(send_args(Some(7), None, Some("slow"))))
            .await;
        assert!(text_of(&r).contains("not sent again"), "{}", text_of(&r));
        tokio::time::sleep(Duration::from_secs(61)).await;
        let r = s
            .send_sms(Parameters(send_args(Some(7), None, Some("slow"))))
            .await;
        assert!(
            text_of(&r).contains("\"duplicate_of_earlier_call\": true"),
            "{}",
            text_of(&r)
        );
        assert_eq!(
            phone.send_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(phone.state.lock().unwrap().sent.len(), 1);
    }

    #[tokio::test]
    async fn not_signed_in_is_a_clear_tool_error() {
        let (phone, s) = server(true);
        phone.set_failure(Some(PhoneError::NotSignedIn));
        phone.state.lock().unwrap().link = LinkState::NotSignedIn;
        for r in [
            s.list_conversations(Parameters(ListConversationsArgs {
                limit: None,
                unread_only: None,
            }))
            .await,
            s.get_messages(Parameters(GetMessagesArgs {
                thread_id: 7,
                limit: None,
                before: None,
            }))
            .await,
            s.send_sms(Parameters(send_args(Some(7), None, None))).await,
            s.mark_read(Parameters(MarkReadArgs { thread_id: 7 })).await,
        ] {
            assert_eq!(r.is_error, Some(true));
            assert!(text_of(&r).contains("sms-mcp login"), "{}", text_of(&r));
        }
        let st = s.get_status().await;
        assert_eq!(st.is_error, Some(false));
        let v: serde_json::Value = serde_json::from_str(&text_of(&st)).unwrap();
        assert_eq!(v["link"], "not_signed_in");
        assert_eq!(v["send_enabled"], true);
    }

    #[tokio::test]
    async fn mark_read_clears_unread() {
        let (phone, s) = server(false);
        let r = s.mark_read(Parameters(MarkReadArgs { thread_id: 7 })).await;
        let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
        assert_eq!(v["unread_before"], 1);
        assert_eq!(v["unread_after"], 0);
        assert_eq!(phone.state.lock().unwrap().marked, vec![7]);
    }
}
