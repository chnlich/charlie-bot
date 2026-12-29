//! One run's parts, shared by the handler's modules: the session it writes to, the clock, and the pipeline that reads
//! Slack. The draft operations are reached through the registry, not carried here.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use charliebot_services::FeatureContext;
use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::super::author::Authors;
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
  /// The bot's own user id, taken at the first trigger that can be its post; a failed read is kept, so a run asks
  /// Slack at most once (`bot::user_id`).
  pub(super) bot_user: OnceCell<Result<String, String>>,
  /// The user objects of the triggers' authors, each read at most once (`Authors::user_object`).
  pub(super) authors: Authors,
  /// The channels of the automatic replies this run posted (`posts::note_posted`).
  pub(super) posted: Mutex<Vec<String>>,
  /// The links of the interim sentences this run posted (`posts::note_interim`).
  pub(super) interims: Mutex<HashSet<String>>,
  /// The search's trigger messages.
  pub(super) triggers: &'a [Value],
  /// The messages, each by channel and time, that the run has dealt with: a later trigger among them is left alone.
  pub(super) handled: Mutex<HashSet<(String, SlackTs)>>,
}

impl Run<'_> {
  pub(super) fn is_handled(&self, channel: &str, ts: SlackTs) -> bool {
    let handled = self.handled.lock().expect("the handled set is not poisoned");
    handled.contains(&(channel.to_string(), ts))
  }

  pub(super) fn mark_handled(&self, channel: &str, times: impl IntoIterator<Item = SlackTs>) {
    let mut handled = self.handled.lock().expect("the handled set is not poisoned");
    handled.extend(times.into_iter().map(|ts| (channel.to_string(), ts)));
  }

  /// A burst's age at the present, for a send's window: the run's clock plus the real time the run has taken since it
  /// took that clock. The clock alone would let a slow decision send after the window has closed.
  pub(super) fn age_now(&self, last: SlackTs) -> Result<i64> {
    Ok(self.now.secs_since(last) + i64::try_from(self.started.elapsed().as_secs())?)
  }
}
