//! A run's first stdin payload: staged, written from the thread that its spawn starts, and settled after the spawn.
//!
//! `start` runs inside the spawn's claim, on the blocking thread that created the child. The payload is on its way
//! before the spawn returns, so a stalled async runtime cannot hold it past the CLI's stdin wait.

use std::io;
use std::sync::Arc;

use anyhow::Context;
use charliebot_services::backend::ExitedProbe;
use charliebot_services::midturn_delivery::{DeliveryState, StagedPrompt};

use super::prompt_write::{self, PromptWrite};
use super::spawn::AgentChild;
use crate::stdin_write_error::io_error;

/// The first payload of a run and, for a mid-turn run, the live-input state its write is recorded in.
pub struct InitialStdin {
  midturn: Option<Arc<DeliveryState>>,
  prompt: String,
}

/// A payload whose write has started.
pub struct InitialWrite {
  write: PromptWrite,
  midturn: Option<(Arc<DeliveryState>, StagedPrompt)>,
}

impl InitialStdin {
  pub fn new(midturn: Option<Arc<DeliveryState>>, prompt: String) -> Self {
    Self { midturn, prompt }
  }

  /// Takes the child's stdin and starts the write, staging the prompt first for a mid-turn run.
  pub fn start(self, child: &mut AgentChild) -> io::Result<InitialWrite> {
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("agent stdin was not piped"))?;
    let keep_open = self.midturn.is_some();
    let staged = match &self.midturn {
      Some(state) => Some(state.stage_prompt(&self.prompt).map_err(io::Error::other)?),
      None => None,
    };
    let payload = match &staged {
      Some(staged) => staged.line().to_vec(),
      None => self.prompt.into_bytes(),
    };
    let write = match prompt_write::start(stdin, payload, keep_open) {
      Ok(write) => write,
      Err(error) => {
        return Err(match (self.midturn, staged) {
          (Some(state), Some(staged)) => state.abandon_prompt(staged, error),
          _ => error,
        });
      }
    };
    Ok(InitialWrite { write, midturn: self.midturn.zip(staged) })
  }
}

impl InitialWrite {
  /// Waits for the write. A plain payload is complete once its thread has closed stdin. A mid-turn payload is committed
  /// to its run's live input, with `exited` as the child's exit probe.
  pub async fn settle(self, exited: ExitedProbe) -> io::Result<()> {
    let (writer, written) = self.write.finish().await;
    let Some((state, staged)) = self.midturn else {
      return written;
    };
    let writer = writer
      .context("the mid-turn prompt write returned no stdin writer")
      .map_err(io::Error::other)?;
    state.commit_prompt(Box::new(writer), exited, staged, written).await.map_err(io_error)
  }
}
