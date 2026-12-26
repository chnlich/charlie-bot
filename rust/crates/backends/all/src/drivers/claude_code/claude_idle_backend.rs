//! The backend check of an idle compaction: whether the session still runs the backend its round armed it for.

use charliebot_agents::model_pool;
use charliebot_core::config::CharlieBotConfig;
use charliebot_store::metadata::SessionMetadata;

/// Whether the session still runs what its round armed idle compaction for.
///
/// `armed_backend` is the session's backend id when the round started, and `armed_option_id` is the member the round
/// ran on. A session whose backend id now differs from `armed_backend` switched backends after the round started, and
/// that is a change even when the switch left a `pool_member` that a new pool also lists. A session that still names
/// `armed_backend` is unchanged when its current member is `armed_option_id`. The current member comes from the
/// resolver, which refuses a pool whose recorded member the config no longer lists, or a pool with no recorded member.
pub fn backend_unchanged(
  cfg: &CharlieBotConfig,
  metadata: &SessionMetadata,
  armed_backend: &str,
  armed_option_id: &str,
) -> anyhow::Result<bool> {
  if metadata.backend != armed_backend {
    return Ok(false);
  }
  let current = model_pool::current_member_id(cfg, metadata)?;
  Ok(current == armed_option_id)
}

#[cfg(test)]
mod tests {
  use charliebot_agents::model_pool::POOL_MEMBER_FIELD;
  use charliebot_core::config::{
    BackendOption, CharlieBotConfig, PoolConfig, PoolMember, PoolRule,
  };
  use charliebot_core::test_support::synthetic_config;
  use charliebot_store::metadata::{SessionMetadata, TaskProfile};
  use serde_json::json;
  use serde_yaml::Mapping;

  use super::backend_unchanged;

  const FIXED: &str = "claude-fixed-1";
  const OTHER_BACKEND: &str = "codex-fixed";
  const OPUS_MEMBER: &str = "claude-opus-ext-4";
  const OPUS_MEMBER_TWO: &str = "claude-opus-ext-5";
  const FABLE_MEMBER: &str = "claude-fable-ext-1";
  const OPUS_POOL: &str = "claude-opus";
  const FABLE_POOL: &str = "claude-fable-5-2";
  const MIXED_POOL: &str = "human-communication";

  fn option(id: &str, backend_type: &str) -> BackendOption {
    BackendOption {
      id: id.to_string(),
      label: id.to_string(),
      model: "synthetic-model".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: backend_type.to_string(),
      type_fields: Mapping::new(),
      visible: true,
    }
  }

  fn pool(id: &str, members: &[&str]) -> PoolConfig {
    PoolConfig {
      fallback: Vec::new(),
      id: id.to_string(),
      label: id.to_string(),
      rule: PoolRule::Rotate,
      members: members.iter().map(|member| PoolMember { backend: member.to_string() }).collect(),
      visible: true,
    }
  }

  /// Options for a fixed Claude option, a non-Claude option, and three members; pools that overlap on one member.
  fn config() -> CharlieBotConfig {
    let mut cfg = synthetic_config("/synthetic/home");
    cfg.backends.options = vec![
      option(FIXED, "cc-claude"),
      option(OTHER_BACKEND, "codex"),
      option(OPUS_MEMBER, "cc-claude"),
      option(OPUS_MEMBER_TWO, "cc-claude"),
      option(FABLE_MEMBER, "cc-claude"),
    ];
    cfg.backends.pools = vec![
      pool(OPUS_POOL, &[OPUS_MEMBER, OPUS_MEMBER_TWO]),
      pool(FABLE_POOL, &[FABLE_MEMBER]),
      pool(MIXED_POOL, &[OPUS_MEMBER, OTHER_BACKEND]),
    ];
    cfg
  }

  /// A session on `backend`, recording `pool_member` when it is given, as a pool session does.
  fn session(backend: &str, pool_member: Option<&str>) -> SessionMetadata {
    let mut metadata =
      SessionMetadata::new("synthetic-session", "Synthetic session", TaskProfile::Manager);
    metadata.backend = backend.to_string();
    if let Some(member) = pool_member {
      metadata.set_extra(POOL_MEMBER_FIELD, json!(member));
    }
    metadata
  }

  #[test]
  fn a_fixed_option_is_unchanged_with_or_without_a_stale_member() {
    let cfg = config();
    assert!(backend_unchanged(&cfg, &session(FIXED, None), FIXED, FIXED).unwrap());
    assert!(backend_unchanged(&cfg, &session(FIXED, Some(OPUS_MEMBER)), FIXED, FIXED).unwrap());
  }

  #[test]
  fn a_pure_login_pool_is_unchanged_on_its_recorded_member() {
    let cfg = config();
    assert!(
      backend_unchanged(&cfg, &session(OPUS_POOL, Some(OPUS_MEMBER)), OPUS_POOL, OPUS_MEMBER)
        .unwrap()
    );
    assert!(
      backend_unchanged(&cfg, &session(FABLE_POOL, Some(FABLE_MEMBER)), FABLE_POOL, FABLE_MEMBER)
        .unwrap()
    );
  }

  #[test]
  fn a_mixed_pool_is_unchanged_on_its_recorded_member() {
    let cfg = config();
    assert!(
      backend_unchanged(&cfg, &session(MIXED_POOL, Some(OPUS_MEMBER)), MIXED_POOL, OPUS_MEMBER)
        .unwrap()
    );
  }

  #[test]
  fn a_switch_to_a_disjoint_pool_is_a_change_even_with_a_stale_member() {
    let cfg = config();
    let switched = session(FABLE_POOL, Some(OPUS_MEMBER));
    assert!(!backend_unchanged(&cfg, &switched, OPUS_POOL, OPUS_MEMBER).unwrap());
  }

  #[test]
  fn a_switch_to_an_overlapping_pool_is_a_change_even_with_the_shared_member() {
    let cfg = config();
    let switched = session(MIXED_POOL, Some(OPUS_MEMBER));
    assert!(!backend_unchanged(&cfg, &switched, OPUS_POOL, OPUS_MEMBER).unwrap());
  }

  #[test]
  fn a_switch_between_a_pool_and_a_fixed_option_is_a_change() {
    let cfg = config();
    assert!(
      !backend_unchanged(&cfg, &session(OTHER_BACKEND, None), OPUS_POOL, OPUS_MEMBER).unwrap()
    );
    assert!(
      !backend_unchanged(&cfg, &session(OPUS_POOL, Some(OPUS_MEMBER)), FIXED, FIXED).unwrap()
    );
  }

  #[test]
  fn a_member_change_inside_the_same_pool_is_a_change() {
    let cfg = config();
    assert!(
      !backend_unchanged(&cfg, &session(OPUS_POOL, Some(OPUS_MEMBER_TWO)), OPUS_POOL, OPUS_MEMBER)
        .unwrap()
    );
  }

  #[test]
  fn a_missing_member_or_a_member_the_config_removed_is_an_error() {
    let mut cfg = config();
    assert!(backend_unchanged(&cfg, &session(OPUS_POOL, None), OPUS_POOL, OPUS_MEMBER).is_err());

    cfg.backends.pools = vec![pool(OPUS_POOL, &[OPUS_MEMBER_TWO])];
    assert!(
      backend_unchanged(&cfg, &session(OPUS_POOL, Some(OPUS_MEMBER)), OPUS_POOL, OPUS_MEMBER)
        .is_err()
    );
  }
}
