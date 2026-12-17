//! The registry's host row readers: the one registration and its reader. The ledger field lives on `RuntimeHooks`; these
//! accessors stay out of the registry key file.

use crate::hooks::{HookError, HostRowReaders, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of the host row readers.
  pub fn host_rows(&mut self, readers: HostRowReaders) -> Result<(), HookError> {
    self.host_rows.insert_single("host_rows", readers)
  }

  /// The registered host row readers; a server with none fails rather than showing login waits it cannot check.
  pub fn host_row_readers(&self) -> anyhow::Result<HostRowReaders> {
    self
      .host_rows
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the host row readers"))
  }
}
