//! Paging a conversation's messages backwards in time with an opaque cursor.
//!
//! Order is `(timestamp_ms, kind, id)`, so messages that share a millisecond are neither skipped nor
//! repeated. A page holds the newest `limit` messages strictly older than the cursor, oldest first;
//! `next_before` is the cursor for the page before it.

use super::Message;

pub const DEFAULT_LIMIT: usize = 30;
pub const MAX_LIMIT: usize = 200;

type Key = (i64, &'static str, i64);

fn key(m: &Message) -> Key {
    (m.timestamp_ms, m.kind.tag(), m.id)
}

fn encode(k: Key) -> String {
    format!("{}:{}:{}", k.0, k.1, k.2)
}

fn decode(s: &str) -> Option<Key> {
    let mut it = s.splitn(3, ':');
    let ts = it.next()?.parse().ok()?;
    let kind = match it.next()? {
        "sms" => "sms",
        "mms" => "mms",
        "rcs" => "rcs",
        "pending" => "pending",
        _ => return None,
    };
    let id = it.next()?.parse().ok()?;
    Some((ts, kind, id))
}

#[derive(Debug)]
pub struct Page {
    pub messages: Vec<Message>,
    /// Pass as `before` to get older messages; `None` when there are none.
    pub next_before: Option<String>,
    pub total: usize,
}

/// One page of `all` (any order). `before`: a cursor from an earlier page; `limit` is clamped to
/// `1..=MAX_LIMIT`.
pub fn page(
    mut all: Vec<Message>,
    limit: Option<usize>,
    before: Option<&str>,
) -> Result<Page, String> {
    let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let total = all.len();
    all.sort_by(|a, b| key(a).cmp(&key(b)));
    let end = match before {
        None => all.len(),
        Some(c) => {
            let k = decode(c).ok_or_else(|| format!("invalid `before` cursor {c:?}"))?;
            all.partition_point(|m| key(m) < k)
        }
    };
    let start = end.saturating_sub(limit);
    let next_before = (start > 0).then(|| encode(key(&all[start])));
    all.truncate(end);
    let messages = all.split_off(start);
    Ok(Page {
        messages,
        next_before,
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sms::{MessageKind, Participant};

    fn msg(kind: MessageKind, id: i64, ts: i64) -> Message {
        Message {
            kind,
            id,
            timestamp_ms: ts,
            incoming: true,
            contact: Participant {
                address: "1".into(),
                name: None,
            },
            text: format!("m{id}"),
            read: true,
            attachments: 0,
            send_state: None,
            sim_id: -1,
        }
    }

    #[test]
    fn pages_backwards_without_gaps_or_repeats() {
        // Two messages share a timestamp.
        let all: Vec<_> = (0..7)
            .map(|i| msg(MessageKind::Sms, i, 1000 + (i / 2) * 10))
            .collect();
        let mut seen = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let p = page(all.clone(), Some(3), before.as_deref()).unwrap();
            assert!(
                p.messages.windows(2).all(|w| key(&w[0]) < key(&w[1])),
                "oldest first"
            );
            let mut ids: Vec<_> = p.messages.iter().map(|m| m.id).collect();
            ids.extend(seen);
            seen = ids;
            match p.next_before {
                Some(c) => before = Some(c),
                None => break,
            }
        }
        assert_eq!(seen, (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn first_page_is_the_newest() {
        let all = vec![
            msg(MessageKind::Sms, 1, 10),
            msg(MessageKind::Mms, 1, 20),
            msg(MessageKind::Sms, 2, 30),
        ];
        let p = page(all, Some(2), None).unwrap();
        assert_eq!(
            p.messages
                .iter()
                .map(|m| m.timestamp_ms)
                .collect::<Vec<_>>(),
            vec![20, 30]
        );
        assert_eq!(p.next_before.as_deref(), Some("20:mms:1"));
        assert_eq!(p.total, 3);
    }

    #[test]
    fn bad_cursor_and_limits() {
        let all = vec![msg(MessageKind::Sms, 1, 10)];
        assert!(page(all.clone(), None, Some("x")).is_err());
        assert_eq!(page(all.clone(), Some(0), None).unwrap().messages.len(), 1);
        let p = page(all, Some(10_000), Some("5:sms:0")).unwrap();
        assert!(p.messages.is_empty());
        assert!(p.next_before.is_none());
    }
}
