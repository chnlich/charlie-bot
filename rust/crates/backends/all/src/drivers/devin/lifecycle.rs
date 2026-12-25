//! The devin lifecycle: a gated run takes live input, and a resumed conversation continues from its row in the login's
//! session store, so the conversation is held on this host while that row exists.

use std::path::PathBuf;

use charliebot_agents::foreground::devin_config::devin_session_database;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{BackendLifecycle, Launch, LaunchContext, LaunchRefused};
use charliebot_store::devin_store;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::drivers::devin::options;
use crate::shared::gated_run_lifecycle::GatedRunLifecycle;

static GATED: GatedRunLifecycle = GatedRunLifecycle;

pub struct DevinLifecycle;

impl BackendLifecycle for DevinLifecycle {
  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    GATED.place(ctx)
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    GATED.midturn_launch_kwargs(meta, run_kind, run_id)
  }

  fn holds_native_conversation(
    &self,
    _cfg: &CharlieBotConfig,
    option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    let database = match options::data_home(option)? {
      Some(data_home) => devin_store::database_in(&data_home),
      None => devin_session_database()?,
    };
    let cli_dir: PathBuf = database.parent().map(PathBuf::from).unwrap_or_default();
    devin_store::holds(&cli_dir, native_id)
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use charliebot_core::config::PoolBilling;
  use charliebot_services::RuntimeHooks;
  use rusqlite::Connection;

  use super::*;
  use crate::shared::test_support::backend_option;

  #[test]
  fn a_conversation_is_held_while_the_login_store_has_its_row() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.yaml"), "backends:\n  options: []\n").unwrap();
    let cfg = RuntimeHooks::new().load_config(home.path()).unwrap();
    let mut option = backend_option("dv", "devin", "swe-test", Some(PoolBilling::Subscription));
    option.type_fields =
      serde_yaml::from_str(&format!("data_home: {}\n", home.path().display())).unwrap();
    let held = |id: &str| DevinLifecycle.holds_native_conversation(&cfg, &option, id).unwrap();

    assert!(!held("quiet-fox"), "a missing store holds no conversation");

    let database = devin_store::database_in(home.path());
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    Connection::open(&database)
      .unwrap()
      .execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, last_activity_at INTEGER);
         INSERT INTO sessions VALUES ('quiet-fox', 1);",
      )
      .unwrap();
    assert!(held("quiet-fox"));
    assert!(!held("quiet-fo"), "an id is matched whole");
  }
}
