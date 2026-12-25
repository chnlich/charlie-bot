//! The cc-claude registrations: the backend type with its lifecycle and option schema, the account and config sections,
//! the session and thread metadata fields, the child environment, the reading limits and the Claude Code usage source.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_core::config::ConfigSection;
use charliebot_core::metadata_slot::{MetadataFile, MetadataSlot, SlotField};
use charliebot_services::backend::{
  BackendLifecycle, BackendTraits, CLAUDE_ACCOUNT_FIELD, CLAUDE_SESSION_ID_FIELD, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::usage::{
  CLAUDE_READING_KIND, NativeCacheRead, NativeInput, NativeScope, UsageSource,
};
use charliebot_services::{HookError, RuntimeHooks, registration_step};
use serde_json::{Map, Value};

use crate::drivers::claude_code::account_provider::{self, ClaudeAccounts};
use crate::drivers::claude_code::claude_accounts::ClaudeAccountState;
use crate::drivers::claude_code::claude_lifecycle::ClaudeCodeLifecycle;
use crate::drivers::claude_code::factory::ClaudeCodeFactory;
use crate::drivers::claude_code::options::option_model;
use crate::drivers::claude_code::turn_contribution::ClaudeCodeTurnContribution;
use crate::drivers::claude_code::usage_logs::ClaudeLogs;
use crate::drivers::claude_code::usage_quota::{QuotaAccounts, QuotaHttp};
use crate::drivers::claude_code::{
  ClaudeHost, USAGE_SOURCE, claude_child_env, claude_config, claude_option_reading_limits,
  claude_reading_limits, options,
};
use crate::shared::register::{TypeRegistration, Usage, default_traits, register_type};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.claude_code";

/// Register cc-claude, its Claude Code usage source, config section, metadata fields, child environment edit, and
/// reading limits.
pub fn register(registry: &mut RuntimeHooks) -> Result<Arc<ClaudeCodeLifecycle>, HookError> {
  let host = registration_step(ClaudeHost::from_process())?;
  let http = registration_step(QuotaHttp::from_process())?;
  register_with_host(registry, host, http)
}

/// The registration `register` performs, with the host and HTTP client supplied by the caller.
pub fn register_with_host(
  registry: &mut RuntimeHooks,
  host: ClaudeHost,
  http: QuotaHttp,
) -> Result<Arc<ClaudeCodeLifecycle>, HookError> {
  register_with_state(registry, host, http, Arc::new(ClaudeAccountState::new()))
}

/// The registration `register_with_host` performs over the caller's observation state. The lifecycle, the quota accounts
/// and the log source share that state: the pool's readings and the panel's readings are the same observations.
pub fn register_with_state(
  registry: &mut RuntimeHooks,
  host: ClaudeHost,
  http: QuotaHttp,
  state: Arc<ClaudeAccountState>,
) -> Result<Arc<ClaudeCodeLifecycle>, HookError> {
  let lifecycle = Arc::new(ClaudeCodeLifecycle::with_state(Arc::clone(&state)));
  let quota = Arc::new(QuotaAccounts::new(Arc::clone(&state), Arc::new(http)));
  let accounts =
    ClaudeAccounts::new(Arc::clone(&state)).with_usage_reads(host.clone(), Arc::clone(&quota));
  register_type(
    registry,
    TypeRegistration {
      type_name: backend_types::CC_CLAUDE,
      traits: BackendTraits {
        review_image_reads: ReviewImageReads::ReadTool { per_option: false },
        restart_reattach: true,
        preassigned_session_id: true,
        manual_compact: true,
        ..default_traits(ResumeStyle::CliFlag)
      },
      option_model,
      schema: options::SCHEMA,
      factory: Arc::new(ClaudeCodeFactory),
      lifecycle: Some(Arc::clone(&lifecycle) as Arc<dyn BackendLifecycle>),
      translate_fallback: true,
      account_provider: Some(Arc::new(accounts)),
      usage_resolver: None,
      usage: Usage::Own(UsageSource {
        name: USAGE_SOURCE,
        id_prefixes: &["claude-"],
        ids_by_config: false,
        run_logs_only: false,
        native_input: NativeInput::Inclusive,
        native_scope: NativeScope::PerRun,
        native_cache_read: NativeCacheRead::CachedTokens,
        implementation: Some(Arc::new(ClaudeLogs::with_quota(host, quota))),
      }),
    },
  )?;
  registry.config_check("check_option_accounts", account_provider::check_option_accounts)?;
  registry.config_section(ConfigSection {
    key: "claude_code",
    legacy_keys: &[],
    parse: claude_config::parse_claude_code,
    dump: claude_config::dump_claude_code,
  })?;
  registry.metadata_slot_with_validator(
    MetadataSlot {
      owner: "claude_code",
      on: MetadataFile::Session,
      after: Some(charliebot_store::metadata::CC_SESSION_STARTED_AT),
      fields: vec![SlotField { name: CLAUDE_ACCOUNT_FIELD, default: Value::Null }],
    },
    validate_claude_session_fields,
  )?;
  registry.metadata_slot(MetadataSlot {
    owner: "claude_code",
    on: MetadataFile::Thread,
    after: Some(charliebot_store::metadata::EXIT_CODE_FIELD),
    fields: vec![SlotField { name: CLAUDE_SESSION_ID_FIELD, default: Value::Null }],
  })?;
  registry.child_env("claude_child_env", claude_child_env)?;
  registry.reading_limits(CLAUDE_READING_KIND, claude_reading_limits)?;
  registry.backend_reading_limits(
    backend_types::CC_CLAUDE,
    CLAUDE_READING_KIND,
    claude_option_reading_limits,
  )?;
  registry.turn_contribution("claude_code", Arc::new(ClaudeCodeTurnContribution))?;
  Ok(lifecycle)
}

fn validate_claude_session_fields(values: &mut Map<String, Value>) -> Option<String> {
  values
    .get(CLAUDE_ACCOUNT_FIELD)
    .is_some_and(|value| !value.is_null() && !value.is_string())
    .then(|| format!("{CLAUDE_ACCOUNT_FIELD} must be a string or null"))
}
