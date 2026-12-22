//! The async entry points of an artifact's assertion run. The genre's assertion set runs on a blocking thread, and the
//! `taste-cited` assertion joins it through the taste hooks that the registry holds. A run whose registry holds no
//! taste hooks fails here, so no caller checks a page without the citation check.

use std::path::PathBuf;

use anyhow::Context as AnyhowContext;
use charliebot_core::artifact_genre::Genre;
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::RuntimeHooks;
use charliebot_user_text_checks::{self as user_text_checks, UserTextChecksConfig};

use crate::artifact_check::{self, AssertionOutcome, FORK_RESOLVED_SHAPE};
use crate::headless_render;
use crate::taste_gate;

/// One genre's assertion set, run on a blocking thread. `only` narrows the run to the named assertions. `None` runs
/// the whole set.
pub async fn run_assertions(
  genre: Genre,
  artifact: PathBuf,
  config: &CharlieBotConfig,
  repo_root: RepoRoot,
  only: Option<Vec<String>>,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  run_assertions_with_chrome(
    genre,
    artifact,
    config.headless_chrome_bin.clone(),
    repo_root,
    config.section::<UserTextChecksConfig>(user_text_checks::CONFIG_SECTION).clone(),
    config.charliebot_home.clone(),
    only,
    registry,
  )
  .await
}

/// One genre's assertion set, run with an explicit Chrome path on a blocking thread.
#[allow(clippy::too_many_arguments)]
pub async fn run_assertions_with_chrome(
  genre: Genre,
  artifact: PathBuf,
  chrome_bin: String,
  repo_root: RepoRoot,
  checks_config: UserTextChecksConfig,
  home: PathBuf,
  only: Option<Vec<String>>,
  registry: &RuntimeHooks,
) -> anyhow::Result<Vec<AssertionOutcome>> {
  let taste = taste_gate::wanted_hooks(registry)?;
  let wants_shape =
    only.as_ref().is_none_or(|only| only.iter().any(|name| name == FORK_RESOLVED_SHAPE));
  tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<AssertionOutcome>> {
    let mut outcomes = artifact_check::run_assertions_sync_with_user_text(
      genre,
      &artifact,
      &chrome_bin,
      headless_render::server_renderer(),
      Some(&repo_root),
      &checks_config,
      &home,
      only,
    )?;
    if wants_shape {
      outcomes.extend(taste_gate::fork_resolved_shape(&artifact, taste.as_ref())?);
    }
    outcomes.extend(taste_gate::taste_cited(genre, &artifact, &home, taste.as_ref())?);
    outcomes.extend(taste_gate::shorthand_glossed(&artifact, &home, taste.as_ref())?);
    Ok(outcomes)
  })
  .await
  .context("plan assertion worker failed")?
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn taste_cited_runs_when_the_selected_assertions_omit_it() {
    let home = tempfile::tempdir().unwrap();
    let artifact = home.path().join("plan_test.html");
    std::fs::write(&artifact, "<html><head><title>Plan</title></head><body></body></html>")
      .unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("tests.taste", crate::test_support::register_taste_stub)
      .expect("the taste hooks register");

    let outcomes = run_assertions_with_chrome(
      Genre::Plan,
      artifact,
      String::new(),
      crate::test_support::repo_checkout(),
      UserTextChecksConfig::default(),
      home.path().to_path_buf(),
      Some(vec!["head-text".to_owned()]),
      &registry,
    )
    .await
    .expect("the selected assertion run completes");

    assert!(outcomes.iter().any(|outcome| outcome.name == "taste-cited"));
  }
}
