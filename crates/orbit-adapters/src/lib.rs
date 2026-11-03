//! Orbit service adapters.
//!
//! An adapter turns a service's API into typed intents (JSON Schema input/output plus a
//! permission level), events, glances and search hits. This crate provides six kinds:
//!
//! * [`paperless`]: paperless-ngx REST API (`paperless.*`, event `paperless.document_added`).
//! * [`lmstudio`]: LM Studio (`lmstudio.*`) and the internal `llm.chat` / `llm.status`.
//! * [`ollama`]: Ollama (`ollama.*`), a drop-in alternative to LM Studio for the internal
//!   `llm.chat` / `llm.status`.
//! * [`web`]: built-in `web.fetch` (robots.txt aware, rate limited, cached).
//! * [`nasa`]: cached NASA photos for ambient mode (`nasa.today`, `nasa.rotation`,
//!   `nasa.image`, `nasa.refresh`).
//! * [`mail`]: the agent side of the `orbit-mail` service (`mail.search`, `mail.get`,
//!   `mail.thread`, `mail.accounts`, `mail.sync`, `mail.to_paperless`, event `mail.received`).
//!
//! The agent builds instances through [`factories`].

use orbit_core::AdapterFactory;
use std::sync::Arc;

mod common;
pub mod diff;
pub mod lmstudio;
pub mod mail;
pub mod nasa;
pub mod ollama;
pub mod paperless;
pub mod testutil;
pub mod web;

pub use diff::text_diff;
pub use lmstudio::{LmStudioAdapter, LmStudioFactory};
pub use mail::{MailAdapter, MailFactory};
pub use nasa::{NasaAdapter, NasaFactory};
pub use ollama::{OllamaAdapter, OllamaFactory};
pub use paperless::{PaperlessAdapter, PaperlessFactory};
pub use web::{WebAdapter, WebFactory};

/// All adapter factories provided by this crate, keyed by their `kind()`
/// ("paperless", "lmstudio", "web", "nasa", "mail", "ollama").
pub fn factories() -> Vec<Arc<dyn AdapterFactory>> {
    vec![
        Arc::new(PaperlessFactory),
        Arc::new(LmStudioFactory),
        Arc::new(WebFactory),
        Arc::new(NasaFactory),
        Arc::new(MailFactory),
        Arc::new(OllamaFactory),
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn factory_kinds() {
        let kinds: Vec<String> = super::factories()
            .iter()
            .map(|f| f.kind().to_string())
            .collect();
        assert_eq!(
            kinds,
            vec!["paperless", "lmstudio", "web", "nasa", "mail", "ollama"]
        );
    }
}
