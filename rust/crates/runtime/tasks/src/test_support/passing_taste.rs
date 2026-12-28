//! The taste hooks of the recovery stack: every text and page passes, so a status set stores its Goal without a gate.

use std::path::Path;
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
use charliebot_services::{HookError, RuntimeHooks};

struct PassingTasteHooks;

impl TasteHooks for PassingTasteHooks {
  fn check_citations(&self, _html: &str, _home: &Path) -> anyhow::Result<(bool, String)> {
    Ok((true, "no citations".to_owned()))
  }

  fn precedent_ids_in(&self, _text: &str) -> std::collections::BTreeSet<String> {
    unreachable!("the recovery stack judges no artifact page's precedent ids")
  }

  fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn check_shorthand_page(&self, _page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn library_ids_in(
    &self,
    _texts: &[&str],
    _home: &Path,
  ) -> anyhow::Result<std::collections::BTreeSet<String>> {
    Ok(std::collections::BTreeSet::new())
  }

  fn spawn_taste_check(
    &self,
    _source: &dyn PageForksSource,
    _repo_root: &RepoRoot,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<String> {
    anyhow::bail!("the recovery stack starts no taste check")
  }

  fn check_delivery_page(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&charliebot_store::Store>,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn check_unread_page(
    &self,
    _store: Option<&charliebot_store::Store>,
    _home: &Path,
    _session_id: Option<&str>,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    unreachable!("this stub serves no thread reply")
  }

  fn check_delivery_text(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&charliebot_store::Store>,
    _home: &Path,
    _session_id: &str,
    _text: &str,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }
}

/// Registers the pass-through taste hooks as the package `tests.taste`.
pub(crate) fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_taste_hooks(Arc::new(PassingTasteHooks))
}
