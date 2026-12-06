//! The must-be-scheduled declaration: a scheduled handler whose package requires a cron task that names it. The cron
//! config check reads these declarations, and each one names a handler that a package registered as a scheduled handler.

use crate::registry::{Registry, RegistryError};

impl Registry {
  /// The declaration that a scheduled handler must have a cron task naming it: the cron config check fails without
  /// one. The handler must already be registered under `name`, so the declaration cannot name a handler that is absent.
  pub fn must_be_scheduled(&mut self, name: &'static str) -> Result<(), RegistryError> {
    let package = self.owner()?;
    if self.scheduled_handlers.get(name).is_none() {
      return Err(RegistryError {
        package,
        message: format!("must-be-scheduled handler {name:?} has no scheduled_handler registration"),
      });
    }
    self.must_scheduled_handlers.insert(package, name, ())
  }

  /// The names of the scheduled handlers that a package declared must be scheduled, in registration order.
  pub fn must_scheduled_handler_names(&self) -> impl Iterator<Item = &'static str> + '_ {
    self.must_scheduled_handlers.pairs().map(|(name, _)| name)
  }
}
