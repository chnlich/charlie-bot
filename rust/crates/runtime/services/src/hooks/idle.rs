//! The trigger service schedules the check. The web turn owner decides if it should wake.
use super::{ArmIdleFn, HookError, IdleDueFn, RuntimeHooks};

impl RuntimeHooks {
  pub fn register_arm_idle(&mut self, arm: ArmIdleFn) -> Result<(), HookError> {
    self.arm_idle.insert_single("arm_idle", arm)
  }

  pub fn arm_idle(&self) -> anyhow::Result<&ArmIdleFn> {
    self.arm_idle.values().next().ok_or_else(|| anyhow::anyhow!("missing idle check scheduler"))
  }

  pub fn register_idle_due(&mut self, due: IdleDueFn) -> Result<(), HookError> {
    self.idle_due.insert_single("idle_due", due)
  }

  pub fn idle_due(&self) -> anyhow::Result<IdleDueFn> {
    self
      .idle_due
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("missing idle check predicate"))
  }
}
