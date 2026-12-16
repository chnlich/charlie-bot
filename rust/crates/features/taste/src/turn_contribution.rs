//! The taste package's turn contribution: the precedent table's index joins every manager and worker run.
//!
//! The segment names each domain that holds an active row and carries no count or date, so adding a row to an
//! existing domain leaves its bytes unchanged. The index enters the hashed prompt blocks, and a changed hash opens the
//! next turn of every open manager with an instructions-changed note.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use charliebot_core::RepoRoot;
use charliebot_core::config::CharlieBotConfig;
use charliebot_services::FeatureContext;
use charliebot_services::turn::{
  CheckResult, DELIVERY_INDEX, PromptSource, RuleSegment, SCOPE_TASTE, TurnContribution, TurnInput,
};
use charliebot_store::metadata::SessionMetadata;

use crate::report_check::{self, REPORT_CHECK};
use crate::store::{self, taste_dir};

/// The source reference of the whole index segment.
const INDEX_SOURCE_REF: &str = "taste:index";

/// The taste package's turn contribution.
pub struct TasteTurn;

impl TurnContribution for TasteTurn {
  /// The turn-end check that answers a taste-match verify run's final report (`report_check`).
  fn turn_end_check_names(&self) -> &'static [&'static str] {
    &[REPORT_CHECK]
  }

  /// The report check runs on the turns of verify tasks. Without this, the registry never offers the check a turn, and a
  /// malformed taste-match report passes unread.
  fn applies_to_turn(&self, _features: &FeatureContext, meta: &SessionMetadata) -> Result<bool> {
    Ok(report_check::judges(meta))
  }

  fn run_turn_end_check<'a>(
    &'a self,
    name: &'a str,
    features: &'a Arc<FeatureContext>,
    input: &'a TurnInput,
  ) -> Pin<Box<dyn Future<Output = anyhow::Result<CheckResult>> + Send + 'a>> {
    Box::pin(async move {
      match name {
        REPORT_CHECK => report_check::check(features, input).await,
        other => anyhow::bail!("the taste contribution answers no turn-end check named {other}"),
      }
    })
  }

  /// The index segment for a run of any kind. A store with no active row adds nothing.
  fn instruction_segments(
    &self,
    _meta: &SessionMetadata,
    _kind: &str,
    cfg: &CharlieBotConfig,
    _repo: &RepoRoot,
  ) -> Result<Vec<RuleSegment>> {
    let text = store::load_store(&taste_dir(&cfg.charliebot_home))?.index_text();
    if text.is_empty() {
      return Ok(Vec::new());
    }
    Ok(vec![RuleSegment {
      text,
      sources: vec![PromptSource {
        scope: SCOPE_TASTE.to_string(),
        source_ref: INDEX_SOURCE_REF.to_string(),
        source_session_id: None,
      }],
      delivery: DELIVERY_INDEX.to_string(),
    }])
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use charliebot_core::test_support::synthetic_config;
  use charliebot_services::turn::TurnContribution;
  use charliebot_services::{RuntimeHooks, test_home};
  use charliebot_store::metadata::{TaskSpec, TaskType};
  use serde_json::json;

  use super::*;

  fn checkout() -> RepoRoot {
    RepoRoot::new(Some("/synthetic/checkout".into())).unwrap()
  }

  fn add(home: &Path, event_id: &str) {
    let row = json!({
      "type": "row",
      "decided_at": "2026-10-16T12:00:00+00:00",
      "domain": "work/code-review",
      "kind": "choice",
      "situation": "a plan fork",
      "options": ["a", "b"],
      "recommended": "a",
      "chosen": "b",
      "reason": "未说明",
      "source": {"session_id": "sess-1", "url": "/?session=sess-1", "event_id": event_id}
    });
    store::add_row(&home.join("taste"), &row).unwrap();
  }

  fn segment_text(home: &Path, kind: &str) -> Option<String> {
    let meta = SessionMetadata::new(
      "synthetic",
      "synthetic",
      charliebot_store::metadata::TaskProfile::Manager,
    );
    let segments =
      TasteTurn.instruction_segments(&meta, kind, &synthetic_config(home), &checkout()).unwrap();
    segments.first().map(|segment| segment.text.clone())
  }

  #[test]
  fn an_empty_store_adds_no_segment() {
    let home = tempfile::tempdir().unwrap();
    assert!(
      TasteTurn
        .instruction_segments(
          &SessionMetadata::new("s", "s", charliebot_store::metadata::TaskProfile::Worker),
          "work",
          &synthetic_config(home.path()),
          &checkout(),
        )
        .unwrap()
        .is_empty()
    );
  }

  #[test]
  fn manager_and_worker_runs_receive_the_same_index() {
    let home = tempfile::tempdir().unwrap();
    add(home.path(), "evt-1");
    let expected = store::load_store(&home.path().join("taste")).unwrap().index_text();
    assert_eq!(segment_text(home.path(), "manager_turn").as_deref(), Some(expected.as_str()));
    for worker_kind in ["work", "review", "verify", "cold-read"] {
      assert_eq!(
        segment_text(home.path(), worker_kind).as_deref(),
        Some(expected.as_str()),
        "{worker_kind}"
      );
    }
    let meta = SessionMetadata::new(
      "synthetic",
      "synthetic",
      charliebot_store::metadata::TaskProfile::Manager,
    );
    let segment = TasteTurn
      .instruction_segments(&meta, "manager_turn", &synthetic_config(home.path()), &checkout())
      .unwrap()
      .remove(0);
    assert_eq!(segment.delivery, "index");
    assert_eq!(segment.sources[0].scope, "taste");
    assert_eq!(segment.sources[0].source_ref, "taste:index");
  }

  /// The checkpoint asks the registry which contributions apply to a turn, and runs a turn-end check only on those. The
  /// report check must reach a verify turn through that path, so a verify turn's report is read at all.
  #[test]
  fn a_verify_turn_is_checked_and_other_turns_are_not() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
      home.path().join("config.yaml"),
      test_home::config_with_workspace(home.path(), ""),
    )
    .unwrap();
    let mut hooks = RuntimeHooks::new();
    hooks.install_package("taste", crate::register).expect("the taste package registers");
    let features = test_home::features_over(home.path(), Arc::new(hooks));
    let mut verify =
      SessionMetadata::new("s", "s", charliebot_store::metadata::TaskProfile::Worker);
    verify.task = Some(TaskSpec { task_type: Some(TaskType::Verify), ..TaskSpec::default() });
    let work = SessionMetadata::new("s", "s", charliebot_store::metadata::TaskProfile::Worker);
    assert_eq!(features.hooks.turn_contributions_for(&features, &verify).unwrap().len(), 1);
    assert!(features.hooks.turn_contributions_for(&features, &work).unwrap().is_empty());
  }
}
