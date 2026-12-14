//! The context window a session's usage reads from its backend option, and the option it reads it from.
//!
//! A backend whose runs report no per-request usage leaves the fold no reading. Such a session still reads the window
//! its option declares in config, so the page can show how large the context is even when the tokens are unknown. A
//! pool session reads the window of the member its latest run launched on.

use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::RuntimeHooks;
use charliebot_services::backend::ContextLimits;
use charliebot_services::usage::CLAUDE_READING_KIND;
use charliebot_store::Store;
use charliebot_store::StoreResult;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::RunKind;

/// The window and the compaction line that the option's own type declares, for a session that no reading has reached.
/// The shared Claude limits name no window of the option, so they do not count here.
pub(crate) fn declared_window(
  registry: &RuntimeHooks,
  run_kind: RunKind,
  option: Option<&BackendOption>,
) -> (Option<i64>, Option<i64>) {
  match registry.backend_reading_limits_for(CLAUDE_READING_KIND, run_kind, option) {
    Some(limits) => {
      let declared = limits.declared_window.map(|value| value as i64);
      (declared, subtract_reserve(declared, limits))
    }
    None => (None, None),
  }
}

/// The compaction line of a window: the window less the registered reserve, or `None` when either is unknown.
pub(crate) fn subtract_reserve(full: Option<i64>, limits: ContextLimits) -> Option<i64> {
  let reserve = i64::try_from(limits.compact_reserve?).ok()?;
  Some(full? - reserve)
}

/// The backend option whose declared window a session's usage reads. A session whose backend is an option reads that
/// option. Any other backend id is a pool, and the pool's session reads the member its latest run launched on. A pool
/// session with no run has no member, so its window stays unknown.
pub(crate) fn usage_option(
  config: &CharlieBotConfig,
  store: &Store,
  meta: &SessionMetadata,
) -> StoreResult<Option<BackendOption>> {
  if let Some(option) = config.get_backend_option(&meta.backend) {
    return Ok(Some(option.clone()));
  }
  let latest_member =
    store.list_run_records_sync(&meta.id)?.into_iter().rev().find_map(|run| run.backend);
  Ok(latest_member.and_then(|member| config.get_backend_option(&member).cloned()))
}
