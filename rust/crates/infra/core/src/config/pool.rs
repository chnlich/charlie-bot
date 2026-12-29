use std::collections::{HashMap, HashSet};

use super::error::ConfigError;
use super::option::{BackendOption, SESSION_CALL_TARGET};

/// One member of a pool: the `backends.options` id it names. Its billing is the option's
/// ([`super::option::BackendOption::billing`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolMember {
  /// The `backends.options` id that this member runs. A session that ran through the pool shows this id as the member
  /// it ran on.
  pub backend: String,
}

/// One `backends.pools[]` entry: a named set of members, one of which each call takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
  /// The name that a `backends.calls` target and a session's backend use for this pool. Options and pools share one id
  /// space.
  pub id: String,
  /// The name that the web pickers show for this pool.
  pub label: String,
  /// The members in config order.
  pub members: Vec<PoolMember>,
  /// Whether the web pickers list the pool (`visible: true`, the default). See [`super::option::BackendOption::visible`].
  pub visible: bool,
}

/// Refuse a written option that takes `session` or repeats another's id.
pub(super) fn check_option_ids(
  config_path: &str,
  options: &[BackendOption],
) -> Result<(), ConfigError> {
  let mut names = HashSet::new();
  let indexed_options = options.iter().enumerate();
  for (index, option) in indexed_options {
    if option.id == SESSION_CALL_TARGET {
      return Err(ConfigError(format!(
        "{config_path}: backends.options[{index}] uses the reserved id '{SESSION_CALL_TARGET}'; it names the session \
         that starts a call, not a backend"
      )));
    }
    if !names.insert(option.id.as_str()) {
      return Err(ConfigError(format!(
        "{config_path}: backends.options[{index}] repeats id '{}'",
        option.id
      )));
    }
  }
  Ok(())
}

/// Check the written pools against the shared namespace of options, pools and `session`, validate
/// each member, and return the pools with every member that names an expanded entry (`groups`)
/// replaced by that entry's options. Errors name the pool and the written member.
pub(super) fn check_pools(
  config_path: &str,
  pools: &[PoolConfig],
  options: &[BackendOption],
  groups: &HashMap<String, Vec<String>>,
) -> Result<Vec<PoolConfig>, ConfigError> {
  let mut names: HashSet<&str> = options.iter().map(|option| option.id.as_str()).collect();
  let mut expanded = Vec::new();
  let indexed_pools = pools.iter().enumerate();
  for (index, pool) in indexed_pools {
    let location = format!("{config_path}: backends.pools[{index}]");
    if pool.id == SESSION_CALL_TARGET {
      return Err(ConfigError(format!(
        "{location}: id '{SESSION_CALL_TARGET}' is reserved for the session that starts a call"
      )));
    }
    if !names.insert(pool.id.as_str()) {
      let kind = if options.iter().any(|option| option.id == pool.id) {
        "a backends.options id"
      } else {
        "another pool id"
      };
      return Err(ConfigError(format!("{location}: id '{}' is already {kind}", pool.id)));
    }
    if pool.members.is_empty() {
      return Err(ConfigError(format!("{location}.members lists no member")));
    }
    let mut seen = HashSet::new();
    let mut members = Vec::new();
    let indexed_members = pool.members.iter().enumerate();
    for (member_index, member) in indexed_members {
      let member_location = format!("{location}.members[{member_index}]");
      if pools.iter().any(|other| other.id == member.backend) {
        return Err(ConfigError(format!(
          "{member_location}: '{}' is a pool; a pool member must be a backends.options id",
          member.backend
        )));
      }
      let ids =
        groups.get(&member.backend).map_or(std::slice::from_ref(&member.backend), Vec::as_slice);
      for backend in ids {
        let Some(option) = options.iter().find(|option| &option.id == backend) else {
          return Err(ConfigError(format!(
            "{member_location}: backend '{backend}' is not a backends.options id"
          )));
        };
        if option.billing.is_none() {
          return Err(ConfigError(format!(
            "{member_location}: backend '{backend}' has no billing; pool '{}' needs billing: subscription or payg on \
             its backends.options entry",
            pool.id
          )));
        }
        if !seen.insert(backend.as_str()) {
          return Err(ConfigError(format!(
            "{member_location}: backend '{backend}' appears twice in pool '{}'",
            pool.id
          )));
        }
        members.push(PoolMember { backend: backend.clone() });
      }
    }
    expanded.push(PoolConfig { members, ..pool.clone() });
  }
  Ok(expanded)
}
