//! The registry's sudo request readers: the one registration and its reader. The ledger field lives on `RuntimeHooks`;
//! these accessors stay out of the registry key file.

use crate::hooks::{HookError, RuntimeHooks, SudoRequestReaders};

impl RuntimeHooks {
  /// The registration of the sudo request readers.
  pub fn sudo_requests(&mut self, readers: SudoRequestReaders) -> Result<(), HookError> {
    self.sudo_requests.insert_single("sudo_requests", readers)
  }

  /// The registered sudo request readers; a server with none fails rather than gating a login wait it cannot check.
  pub fn sudo_request_readers(&self) -> anyhow::Result<SudoRequestReaders> {
    self
      .sudo_requests
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the sudo request readers"))
  }
}
