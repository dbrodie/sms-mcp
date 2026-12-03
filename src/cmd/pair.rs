//! `pair`: choose the phone. A phone already linked to the account is listed and selected;
//! otherwise a pairing session runs in the terminal (QR code + link + PIN; text only, works over
//! SSH). Uses the engine's `PhoneApi` and `PairingApi`.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};
use phonelink_engine::api::engine::Engine;
use phonelink_engine::api::pairing::{
    PairingCode, PairingFlow, PairingPinKind, PairingPinProblem, PairingResult, PairingStep,
};
use phonelink_engine::api::phone::PhoneChoice;
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;

use crate::engine_host::Host;
use crate::paths::{Dirs, ProcessLock};
use crate::privacy::short_id;
use crate::signin::{PasteJsonProvider, RefusingProvider, SignInProvider};

#[derive(Debug, Clone, clap::Args)]
pub struct PairArgs {
    /// Select this phone (its id, or the first characters of it) instead of asking.
    #[arg(long)]
    pub phone: Option<String>,
    /// Pair a new phone even if phones are already linked to the account.
    #[arg(long)]
    pub new: bool,
    /// Pair by opening a link on the phone and typing a PIN, instead of scanning a QR code.
    #[arg(long)]
    pub manual: bool,
    /// Draw the QR code for a terminal with a light background.
    #[arg(long)]
    pub light_terminal: bool,
    /// Give up after this many minutes.
    #[arg(long, default_value_t = 15)]
    pub timeout_mins: u64,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn expiry(code: &PairingCode) -> String {
    let left = (code.expires_at - now_secs()).max(0);
    format!("expires in {} min {:02} s", left / 60, left % 60)
}

pub fn render_qr(text: &str, light_terminal: bool) -> Result<String> {
    let code = QrCode::new(text.as_bytes()).map_err(|e| anyhow!("QR code: {e}"))?;
    let mut r = code.render::<Dense1x2>();
    r.quiet_zone(true);
    if !light_terminal {
        // Most terminals are dark: draw the light modules as blocks (like `qrencode -t UTF8`).
        r.dark_color(Dense1x2::Light).light_color(Dense1x2::Dark);
    }
    Ok(r.build())
}

/// Lines typed on stdin, read on a thread (only when stdin is a terminal).
fn stdin_lines() -> Option<tokio::sync::mpsc::UnboundedReceiver<String>> {
    if !PasteJsonProvider::stdin_is_terminal() {
        return None;
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            if tx.send(line).is_err() {
                return;
            }
        }
    });
    Some(rx)
}

fn find_phone<'a>(phones: &'a [PhoneChoice], wanted: &str) -> Result<&'a PhoneChoice> {
    let w = wanted.to_ascii_lowercase();
    let hits: Vec<_> = phones
        .iter()
        .filter(|p| p.id.to_ascii_lowercase().starts_with(&w))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("no linked phone has an id starting with {wanted:?}"),
        _ => bail!("{wanted:?} matches several phones; give more of the id"),
    }
}

fn print_phones(phones: &[PhoneChoice]) {
    for (i, p) in phones.iter().enumerate() {
        let model = p
            .model
            .as_deref()
            .filter(|m| *m != p.name)
            .map(|m| format!(", {m}"))
            .unwrap_or_default();
        let sel = if p.selected { "  (selected)" } else { "" };
        eprintln!(
            "  [{}] {}{} — id {}{}",
            i + 1,
            p.name,
            model,
            short_id(&p.id),
            sel
        );
    }
}

pub async fn run(dirs: &Dirs, args: PairArgs) -> Result<()> {
    dirs.ensure()?;
    let _lock = ProcessLock::acquire(&dirs.state, "pair")?;
    // A sign-in prompt can only be answered at a terminal.
    let provider: Arc<dyn SignInProvider> = if PasteJsonProvider::stdin_is_terminal() {
        Arc::new(PasteJsonProvider)
    } else {
        Arc::new(RefusingProvider::default())
    };
    let host = Host::build(dirs, provider)?;
    if !host.signed_in() {
        bail!("not signed in: run `sms-mcp login` first");
    }

    eprintln!("Connecting to Microsoft's services…");
    let result = tokio::select! {
        r = pair(&host.engine, &args) => r,
        _ = tokio::signal::ctrl_c() => {
            host.engine.clone().pairing().cancel();
            Err(anyhow!("interrupted"))
        }
    };
    let _ = host.engine.stop().await;
    result
}

async fn pair(engine: &Arc<Engine>, args: &PairArgs) -> Result<()> {
    let status = engine
        .start()
        .await
        .map_err(|e| anyhow!("start failed: {e}"))?;
    let phones = engine
        .clone()
        .phone()
        .phones()
        .map_err(|e| anyhow!("listing phones: {e}"))?;

    let chosen: Option<String> = if let Some(w) = &args.phone {
        Some(find_phone(&phones, w)?.id.clone())
    } else if args.new || phones.is_empty() {
        None
    } else {
        eprintln!("Phones linked to this Microsoft account:");
        print_phones(&phones);
        if let Some(sel) = phones
            .iter()
            .find(|p| p.selected)
            .filter(|_| status.phone_id.is_some())
        {
            eprintln!(
                "{} is already selected. Pass --phone <id> to switch, or --new to pair another phone.",
                sel.name
            );
            return Ok(());
        }
        if !PasteJsonProvider::stdin_is_terminal() {
            bail!(
                "several choices and no terminal: pass --phone <id> (or --new to pair a new phone)"
            );
        }
        loop {
            eprint!("Use which phone? Number, or `n` to pair a new one: ");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line)? == 0 {
                bail!("no answer");
            }
            let line = line.trim();
            if line.eq_ignore_ascii_case("n") {
                break None;
            }
            match line
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| phones.get(i))
            {
                Some(p) => break Some(p.id.clone()),
                None => eprintln!("type a number from the list"),
            }
        }
    };

    let phone_id = match chosen {
        Some(id) => id,
        None => run_pairing(engine, args).await?,
    };

    engine
        .clone()
        .phone()
        .select(phone_id.clone())
        .await
        .map_err(|e| anyhow!("selecting the phone: {e}"))?;
    eprintln!("Phone {} selected.", short_id(&phone_id));
    after_select(engine).await;
    eprintln!("Done. Start the service with `sms-mcp serve`.");
    Ok(())
}

/// Waits a little for the session and asks for the messages permission if the phone has not given
/// it (best effort; the phone shows a prompt).
async fn after_select(engine: &Arc<Engine>) {
    eprintln!("Waiting up to 60 s for the phone to connect…");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !engine.status().phone_connected && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !engine.status().phone_connected {
        eprintln!(
            "The phone did not connect yet. Open Link to Windows on the phone; `sms-mcp serve` keeps trying."
        );
        return;
    }
    eprintln!("Phone connected.");
    let m = engine.clone().messaging();
    match m.state() {
        Ok(s) if s.phone_permission => eprintln!("The phone allows messages on this PC."),
        Ok(_) => {
            eprintln!(
                "Asking the phone to allow messages on this PC; accept the prompt on the phone."
            );
            match m.request_permission().await {
                Ok(outcome) => eprintln!("Phone answered: {outcome:?}"),
                Err(e) => eprintln!("Could not ask for the messages permission: {e}"),
            }
        }
        Err(e) => eprintln!("Could not read the messages state: {e}"),
    }
}

/// Runs pairing sessions until one ends; returns the paired phone's id.
async fn run_pairing(engine: &Arc<Engine>, args: &PairArgs) -> Result<String> {
    let pairing = engine.clone().pairing();
    let mut input = stdin_lines();
    // The manual link comes from a QR session, as in the upstream app; `--manual` then switches to
    // the PIN session.
    let mut flow = PairingFlow::QrCode;
    let mut manual_requested = args.manual;
    pairing
        .start(flow)
        .map_err(|e| anyhow!("starting pairing: {e}"))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.timeout_mins * 60);
    let mut last: Option<PairingStep> = None;
    let mut manual_link: Option<String> = None;
    loop {
        if tokio::time::Instant::now() >= deadline {
            pairing.cancel();
            bail!("pairing timed out after {} minutes", args.timeout_mins);
        }
        let step = pairing.current().map(|u| u.step);
        if step != last
            && let Some(step) = step.clone()
        {
            match &step {
                PairingStep::Creating { .. } => eprintln!("Creating a pairing session…"),
                PairingStep::WaitingForScan {
                    qr_code,
                    manual_link: link,
                } => {
                    manual_link = Some(link.clone());
                    if manual_requested {
                        manual_requested = false;
                        print_manual(link, pairing.account_name());
                        flow = PairingFlow::ManualPin;
                        pairing
                            .start(flow)
                            .map_err(|e| anyhow!("starting manual pairing: {e}"))?;
                    } else {
                        eprintln!(
                            "\nOn the phone, open Link to Windows (or the camera) and scan this code:\n"
                        );
                        eprintln!("{}", render_qr(&qr_code.value, args.light_terminal)?);
                        eprintln!("The code {}.", expiry(qr_code));
                        eprintln!(
                            "\nCannot scan? Type `m` and Enter to pair with a link and a PIN instead."
                        );
                    }
                }
                PairingStep::WaitingForPin { pin, kind } => match kind {
                    PairingPinKind::Challenge => {
                        eprintln!(
                            "\nConfirm this PIN on the phone:  {}   ({})",
                            spaced(&pin.value),
                            expiry(pin)
                        )
                    }
                    PairingPinKind::Pairing => eprintln!(
                        "\nIn Link to Windows on the phone, enter this PIN:  {}   ({})",
                        spaced(&pin.value),
                        expiry(pin)
                    ),
                },
                PairingStep::PinRefresh {
                    pin,
                    kind,
                    problem,
                    refreshing,
                    failure,
                } => {
                    let why = match problem {
                        PairingPinProblem::Expired => "expired",
                        PairingPinProblem::Wrong => "did not match what the phone entered",
                    };
                    eprintln!("The PIN {} {why}.", spaced(&pin.value));
                    if let Some(f) = failure {
                        eprintln!("Getting a new PIN failed: {f:?}");
                    }
                    match kind {
                        PairingPinKind::Challenge if !refreshing => {
                            eprintln!("Getting a new PIN…");
                            pairing.refresh_challenge_pin();
                        }
                        PairingPinKind::Challenge => {}
                        PairingPinKind::Pairing => {
                            eprintln!("This PIN cannot be refreshed; starting over.");
                            pairing
                                .start(flow)
                                .map_err(|e| anyhow!("restarting pairing: {e}"))?;
                        }
                    }
                }
                PairingStep::WaitingForPermissions => {
                    eprintln!("Allow the permissions Link to Windows asks for on the phone…")
                }
                PairingStep::Completing => eprintln!("Paired; this server is learning the phone…"),
                PairingStep::Ended { result } => {
                    return match result {
                        PairingResult::Success { phone_id } => Ok(phone_id.clone()),
                        PairingResult::AccountMismatched => {
                            bail!("the phone is signed in to a different Microsoft account")
                        }
                        other => bail!("pairing ended: {other:?}"),
                    };
                }
            }
            last = Some(step);
        }

        // Typed commands: `m` switches to the manual flow.
        let typed = match input.as_mut() {
            Some(rx) => tokio::select! {
                l = rx.recv() => l,
                _ = tokio::time::sleep(Duration::from_millis(500)) => None,
            },
            None => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                None
            }
        };
        if let Some(l) = typed
            && l.trim().eq_ignore_ascii_case("m")
            && flow == PairingFlow::QrCode
        {
            match &manual_link {
                Some(link) => {
                    print_manual(link, pairing.account_name());
                    flow = PairingFlow::ManualPin;
                    pairing
                        .start(flow)
                        .map_err(|e| anyhow!("starting manual pairing: {e}"))?;
                    last = None;
                }
                None => eprintln!("wait for the QR code first"),
            }
        }
    }
}

fn print_manual(link: &str, account: Option<String>) {
    eprintln!("\nPair by hand:");
    eprintln!("  1. On the phone, open this link:\n       {link}");
    match account {
        Some(a) => eprintln!("  2. Sign in with {}.", crate::privacy::mask_account(&a)),
        None => eprintln!("  2. Sign in with the Microsoft account this server uses."),
    }
    eprintln!("  3. Enter the PIN shown below in Link to Windows.");
}

fn spaced(pin: &str) -> String {
    pin.chars().map(String::from).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_renders_as_text() {
        let q = render_qr("https://example.invalid/pair?x=1", false).unwrap();
        assert!(q.lines().count() > 10);
        assert!(q.contains('█') || q.contains('▀') || q.contains('▄'));
    }

    #[test]
    fn finds_phones_by_prefix() {
        let p = |id: &str| PhoneChoice {
            id: id.into(),
            name: "P".into(),
            model: None,
            last_seen: 0,
            selected: false,
        };
        let phones = vec![p("abc123"), p("abd456")];
        assert_eq!(find_phone(&phones, "ABC").unwrap().id, "abc123");
        assert!(find_phone(&phones, "ab").is_err());
        assert!(find_phone(&phones, "zz").is_err());
    }
}
