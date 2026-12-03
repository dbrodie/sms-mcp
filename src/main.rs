use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use sms_mcp::cmd;
use sms_mcp::paths::{Dirs, default_dir};

#[derive(Parser)]
#[command(
    name = "sms-mcp",
    version,
    about = "Your Android phone's SMS as MCP tools, through Link to Windows"
)]
struct Cli {
    /// Secrets and identity (keep private; back it up).
    #[arg(long, global = true, env = "SMS_MCP_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Synced phone data (messages, contacts).
    #[arg(long, global = true, env = "SMS_MCP_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in to the Microsoft account (shows a code to enter; contacts Microsoft).
    Login(cmd::login::LoginArgs),
    /// Select a linked phone or pair a new one (contacts Microsoft and the phone).
    Pair(cmd::pair::PairArgs),
    /// Show the stored sign-in, enrollment and phone (offline).
    Status,
    /// Run the service: keep the phone connected and serve MCP (stdio by default).
    Serve(cmd::serve::ServeArgs),
}

fn init_logging() {
    // Stdout may carry MCP (stdio transport): logs go to stderr. The engine's own logs are kept at
    // `warn` by default; raising them (RUST_LOG) may show identifiers the engine logs.
    let filter = tracing_subscriber::EnvFilter::try_from_env("SMS_MCP_LOG")
        .or_else(|_| tracing_subscriber::EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| "warn,sms_mcp=info".into());
    use std::io::IsTerminal;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() -> ExitCode {
    init_logging();
    let cli = Cli::parse();
    let dirs = Dirs::new(
        cli.state_dir.unwrap_or_else(|| default_dir("state")),
        cli.data_dir.unwrap_or_else(|| default_dir("data")),
    );
    let r = match cli.command {
        Command::Login(a) => cmd::login::run(&dirs, a).await,
        Command::Pair(a) => cmd::pair::run(&dirs, a).await,
        Command::Status => cmd::status::run(&dirs),
        Command::Serve(a) => cmd::serve::run(&dirs, a).await,
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sms-mcp: {e:#}");
            ExitCode::FAILURE
        }
    }
}
