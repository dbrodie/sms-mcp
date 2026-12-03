//! `status`: what is stored, offline. No network: the engine core is built (it reads the store) but
//! never started.

use std::sync::Arc;

use anyhow::Result;
use phonelink_engine::api::events::{EngineEvent, EventBridge, EventSink};
use phonelink_engine::config::EngineConfig;
use phonelink_engine::edge::SecureStore;
use phonelink_engine::engine::EngineCore;
use phonelink_engine::tap::null_tap;

use crate::deviceauth::SESSION_KEY;
use crate::engine_host::{Parts, SELECTED_PHONE_KEY, USER_SESSION_KEY};
use crate::paths::{Dirs, ProcessLock};
use crate::privacy::{mask_account, short_id};
use crate::signin::RefusingProvider;

struct Discard;
impl EventSink for Discard {
    fn on_event(&self, _: EngineEvent) {}
}

pub fn run(dirs: &Dirs) -> Result<()> {
    let busy = ProcessLock::acquire_probe(&dirs.state);
    let parts = Parts::new(dirs, Arc::new(RefusingProvider::default()))?;
    let store = parts.store.clone();

    println!("state dir:  {}", dirs.state.display());
    println!("data dir:   {}", dirs.data.display());
    println!(
        "service:    {}",
        if busy {
            "another sms-mcp process holds the state directory (serve running?)"
        } else {
            "not running"
        }
    );

    let device = store.has("auth/live/device");
    println!(
        "device registered with Microsoft: {}",
        if device { "yes" } else { "no" }
    );

    match store.load_json(USER_SESSION_KEY) {
        None if store.has(SESSION_KEY) => {
            println!("sign-in:    stored (device code, renews automatically)")
        }
        None => println!("sign-in:    none (run `sms-mcp login`)"),
        Some(v) => {
            let who = v
                .get("sSigninName")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(mask_account);
            let expires = v
                .get("sDAExpires")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty());
            println!(
                "sign-in:    stored{}{}",
                who.map(|w| format!(" for {w}")).unwrap_or_default(),
                expires
                    .map(|e| format!(", user token expires {e}"))
                    .unwrap_or_default()
            );
        }
    }

    let core = EngineCore::build(
        EngineConfig::production(),
        parts.edges,
        parts.features,
        null_tap(),
        EventBridge::new(Arc::new(Discard)),
    )
    .map_err(|e| anyhow::anyhow!("reading the engine state: {e}"))?;

    match core.auth.account_info() {
        None => println!("enrollment: not provisioned"),
        Some(a) => println!(
            "enrollment: {:?}, environment {:?}, this PC {}",
            a.state,
            a.environment,
            a.dcg_client_id
                .as_deref()
                .map(short_id)
                .unwrap_or_else(|| "-".into())
        ),
    }

    let selected = store
        .load(SELECTED_PHONE_KEY.to_string())
        .ok()
        .flatten()
        .and_then(|b| String::from_utf8(b).ok());
    let phones = core.phones();
    if phones.is_empty() {
        println!("phones:     none known (run `sms-mcp pair` after login)");
    } else {
        println!("phones:");
        for p in phones {
            let mark = if selected
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&p.client.id))
            {
                "*"
            } else {
                " "
            };
            let name = p
                .info
                .name
                .clone()
                .or_else(|| p.info.model_name.clone())
                .unwrap_or_else(|| "Phone".into());
            println!("  {mark} {name} ({})", short_id(&p.client.id));
        }
    }
    match selected {
        Some(id) => println!("selected phone: {}", short_id(&id)),
        None => println!("selected phone: none"),
    }

    let msgs = std::fs::read_dir(dirs.data.join("phones"))
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("messaging.sqlite3").is_file())
                .count()
        })
        .unwrap_or(0);
    println!("message stores: {msgs}");
    Ok(())
}
