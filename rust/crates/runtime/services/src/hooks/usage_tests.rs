use crate::usage::{QuotaAccount, UsageSource};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use serde_yaml::Mapping;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::RuntimeHooks;
use crate::usage::{NativeCacheRead, NativeInput, NativeScope, UsageOps, UsageSourceImpl};

struct QuotaSource {
  error: Option<&'static str>,
  calls: Arc<AtomicUsize>,
}

impl UsageSourceImpl for QuotaSource {
  fn ops(&self) -> UsageOps {
    UsageOps { quota_accounts: true, ..UsageOps::default() }
  }

  fn quota_accounts(&self, _cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    self.calls.fetch_add(1, Ordering::SeqCst);
    if let Some(error) = self.error {
      anyhow::bail!("{error}");
    }
    Ok(Vec::new())
  }
}

fn source(name: &'static str, error: Option<&'static str>, calls: Arc<AtomicUsize>) -> UsageSource {
  UsageSource {
    name,
    id_prefixes: &[],
    ids_by_config: false,
    run_logs_only: false,
    native_input: NativeInput::Inclusive,
    native_scope: NativeScope::PerRun,
    native_cache_read: NativeCacheRead::CachedTokens,
    implementation: Some(Arc::new(QuotaSource { error, calls })),
  }
}

/// A configured option of `backend_type`. The gate reads only its type, so the other fields stay empty.
fn option_of_type(backend_type: &str) -> BackendOption {
  BackendOption {
    id: backend_type.to_string(),
    label: backend_type.to_string(),
    model: String::new(),
    prompt_overlay: None,
    billing: None,
    backend_type: backend_type.to_string(),
    type_fields: Mapping::new(),
    visible: true,
    manager_turns_only: false,
  }
}

#[test]
fn quota_accounts_returns_the_first_source_error() {
  let first_calls = Arc::new(AtomicUsize::new(0));
  let second_calls = Arc::new(AtomicUsize::new(0));
  let mut registry = RuntimeHooks::new();
  registry
    .usage_sources
    .insert("first", source("first", Some("first source failed"), first_calls.clone()))
    .unwrap();
  registry.usage_sources.insert("second", source("second", None, second_calls.clone())).unwrap();
  registry.usage_attributions.insert("first-type", "first").unwrap();
  registry.usage_attributions.insert("second-type", "second").unwrap();
  let home = tempfile::tempdir().unwrap();
  let mut cfg = registry.load_config(home.path()).unwrap();
  cfg.backends.options = vec![option_of_type("first-type"), option_of_type("second-type")];

  let error = registry.quota_accounts(&cfg).err().unwrap();

  assert_eq!(error.to_string(), "first source failed");
  assert_eq!(first_calls.load(Ordering::SeqCst), 1);
  assert_eq!(second_calls.load(Ordering::SeqCst), 0);
}
