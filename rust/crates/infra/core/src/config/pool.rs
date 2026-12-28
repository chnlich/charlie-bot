use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use super::error::ConfigError;
use super::option::{BackendOption, SESSION_CALL_TARGET};

/// Selection rules for `backends.pools[]`: `priority`, `ordered` and `rotate`.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PoolRule {
  /// Rank logins across all members of the best subscription tier by weekly score.
  /// Healthy and near-full tiers precede pay-as-you-go in list order, then overflow comes last. A pool that writes no
  /// `rule` takes this one.
  #[default]
  Priority,
  /// Use priority tiers. Rank logins of the first member in the best tier by weekly score.
  Ordered,
  /// The first selectable member after the pool's rotation position, which then moves past the chosen member.
  Rotate,
}

impl PoolRule {
  /// The value the config writes for this rule.
  pub const fn key(self) -> &'static str {
    match self {
      PoolRule::Priority => "priority",
      PoolRule::Ordered => "ordered",
      PoolRule::Rotate => "rotate",
    }
  }
}

/// One member of a pool: the `backends.options` id it names. A pool's rule does not change the member's shape; its
/// billing is the option's ([`super::option::BackendOption::billing`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolMember {
  /// The `backends.options` id that this member runs. A session that ran through the pool shows this id as the member
  /// it ran on.
  pub backend: String,
}

/// One `backends.pools[]` entry: a named set of members and the rule that picks one of them for a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
  /// The name that a `backends.calls` target and a session's backend use for this pool. Options and pools share one id
  /// space.
  pub id: String,
  /// The name that the web pickers show for this pool.
  pub label: String,
  /// The selection rule for each call. See [`PoolRule`].
  pub rule: PoolRule,
  /// The members in config order. A rotate pool may name one option twice; the repeat takes a larger share of calls.
  pub members: Vec<PoolMember>,
  /// Options tried only when no primary member is selectable.
  pub fallback: Vec<PoolMember>,
  /// Whether the web pickers list the pool (`visible: true`, the default). See [`super::option::BackendOption::visible`].
  pub visible: bool,
}

impl PoolConfig {
  pub fn all_members(&self) -> impl Iterator<Item = &PoolMember> {
    self.members.iter().chain(&self.fallback)
  }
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

/// Check the written pools against the shared namespace of options, pools and `session`, validate each member against
/// its pool's rule, and return the pools with every member that names an expanded entry (`groups`) replaced by that
/// entry's options. Errors name the pool and the written member.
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
    let mut fallbacks = Vec::new();
    let indexed_members = pool.all_members().enumerate();
    for (member_index, member) in indexed_members {
      let fallback = member_index >= pool.members.len();
      let member_location = if fallback {
        format!("{location}.fallback[{}]", member_index - pool.members.len())
      } else {
        format!("{location}.members[{member_index}]")
      };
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
        let billed = match pool.rule {
          PoolRule::Rotate => false,
          PoolRule::Priority | PoolRule::Ordered => true,
        };
        let rule = pool.rule.key();
        if billed && option.billing.is_none() {
          return Err(ConfigError(format!(
            "{member_location}: backend '{backend}' has no billing; {rule} pool '{}' needs billing: subscription or \
             payg on its backends.options entry",
            pool.id
          )));
        }
        if !seen.insert(backend.as_str()) && (fallback || billed) {
          return Err(ConfigError(format!(
            "{member_location}: backend '{backend}' appears twice in {rule} pool '{}'",
            pool.id
          )));
        }
        let list = if fallback { &mut fallbacks } else { &mut members };
        list.push(PoolMember { backend: backend.clone() });
      }
    }
    expanded.push(PoolConfig { members, fallback: fallbacks, ..pool.clone() });
  }
  Ok(expanded)
}
