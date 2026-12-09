//! mcp-melcloud-home as a library: the MELCloud Home client and the tools built on it,
//! without the stdio transport.
//!
//! The `mcp-melcloud-home` binary serves these tools over MCP and keeps the account in the
//! macOS login keychain. Another host (an app) brings its own secret store
//! ([`session::SecretStore`]) and runs the same tools with [`server::run`]:
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use mcp_melcloud_home::session::SecretStore;
//! # async fn demo(keychain: Arc<dyn SecretStore>) -> Result<(), String> {
//! use mcp_melcloud_home::{client::Client, config::Config, server};
//! use mcp_melcloud_home::session::{Credentials, Store};
//!
//! let client = Client::with_store(Config::default(), Store::host(keychain))
//!     .map_err(|e| e.to_string())?;
//! // Once, from the host's sign-in form: checks the account and stores it.
//! let creds = Credentials { email: "you@example.com".into(), password: "…".into() };
//! client.sign_in(&creds).await.map_err(|e| e.to_string())?;
//! // Then, in any later process:
//! let json = server::run(&client, "get_status", "{}").await?;
//! # Ok(()) }
//! ```
//!
//! The refresh token is single-use: a host store must be the only place it lives, read
//! again before every refresh. Two devices each need their own store and their own sign-in.

pub mod auth;
pub mod client;
pub mod config;
pub mod context;
pub mod control;
pub mod energy;
#[cfg(test)]
mod mock;
pub mod reports;
pub mod server;
pub mod session;
pub mod status;
pub mod temperatures;
pub mod util;
