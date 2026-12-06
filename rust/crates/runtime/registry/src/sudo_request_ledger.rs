//! The registry's sudo request readers: the one registration and its reader. The ledger field lives on `Registry`;
//! these accessors stay out of the registry key file.

use crate::registry::{Registry, RegistryError, SudoRequestReaders};

impl Registry {
  /// The registration of the sudo request readers.
  pub fn sudo_requests(&mut self, readers: SudoRequestReaders) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.sudo_requests.insert_single(package, "sudo_requests", readers)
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
