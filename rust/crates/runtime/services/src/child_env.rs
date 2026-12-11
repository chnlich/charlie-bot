//! The environment of an agent child process. It is a leaf type: the hooks re-export it, and the account contract names
//! it without importing the hooks.

use std::collections::BTreeMap;

/// The environment of an agent child process.
pub type Env = BTreeMap<String, String>;

/// The server environment after removing its virtualenv activation for agent children. The server builds it once at
/// boot and every agent spawn starts from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentBaseEnvironment {
  pub values: Env,
}
