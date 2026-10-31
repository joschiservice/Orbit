//! `orbit-mail`: Orbit's mail ingestion service.
//!
//! A separate first-party process (so a large initial sync never affects the agent's
//! control plane) that syncs IMAP accounts (Gmail via its IMAP extensions, or any generic
//! IMAP server), archives raw messages, indexes them for full-text search and serves a
//! small JSON API on 127.0.0.1 that the agent's `mail` adapter talks to.
//!
//! Storage under `ORBIT_HOME/mail/` (all embedded, rebuildable):
//!
//! ```text
//! state.db    SQLite (WAL): accounts, folder sync state, message metadata, threads
//! index/      Tantivy full-text index (rebuild with `orbit-mail reindex`)
//! blobs/      zstd-compressed raw .eml, content-addressed by sha256 (full mode)
//! ```
//!
//! Without the default `server` feature the crate only provides what clients need:
//! [`account`], [`imap`] (login check), [`oauth`] and [`query`].

pub mod account;
pub mod imap;
pub mod oauth;
pub mod query;

#[cfg(feature = "server")]
pub mod api;
#[cfg(feature = "server")]
pub mod blobs;
#[cfg(feature = "server")]
pub mod db;
#[cfg(feature = "server")]
pub mod index;
#[cfg(feature = "server")]
pub mod mime;
#[cfg(feature = "server")]
pub mod semantic;
#[cfg(feature = "server")]
pub mod service;
#[cfg(feature = "server")]
pub mod sync;

pub use account::{AccountSpec, AuthKind, Mode, OAuthCreds, Provider, TlsMode};

/// Default API listen address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:7480";
/// Secret name (in the node's `secrets.toml`) holding the API bearer token.
pub const TOKEN_SECRET: &str = "mail_api_token";
