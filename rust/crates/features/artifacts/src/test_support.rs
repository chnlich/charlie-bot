//! Fixtures for the artifacts tests. They include a store-backed feature context over a temporary home, with this
//! package registered, and the fake headless Chrome that the renderer and the assertions launch. They also include
//! the plan page the assertions accept.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use charliebot_core::config::CONFIG_FILENAME;
use charliebot_core::paths::PROBE_FILE_NAME;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::child_env::Env;
use charliebot_services::taste_hooks::{PageForksSource, TasteHooks};
use charliebot_services::{FeatureContext, HookError, RuntimeHooks, test_home};
use charliebot_store::Store;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use charliebot_tasks::spawner_prompt::PLAN_TEMPLATE_PATH;
use regex::Regex;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::assertion_outcome::AssertionOutcome;
use crate::headless_render;
use crate::plans::PLANS_FILE;

/// A fake headless Chrome that plays `steps`, the `chrome-stub` helper's steps (`src/bin/chrome_stub.rs`). The fake is
/// a new `stub` directory under `directory`, holding a symlink named `chrome` to the helper and a `probe.json` with the
/// steps. Returns the symlink's path. Nothing is written as an executable, so no test thread's fork can hold one open.
pub(crate) fn chrome_program(directory: &Path, steps: Value) -> PathBuf {
  let stub = directory.join("stub");
  fs::create_dir(&stub).expect("the stub directory is created");
  let program = stub.join("chrome");
  symlink(charliebot_shell_harness::built_binary("chrome-stub"), &program)
    .expect("the fake links to the helper");
  fs::write(stub.join(PROBE_FILE_NAME), json!({"chrome": steps}).to_string())
    .expect("the fake's steps are written");
  program
}

/// The charlie-bot checkout, which holds the genre templates and the page packages, from the shell harness that owns
/// the repository-root lookup.
pub(crate) use charliebot_shell_harness::repo_root;

/// The shipped checkout as the `RepoRoot` that the assertions and the CLI read their rule files from.
pub(crate) fn repo_checkout() -> RepoRoot {
  RepoRoot::new(Some(repo_root().into_os_string())).expect("the checkout is a valid repo root")
}

/// A plan page that passes every plan assertion except the ones its tests break. It has the genre template's style
/// block verbatim, six numbered sections, a 4.1 Schema declaration with a dropped-features line, an added-state
/// paragraph and a closing non-goals paragraph in section 3, and a footer.
pub(crate) fn plan_page(goal: &str) -> String {
  let template = fs::read_to_string(repo_root().join(PLAN_TEMPLATE_PATH)).unwrap();
  let style_start = template.find("<style>").unwrap();
  let style_end = template.find("</style>").unwrap() + "</style>".len();
  let style = &template[style_start..style_end];
  let titles = [
    "Problem / Goal",
    "Context",
    "High Level Solution",
    "Detailed Design",
    "Trade-offs",
    "Other Details",
  ];
  let label =
    r#"<span class="lb inf">Inference · basis: this test fixture states the planned shape</span>"#;
  let sections = titles
    .iter()
    .enumerate()
    .map(|(index, title)| {
      format!(
        "<section class=\"plan-section\"><h2><span class=\"n\">{}</span> {title}</h2>{body}</section>",
        index + 1,
        body = if index == 0 {
          format!("<p data-nolabel>{goal}</p>")
        } else if index == 1 || index == 5 {
          format!("<p>{title}{label}</p>")
        } else if index == 2 {
          format!(
            "<p data-nolabel>{title}</p><p class=\"added-state\" data-nolabel>Added state: none.</p><p class=\"non-goals\" data-nolabel>Non-goals: none.</p>"
          )
        } else if index == 3 {
          format!(
            "<p data-nolabel>{title}</p><h3><span class=\"sn\">4.1</span> Schema</h3><p class=\"dropped\" data-nolabel>Dropped features: none.</p>"
          )
        } else {
          format!("<h3>{title}</h3>")
        }
      )
    })
    .collect::<String>();
  format!(
    "<html><head>{style}</head><body>{sections}<div class=\"foot\"><p>How to respond.</p></div></body></html>"
  )
}

/// The plan-relative path of `source`, written as `artifacts/<name>` under the session directory.
pub(crate) fn write_plan_artifact(
  features: &FeatureContext,
  session_id: &str,
  name: &str,
  source: &str,
) -> String {
  let directory = features.store.session_dir(session_id).join("artifacts");
  fs::create_dir_all(&directory).expect("the artifacts directory is created");
  fs::write(directory.join(name), source).expect("the artifact is written");
  format!("artifacts/{name}")
}

/// A feature context over a new temporary home, with the artifacts package registered. The home lives as long as the
/// returned directory.
pub(crate) fn features() -> (TempDir, Arc<FeatureContext>) {
  let home = tempfile::tempdir().expect("a temporary home is available");
  let features = features_in(home.path());
  (home, features)
}

/// The taste hooks of the artifacts tests: every page passes `taste-cited`, a page named `bare_taste_id.html` fails
/// `shorthand-glossed`, and a taste check starts as a no-op. The taste package's own tests cover the real hooks; these
/// tests cover the artifacts call sites.
pub(crate) struct StubTasteHooks;

/// The precedent ids of a test text: the digits after each `T` that starts a word, so `T1886` names `1886`. The taste
/// package's citation scan is the production rule; the artifacts tests reach it only through the registry, so they use
/// this plain scan.
pub(crate) fn precedent_ids(text: &str) -> BTreeSet<String> {
  Regex::new(r"\bT(\d+)").unwrap().captures_iter(text).map(|found| found[1].to_owned()).collect()
}

impl TasteHooks for StubTasteHooks {
  fn check_citations(&self, _html: &str, _home: &Path) -> anyhow::Result<(bool, String)> {
    Ok((true, "no citations".to_owned()))
  }

  fn precedent_ids_in(&self, text: &str) -> BTreeSet<String> {
    precedent_ids(text)
  }

  fn check_shorthand_texts(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<Vec<String>> {
    Ok(Vec::new())
  }

  fn check_shorthand_page(&self, page: &Path, _home: &Path) -> anyhow::Result<Option<String>> {
    let bare = page.file_name().is_some_and(|name| name == "bare_taste_id.html");
    Ok(bare.then(|| "shorthand-glossed: T2702 has no gloss".to_owned()))
  }

  fn library_ids_in(&self, _texts: &[&str], _home: &Path) -> anyhow::Result<BTreeSet<String>> {
    Ok(BTreeSet::new())
  }

  fn spawn_taste_check(
    &self,
    _source: &dyn PageForksSource,
    _repo_root: &RepoRoot,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<String> {
    Ok("taste check started: session stub run stub\n".to_owned())
  }

  fn check_delivery_page(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: &str,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }

  fn check_unread_page(
    &self,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: Option<&str>,
    _page: &Path,
  ) -> anyhow::Result<Option<String>> {
    unreachable!("this stub serves no thread reply")
  }

  fn check_delivery_text(
    &self,
    _source: &dyn PageForksSource,
    _store: Option<&Store>,
    _home: &Path,
    _session_id: &str,
    _text: &str,
  ) -> anyhow::Result<Option<String>> {
    Ok(None)
  }
}

/// Registers the stub taste hooks, which the artifact assertions and the manager's checks read through the registry.
pub(crate) fn register_taste_stub(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.register_taste_hooks(Arc::new(StubTasteHooks))
}

/// A feature context over the home at `home`, with the artifacts package registered and the checkout as the repo root.
fn features_in(home: &Path) -> Arc<FeatureContext> {
  let mut registry = RuntimeHooks::new();
  registry.install_package("tests.taste", register_taste_stub).expect("the taste stub registers");
  registry
    .install_package(crate::PACKAGE, |hooks| crate::register(hooks, &Default::default()))
    .expect("the artifacts package registers");
  test_home::features_at(home, &repo_root(), Env::new(), Arc::new(registry))
}

/// A root session's metadata written through the registered slots, so the store reads it back as the store writes
/// it.
pub(crate) fn write_session(features: &FeatureContext, session_id: &str) {
  let slots = features.hooks.metadata_slots();
  let meta = SessionMetadata::new(session_id, session_id, TaskProfile::Manager);
  let path = features.store.metadata_path(session_id);
  fs::create_dir_all(path.parent().expect("a session file has a directory"))
    .expect("the session directory is created");
  fs::write(path, meta.to_json_string(&slots, true)).expect("the metadata is written");
}

/// Plan 1 awaiting approval at its version 1.
pub(crate) const AWAITING_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html",
    "created_at": "2026-07-20T00:00:00+00:00", "trigger": "initial", "base": null, "note": null}],
    "takeoff": null, "closed": null}]}"#;

/// Plans 1 and 2, both awaiting approval.
pub(crate) const TWO_AWAITING_REGISTRY: &str = r#"{"plans": [
  {"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}], "takeoff": null, "closed": null},
  {"id": 2, "title": "P2", "versions": [{"v": 1, "file": "artifacts/plan_02.html"}], "takeoff": null, "closed": null}
]}"#;

/// Plan 1, closed as completed.
pub(crate) const CLOSED_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
  "takeoff": null, "closed": {"as": "completed", "at": "2026-07-20T01:00:00+00:00"}}]}"#;

/// Plan 1, approved at its version 1.
pub(crate) const APPROVED_REGISTRY: &str = r#"{"plans": [{"id": 1, "title": "P1", "versions": [{"v": 1, "file": "artifacts/plan_01.html"}],
  "takeoff": {"v": 1, "at": "2026-07-20T01:00:00+00:00"}, "closed": null}]}"#;

/// A root session whose `plans.json` holds `registry`, and its feature context. The home lives as long as the returned
/// directory.
pub(crate) fn session_with_registry(
  session_id: &str,
  registry: &str,
) -> (TempDir, Arc<FeatureContext>) {
  let (home, features) = features();
  write_session(&features, session_id);
  fs::write(features.store.session_dir(session_id).join(PLANS_FILE), registry)
    .expect("the registry is written");
  (home, features)
}

/// A root session, its `plans.json` when `registry` is given, and a feature context whose config names a fake headless
/// Chrome. The fake measures every page at 800 px, so the plan assertions run without a renderer. The home lives as long
/// as the returned directory.
pub(crate) fn plan_session(
  session_id: &str,
  registry: Option<&str>,
) -> (TempDir, Arc<FeatureContext>) {
  let home = tempfile::tempdir().expect("a temporary home is available");
  let chrome = chrome_program(home.path(), json!([{"exit": 0}]));
  headless_render::set_test_height(&chrome, "800");
  let config = format!("headless_chrome_bin: {}\n", json!(chrome.display().to_string()));
  fs::write(home.path().join(CONFIG_FILENAME), config).expect("the config is written");
  let features = features_in(home.path());
  write_session(&features, session_id);
  if let Some(registry) = registry {
    fs::write(features.store.session_dir(session_id).join(PLANS_FILE), registry)
      .expect("the registry is written");
  }
  (home, features)
}

/// The detail of each failing outcome.
pub(crate) fn failures(outcomes: &[AssertionOutcome]) -> Vec<String> {
  outcomes.iter().filter(|outcome| !outcome.passed).map(|outcome| outcome.detail.clone()).collect()
}
