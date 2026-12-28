//! The taste package's registration: its turn contribution and the hooks that the artifacts and web reply features call
//! through the registry.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use charliebot_core::RepoRoot;
use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_store::Store;

use crate::turn_contribution::TasteTurn;
use crate::{check_dispatch, citation_check, delivery_gate, gloss_check, page_rounds};

/// The taste package's registration: its turn contribution, then its hooks.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.turn_contribution("taste", Arc::new(TasteTurn))?;
  registry.register_taste_hooks(Arc::new(TasteGate))
}

/// The hooks that the registry hands the other features: the citation check, the taste-match dispatch and the gate.
struct TasteGate;

impl TasteHooks for TasteGate {
  fn check_citations(&self, html: &str, home: &Path) -> anyhow::Result<(bool, String)> {
    citation_check::verdict(html, home)
  }

  fn precedent_ids_in(&self, text: &str) -> BTreeSet<String> {
    citation_check::named_ids(text)
  }

  fn check_shorthand_texts(&self, texts: &[&str], home: &Path) -> anyhow::Result<Vec<String>> {
    gloss_check::findings_of_texts(texts, home)
  }

  fn check_shorthand_page(&self, page: &Path, home: &Path) -> anyhow::Result<Option<String>> {
    gloss_check::check_page(page, home)
  }

  fn library_ids_in(&self, texts: &[&str], home: &Path) -> anyhow::Result<BTreeSet<String>> {
    gloss_check::library_ids_in(texts, home)
  }

  fn spawn_taste_check(
    &self,
    source: &dyn PageForksSource,
    repo_root: &RepoRoot,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<String> {
    check_dispatch::spawn(source, repo_root, home, session_id, page)
  }

  fn check_delivery_page(
    &self,
    source: &dyn PageForksSource,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    page: &Path,
  ) -> anyhow::Result<Option<String>> {
    delivery_gate::check_page(source, store, home, session_id, page)
  }

  fn check_unread_page(
    &self,
    store: Option<&Store>,
    home: &Path,
    session_id: Option<&str>,
    page: &Path,
  ) -> anyhow::Result<Option<String>> {
    page_rounds::check_unread_page(store, home, session_id, page)
  }

  fn check_delivery_text(
    &self,
    source: &dyn PageForksSource,
    store: Option<&Store>,
    home: &Path,
    session_id: &str,
    text: &str,
  ) -> anyhow::Result<Option<String>> {
    delivery_gate::check_text(source, store, home, session_id, text)
  }
}
