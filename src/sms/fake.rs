//! An in-memory [`SmsPhone`] for tests: scripted conversations, recorded sends and mark-reads,
//! and switchable failures.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::{
    Conversation, MarkReadReport, Message, MessageKind, Participant, PhoneError, PhoneStatus,
    SendReport, SendRequest, SendTarget, SmsPhone,
};
use crate::link::LinkState;

#[derive(Default)]
pub struct FakePhone {
    pub state: Mutex<FakeState>,
    pub send_calls: AtomicUsize,
}

pub struct FakeState {
    /// Returned by every call when set.
    pub fail_with: Option<PhoneError>,
    pub link: LinkState,
    pub conversations: Vec<Conversation>,
    pub messages: Vec<(i64, Message)>,
    pub sent: Vec<SendRequest>,
    pub marked: Vec<i64>,
    /// How long a send takes (to test the tool's wait limit).
    pub send_delay: Duration,
}

impl Default for FakeState {
    fn default() -> Self {
        Self {
            fail_with: None,
            link: LinkState::Connected,
            conversations: Vec::new(),
            messages: Vec::new(),
            sent: Vec::new(),
            marked: Vec::new(),
            send_delay: Duration::ZERO,
        }
    }
}

impl FakePhone {
    /// A phone with one two-message conversation (thread 7) and an empty one (thread 9).
    pub fn with_sample_data() -> Self {
        let p = Self::default();
        {
            let mut s = p.state.lock().unwrap();
            let alice = Participant {
                address: "+15550000001".into(),
                name: Some("Alice".into()),
            };
            s.conversations = vec![
                Conversation {
                    thread_id: 7,
                    participants: vec![alice.clone()],
                    is_group: false,
                    last_message_ms: 2_000,
                    preview: Some("see you".into()),
                    preview_incoming: Some(true),
                    unread: 1,
                    can_reply: true,
                },
                Conversation {
                    thread_id: 9,
                    participants: vec![Participant {
                        address: "+15550000002".into(),
                        name: None,
                    }],
                    is_group: false,
                    last_message_ms: 500,
                    preview: None,
                    preview_incoming: None,
                    unread: 0,
                    can_reply: true,
                },
            ];
            for (id, ts, incoming, text) in [(1, 1_000, false, "hi"), (2, 2_000, true, "see you")] {
                s.messages.push((
                    7,
                    Message {
                        kind: MessageKind::Sms,
                        id,
                        timestamp_ms: ts,
                        incoming,
                        contact: alice.clone(),
                        text: text.into(),
                        read: !incoming,
                        attachments: 0,
                        send_state: None,
                        sim_id: 1,
                    },
                ));
            }
        }
        p
    }

    pub fn set_failure(&self, e: Option<PhoneError>) {
        self.state.lock().unwrap().fail_with = e;
    }

    fn check(&self) -> Result<(), PhoneError> {
        match &self.state.lock().unwrap().fail_with {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl SmsPhone for FakePhone {
    async fn status(&self) -> PhoneStatus {
        let s = self.state.lock().unwrap();
        PhoneStatus {
            link: s.link,
            detail: s.fail_with.as_ref().map(ToString::to_string),
            phone_name: Some("Fake phone".into()),
            phone_model: None,
            connected: s.link == LinkState::Connected,
            messages_permission: Some(true),
            syncing: Some(false),
            last_sync_ms: None,
            sims: Vec::new(),
        }
    }

    async fn conversations(&self) -> Result<Vec<Conversation>, PhoneError> {
        self.check()?;
        Ok(self.state.lock().unwrap().conversations.clone())
    }

    async fn messages(&self, thread_id: i64) -> Result<Vec<Message>, PhoneError> {
        self.check()?;
        let s = self.state.lock().unwrap();
        if !s.conversations.iter().any(|c| c.thread_id == thread_id) {
            return Err(PhoneError::UnknownConversation(thread_id));
        }
        Ok(s.messages
            .iter()
            .filter(|(t, _)| *t == thread_id)
            .map(|(_, m)| m.clone())
            .collect())
    }

    async fn send(&self, request: SendRequest) -> Result<SendReport, PhoneError> {
        self.check()?;
        let n = self.send_calls.fetch_add(1, Ordering::SeqCst) as i64 + 1;
        let delay = self.state.lock().unwrap().send_delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let SendTarget::Thread(t) = request.target
            && !self
                .state
                .lock()
                .unwrap()
                .conversations
                .iter()
                .any(|c| c.thread_id == t)
        {
            return Err(PhoneError::UnknownConversation(t));
        }
        self.state.lock().unwrap().sent.push(request);
        Ok(SendReport {
            send_id: n,
            state: "sent".into(),
            outcome: "Success".into(),
        })
    }

    async fn mark_read(&self, thread_id: i64) -> Result<MarkReadReport, PhoneError> {
        self.check()?;
        let mut s = self.state.lock().unwrap();
        let conv = s
            .conversations
            .iter_mut()
            .find(|c| c.thread_id == thread_id)
            .ok_or(PhoneError::UnknownConversation(thread_id))?;
        let before = conv.unread;
        conv.unread = 0;
        s.marked.push(thread_id);
        Ok(MarkReadReport {
            thread_id,
            unread_before: before,
            unread_after: 0,
            note: "fake".into(),
        })
    }
}
