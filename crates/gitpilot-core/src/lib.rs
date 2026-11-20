//! GitPilot engine.
//!
//! All logic lives here: GitHub auth, configuration, projects, Git, GitHub repositories,
//! CI/CD workflow generation, local CI, and security scanning. The crate never prints,
//! prompts or exits; every operation takes a [`ui::Ui`] for progress events,
//! confirmations and user-visible child processes, and returns typed, serializable
//! results. Front ends: `gitpilot-cli` (terminal) and, from v0.4.0, the desktop app.

pub mod auth;
pub mod branches;
pub mod ci_failures;
pub mod config;
pub mod deploy;
pub mod editor;
pub mod error;
pub mod git;
pub mod github;
pub mod import;
pub mod local_deploy;
pub mod pipeline;
pub mod process;
pub mod project;
pub mod scaffold;
pub mod scan;
pub mod secrets;
pub mod security;
pub mod servers;
pub mod types;
pub mod ui;
pub mod untrack;
pub mod util;

pub use error::{Cancelled, MissingScope, SecretsBlocked, SecurityGateFailed};
pub use types::{Target, Visibility};
pub use ui::{ChildCommand, ConfirmKind, Confirmation, Event, RecordingUi, Ui};

/// Engine version (same as the CLI's).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
