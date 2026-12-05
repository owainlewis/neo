//! The interactive terminal UI. Not part of this build yet: Phase 3 of the
//! port replaces [`run`] with the real thing. Everything the UI needs from
//! the command line is already assembled into [`Options`].

use std::path::PathBuf;
use std::sync::Arc;

use neo_base::Ctx;
use neo_support::skills::Skill;
use tokio::sync::mpsc;

use crate::agent::Agent;
use crate::cli::io::Streams;
use crate::{subagent, workflow};

/// Whether this build can start the UI. The command line checks it before
/// doing anything that only makes sense with a UI attached (creating a
/// session file, fetching a model catalogue).
pub const AVAILABLE: bool = false;

/// One entry of the model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub id: String,
    pub name: String,
    pub description: String,
}

impl ModelChoice {
    pub fn new(id: &str, name: &str, description: &str) -> Self {
        ModelChoice {
            id: id.to_string(),
            name: name.to_string(),
            description: description.to_string(),
        }
    }
}

/// Persists the session after each turn.
pub type AfterSend = Box<dyn FnMut() -> Result<(), String> + Send>;
/// Switches the active model (and the subagents that follow it).
pub type ModelSwitcher = Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Everything `neo chat` hands to the UI.
pub struct Options {
    pub agent: Arc<Agent>,
    pub model: String,
    pub version: &'static str,
    /// `None` when the working directory could not be determined.
    pub cwd: Option<PathBuf>,
    /// Drives the catalog shown to the user and `$name` / `/name` expansion.
    pub skills: Vec<Skill>,
    pub after_send: AfterSend,
    /// The configured provider id the model picker is for.
    pub provider_name: String,
    pub model_choices: Vec<ModelChoice>,
    pub switch_model: ModelSwitcher,
    pub workflow_events: mpsc::Receiver<workflow::Event>,
    /// Progress of chat-spawned subagents; absent without a working directory.
    pub subagent_events: Option<mpsc::Receiver<subagent::Event>>,
    pub verbose: bool,
    pub streams: Streams,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the interactive UI is not available in this build yet; use `neo run` for a headless prompt")]
    NotAvailable,
}

/// Run the UI until the user quits.
pub async fn run(_ctx: &Ctx, _options: Options) -> Result<(), Error> {
    Err(Error::NotAvailable)
}
