//! The hand-off of a manager turn that ended on a quota error while it held scheduled-trigger inputs.
//!
//! `runtime.tasks` reports the turn; the owner of those inputs (`features/cron`) decides whether they run again.

use charliebot_store::ChatEvent;
use charliebot_store::metadata::UtcDateTime;
use futures_util::future::BoxFuture;

use crate::context::FeatureContext;

/// A manager turn that ended on a quota error with scheduled-trigger inputs among the inputs it claimed.
pub struct LostTurn {
  pub session_id: String,
  pub run_id: String,
  /// The scheduled-trigger inputs the turn claimed, as the session persisted them.
  pub triggers: Vec<ChatEvent>,
  /// The earliest recovery the turn's failure names: a cooling end or a usage reset of a member of the session's
  /// backend. `None` when the failure names no time.
  pub resets_at: Option<UtcDateTime>,
  /// The failure's text, as the session shows it.
  pub reason: String,
}

/// The owner's reaction to a lost turn. The one owner registers it: `features/cron`.
pub type LostTriggerFn = for<'a> fn(&'a FeatureContext, LostTurn) -> BoxFuture<'a, anyhow::Result<()>>;
