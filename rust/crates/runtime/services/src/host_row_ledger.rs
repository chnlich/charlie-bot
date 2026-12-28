//! The registry's host row readers and login waits reader: each one registration and its reader. The ledger fields live on
//! `RuntimeHooks`; these accessors stay out of the registry key file.

use crate::hooks::{HookError, HostRowReaders, LoginWaitsFn, RuntimeHooks};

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

  /// The registration of the reader of the watched login rows.
  pub fn login_waits(&mut self, read: LoginWaitsFn) -> Result<(), HookError> {
    self.login_waits.insert_single("login_waits", read)
  }

  /// The registered login waits reader; a server with none fails rather than leaving a login wait untold.
  pub fn login_waits_reader(&self) -> anyhow::Result<LoginWaitsFn> {
    self
      .login_waits
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("no package registers the login waits reader"))
  }
}
