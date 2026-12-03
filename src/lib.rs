//! sms-mcp: a headless service that talks to the stock "Link to Windows" Android app through the
//! Microsoft Phone Link protocol (via the `phonelink-engine` crate) and exposes the phone's SMS as
//! MCP tools.

pub mod cmd;
pub mod deviceauth;
pub mod engine_host;
pub mod http;
pub mod link;
pub mod mcp;
pub mod paths;
pub mod privacy;
pub mod signin;
pub mod sms;
pub mod store;
pub mod webstatus;

pub use deviceauth::LoginPrompt;
