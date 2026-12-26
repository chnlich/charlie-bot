use serde::Deserialize;

/// Selection rules for `backends.pools[]`: `priority`, `ordered` and `rotate`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PoolRule {
  /// Rank logins across all members of the best subscription tier by weekly score.
  /// Healthy and near-full tiers precede pay-as-you-go in list order, then overflow comes last.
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
/// billing is the option's ([`super::BackendOption::billing`]).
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
  /// Whether the web pickers list the pool (`visible: true`, the default). See [`super::BackendOption::visible`].
  pub visible: bool,
}

impl PoolConfig {
  pub fn all_members(&self) -> impl Iterator<Item = &PoolMember> {
    self.members.iter().chain(&self.fallback)
  }
}
