//! The registration of a backend type's account provider, and its lookup by backend type.

use std::sync::Arc;

use crate::account_usage::AccountProvider;
use crate::registry::{Registry, RegistryError};

impl Registry {
  /// The registration of a backend type's account provider (`register_account_provider`). A type registers one.
  pub fn account_provider(
    &mut self,
    backend_type: &'static str,
    provider: Arc<dyn AccountProvider>,
  ) -> Result<(), RegistryError> {
    let package = self.owner()?;
    self.account_providers.insert(package, backend_type, provider)
  }

  /// The account provider of a backend type, or `None` when the type registered none.
  pub fn account_provider_for(&self, backend_type: &str) -> Option<Arc<dyn AccountProvider>> {
    self.account_providers.get(backend_type).cloned()
  }
}
