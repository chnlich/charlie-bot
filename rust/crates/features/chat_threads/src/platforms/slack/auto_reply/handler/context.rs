//! One run's parts, shared by the handler's modules: the session it writes to, the clock, and the pipeline that reads
//! Slack. The draft operations are reached through the registry, not carried here.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use charliebot_services::FeatureContext;
use serde_json::Value;
use tokio::sync::OnceCell;

use super::super::pipeline::Pipeline;
use super::super::ts::SlackTs;

pub(super) struct Run<'a> {
  pub(super) features: &'a Arc<FeatureContext>,
  pub(super) session: &'a str,
  pub(super) now: SlackTs,
  /// The real time at which `now` was taken.
  pub(super) started: Instant,
  pub(super) pipeline: &'a Pipeline<'a>,
  /// The operator's posts that the run searched, taken at its first need (`posts::operator_posts`).
  pub(super) searched: OnceCell<Vec<Value>>,
  /// The channels of the automatic replies this run posted (`posts::note_posted`).
  pub(super) posted: Mutex<Vec<String>>,
}

impl Run<'_> {
  /// A burst's age at the present, for a send's window: the run's clock plus the real time the run has taken since it
  /// took that clock. The clock alone would let a slow decision send after the window has closed.
  pub(super) fn age_now(&self, last: SlackTs) -> Result<i64> {
    Ok(self.now.secs_since(last) + i64::try_from(self.started.elapsed().as_secs())?)
  }
}
