//! The usage read of one pool login outside the panel's round, for a turn start that would leave the login.

use super::*;

impl QuotaAccounts {
  /// A read of pool login `label`'s usage now, or `None` when the panel has no account for the login.
  pub(crate) fn read_now(
    &self,
    host: &ClaudeHost,
    cfg: &CharlieBotConfig,
    label: &str,
  ) -> Option<BoxFuture<'static, anyhow::Result<()>>> {
    let entry = cfg.accounts.claude.iter().find(|account| account.label == label)?;
    let dir =
      abspath(&host.expand(&entry.config_dir)).and_then(|dir| self.derive(host, cfg).map(|_| dir));
    let account = dir.map(|dir| {
      self
        .by_dir
        .lock()
        .expect("the Claude quota accounts are not poisoned")
        .get(&dir)
        .map(Arc::clone)
    });
    let label = label.to_string();
    Some(Box::pin(async move {
      let account = account?.with_context(|| format!("login {label:?} has no usage account"))?;
      account.0.read_on_demand(&label).await
    }))
  }
}

impl ClaudeQuotaAccount {
  /// One usage request outside the panel's round, stored for pool login `label`. It renews no token and writes no
  /// panel error: the panel's next round does both.
  async fn read_on_demand(&self, label: &str) -> anyhow::Result<()> {
    if self.in_backoff() {
      bail!("the usage requests of the login are backing off");
    }
    let Some(credentials) = read_credentials(&self.state.quota, &self.credentials_path)? else {
      bail!("credentials not found");
    };
    let (response, _) = self.get_usage(&credentials.access_token).await?;
    if response.status() == StatusCode::TOO_MANY_REQUESTS || response.status().is_server_error() {
      let header = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
      self.arm_backoff(retry_after(header, OffsetDateTime::now_utc()));
    }
    let raw: Value =
      raise_for_status(response)?.json().await.context("the usage response is not JSON")?;
    let usage = transform_response(&raw, label, &self.state.quota)?;
    claude_accounts::observe_usage_panel(&self.state, label, &Value::Object(usage));
    Ok(())
  }
}
