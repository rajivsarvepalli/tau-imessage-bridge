//! The iMessage bridge.
//!
//! Watches Messages' own database read-only for incoming texts in allowlisted threads,
//! acknowledges them with a tapback, asks a local agent CLI (Tau by default) what to say,
//! and sends the answer back through Messages. Nothing is ever written to `chat.db`.
//!
//! The library surface is the parts you might want to embed or drive yourself:
//!
//! - [`config`] — the typed view over `config.json`, including the allowlist.
//! - [`db`] — read-only access to Apple's store.
//! - [`state`] — watermarks, pauses, retry queue; one JSON file.
//! - [`agent`] — the harness contract: what we send, what we turn the answer into.
//! - [`react`] — which tapback fits a message.
//! - [`send`] — outbound text and tapbacks, through Messages.
//! - [`workspace`] — the per-thread working directories under `agent.work_root`.
//! - [`schedule`] — scheduled outbound turns: the bridge starting a conversation.
//! - [`daemon::Bridge`] — the poll loop that ties it together.
//!
//! Everything operator-specific lives in `config.json` and the rules file, so the crate
//! itself ships without anyone's name, number, or thread ids in it.

pub mod agent;
pub mod approval;
pub mod cli;
pub mod config;
pub mod daemon;
pub mod db;
pub mod doctor;
pub mod error;
pub mod exec;
pub mod grant;
pub mod logging;
pub mod media;
pub mod paths;
pub mod probe;
pub mod react;
pub mod schedule;
pub mod send;
pub mod state;
pub mod workspace;

pub use config::{Config, ConfigError, Contact};
pub use daemon::Bridge;
pub use db::{ChatStore, Msg};
pub use error::{Error, Result};
pub use state::{AlreadyRunning, State};

/// The version this binary was built from, for `bridge --version` and bug reports.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
