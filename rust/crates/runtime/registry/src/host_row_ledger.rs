//! The registry's host row readers: the one registration and its reader. The ledger field lives on `Registry`; these
//! accessors stay out of the registry key file.

use crate::registry::{HostRowReaders, Registry, RegistryError};

impl Registry {
  /// The registration of the host row readers.
  pub fn host_rows(&mut self, readers: HostRowReaders) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.host_rows.insert_single(package, "host_rows", readers)
  }

  /// The registered host row readers; a server with none fails rather than showing login waits it cannot check.
  pub fn host_row_readers(&self) -> anyhow::Result<HostRowReaders> {
    self.host_rows.values().next().copied().ok_or_else(|| anyhow::anyhow!("no package registers the host row readers"))
  }
}
