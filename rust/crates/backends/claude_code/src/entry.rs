//! The cc-claude registrations: the backend type with its lifecycle and option schema, the account and config sections,
//! the session and thread metadata fields, the child environment, the reading limits and the Claude Code usage source.

use std::sync::Arc;

use charliebot_core::backend_types;
use charliebot_registry::backend::{
  BackendLifecycle, BackendTraits, BackendTypeRegistration, CLAUDE_ACCOUNT_FIELD, CLAUDE_SESSION_ID_FIELD, ResumeStyle,
};
use charliebot_registry::usage::{CLAUDE_READING_KIND, NativeCacheRead, UsageSource};
use charliebot_registry::{Registry, RegistryError, registration_step};
use serde_json::{Map, Value};

use crate::account_provider;
use crate::claude_lifecycle::ClaudeCodeLifecycle;
use crate::factory::ClaudeCodeFactory;
use crate::options::option_model;
use crate::usage_logs::ClaudeLogs;
use crate::usage_quota::QuotaHttp;
use crate::{
  ClaudeHost, USAGE_SOURCE, claude_accounts, claude_child_env, claude_config, claude_reading_limits, options,
  turn_contribution,
};

/// The package label the composition list registers this backend's package under.
pub const PACKAGE: &str = "backends.claude_code";

/// Register cc-claude, its Claude Code usage source, config section, metadata fields, child environment edit, and
/// reading limits.
pub fn register(registry: &mut Registry) -> Result<(), RegistryError> {
  let host = registration_step(PACKAGE, ClaudeHost::from_process())?;
  let http = registration_step(PACKAGE, QuotaHttp::from_process())?;
  register_with_host(registry, host, http)
}

/// The registration `register` performs, with the host and HTTP client supplied by the caller.
pub fn register_with_host(registry: &mut Registry, host: ClaudeHost, http: QuotaHttp) -> Result<(), RegistryError> {
  register_with_state(registry, host, http, Arc::new(claude_accounts::ClaudeAccountState::new()))
}

/// The registration `register_with_host` performs over the caller's observation state. The lifecycle, the quota accounts
/// and the log source share that state: the pool's readings and the panel's readings are the same observations.
pub fn register_with_state(
  registry: &mut Registry,
  host: ClaudeHost,
  http: QuotaHttp,
  state: Arc<claude_accounts::ClaudeAccountState>,
) -> Result<(), RegistryError> {
  registry.backend_type(BackendTypeRegistration {
    type_name: backend_types::CC_CLAUDE,
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: true,
      preassigned_session_id: true,
      family_prefix: None,
      manual_compact: true,
      compact_hint: None,
      resume_reloads_instructions: true,
    },
    option_model,
    factory: Arc::new(ClaudeCodeFactory),
    lifecycle: Some(Arc::new(ClaudeCodeLifecycle::with_state(Arc::clone(&state))) as Arc<dyn BackendLifecycle>),
    translate_fallback: true,
  })?;
  registry.option_schema(backend_types::CC_CLAUDE, options::SCHEMA)?;
  registry
    .account_provider(backend_types::CC_CLAUDE, Arc::new(account_provider::ClaudeAccounts::new(Arc::clone(&state))))?;
  registry.config_check("check_option_accounts", account_provider::check_option_accounts)?;
  registry.config_section(charliebot_core::config::ConfigSection {
    key: "claude_code",
    legacy_keys: &[],
    parse: claude_config::parse_claude_code,
    dump: claude_config::dump_claude_code,
  })?;
  registry.metadata_slot_with_validator(
    charliebot_core::metadata_slot::MetadataSlot {
      owner: "claude_code",
      on: charliebot_core::metadata_slot::MetadataFile::Session,
      after: Some(charliebot_store::metadata::CC_SESSION_STARTED_AT),
      fields: vec![charliebot_core::metadata_slot::SlotField {
        name: CLAUDE_ACCOUNT_FIELD,
        default: serde_json::Value::Null,
      }],
    },
    validate_claude_session_fields,
  )?;
  registry.metadata_slot(charliebot_core::metadata_slot::MetadataSlot {
    owner: "claude_code",
    on: charliebot_core::metadata_slot::MetadataFile::Thread,
    after: Some(charliebot_store::metadata::EXIT_CODE_FIELD),
    fields: vec![charliebot_core::metadata_slot::SlotField {
      name: CLAUDE_SESSION_ID_FIELD,
      default: serde_json::Value::Null,
    }],
  })?;
  registry.child_env("claude_child_env", claude_child_env)?;
  registry.reading_limits(CLAUDE_READING_KIND, claude_reading_limits)?;
  registry.usage_source(UsageSource {
    name: USAGE_SOURCE,
    id_prefixes: &["claude-"],
    run_logs_only: false,
    native_input: charliebot_registry::usage::NativeInput::Inclusive,
    native_scope: charliebot_registry::usage::NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(ClaudeLogs::new(host, Arc::clone(&state), Arc::new(http)))),
  })?;
  registry.attribute_backend_type(backend_types::CC_CLAUDE, USAGE_SOURCE)?;
  registry.turn_contribution("claude_code", Arc::new(turn_contribution::ClaudeCodeTurnContribution))
}

fn validate_claude_session_fields(values: &mut Map<String, Value>) -> Option<String> {
  values
    .get(CLAUDE_ACCOUNT_FIELD)
    .is_some_and(|value| !value.is_null() && !value.is_string())
    .then(|| format!("{CLAUDE_ACCOUNT_FIELD} must be a string or null"))
}
