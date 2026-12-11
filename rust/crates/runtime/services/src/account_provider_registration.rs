//! The registration of a backend type's account provider, and its lookup by backend type.

use std::sync::Arc;

use crate::account_usage::AccountProvider;
use crate::hooks::{HookError, RuntimeHooks};

impl RuntimeHooks {
  /// The registration of a backend type's account provider (`register_account_provider`). A type registers one.
  pub fn account_provider(
    &mut self,
    backend_type: &'static str,
    provider: Arc<dyn AccountProvider>,
  ) -> Result<(), HookError> {
    self.account_providers.insert(backend_type, provider)
  }

  /// The account provider of a backend type, or `None` when the type registered none.
  pub fn account_provider_for(&self, backend_type: &str) -> Option<Arc<dyn AccountProvider>> {
    self.account_providers.get(backend_type).cloned()
  }
}
