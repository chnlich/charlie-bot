//! The hold that an enabled scheduled task puts on the session it binds. The scheduler skips each fire whose bound
//! session is archived and wakes nobody, so only the user archives such a session.

use charliebot_services::hooks::{BoundTask, FeatureContext};
use charliebot_store::{StoreError, StoreResult};

/// The enabled tasks' bound sessions as one read of the cron files found them. The default holds no session.
#[derive(Default)]
pub(crate) struct CronBindings(Vec<BoundTask>);

impl CronBindings {
  /// Read the bindings. Call it outside the control lock.
  pub(crate) fn read(features: &FeatureContext) -> StoreResult<Self> {
    let Some(read) = features.hooks.bound_tasks_reader() else {
      return Ok(Self::default());
    };
    read(features).map(Self).map_err(|error| {
      StoreError::new(format!("cannot read the scheduled tasks' bound sessions: {error:#}"))
    })
  }

  /// One blocker for each enabled task that binds one of `sessions`.
  pub(crate) fn blockers(&self, sessions: &[String]) -> Vec<String> {
    self
      .0
      .iter()
      .filter(|bound| sessions.contains(&bound.session_id))
      .map(|bound| {
        format!(
          "session {} is bound by the enabled cron task '{}': keep the session open, because the task's next fire \
           needs it, or disable or delete the task first when its work is over",
          bound.session_id, bound.task
        )
      })
      .collect()
  }
}
