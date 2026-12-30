//! The server's composition root. `charliebot_wiring` owns the runtime and package registration lists, which the
//! server binary and the CLI binary share, so the two cannot drift. It also owns the boot-time seeding a package runs
//! before the store opens. The tests here check the server's registry.

#[cfg(test)]
mod caller_tests;

#[cfg(test)]
mod thread_rules_tests;

#[cfg(test)]
mod web_search_gate;

#[cfg(test)]
use crate::state::StaticMount;
#[cfg(test)]
use axum::body::Body;
#[cfg(test)]
use axum::http::Request;
#[cfg(test)]
use axum::response::Response;
#[cfg(test)]
use charliebot_services::FeatureContext;
#[cfg(test)]
use std::convert::Infallible;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use tokio::sync::RwLock;
#[cfg(test)]
use tower::util::BoxCloneSyncService;

/// Guards the sidebar generation and the listing corpus memos, which the test binary's one process shares between
/// its tests. A test that creates sessions or serves their listing holds it for reading. A test that asserts a memo
/// hit or miss holds it for writing.
#[cfg(test)]
pub(crate) static PAGE_STATE: RwLock<()> = RwLock::const_new(());

/// The composed router beside the features it serves.
#[cfg(test)]
type ComposedApp = (BoxCloneSyncService<Request<Body>, Response, Infallible>, Arc<FeatureContext>);

/// The composed app over `home` with no static mounts; see [`composed_app_with_mounts`].
#[cfg(test)]
pub(crate) fn composed_app(home: &Path) -> ComposedApp {
  composed_app_with_mounts(home, Vec::new())
}

/// The composed app over `home`, rendering the checkout at `repo_root` instead of this repository's; see
/// [`composed_app_with_mounts`]. A test that needs a small template tree points this at a synthetic checkout.
#[cfg(test)]
pub(crate) fn composed_app_at(home: &Path, repo_root: &Path) -> ComposedApp {
  composed_app_at_with_mounts(home, repo_root, Vec::new())
}

/// The composed app over `home`, whose access key is the one its `credentials.yaml` names, with the repository's
/// templates rendering the pages and `static_mounts` serving the `/static` tree. Returns the features beside the
/// service, so a test seeds the store the app reads.
#[cfg(test)]
pub(crate) fn composed_app_with_mounts(
  home: &Path,
  static_mounts: Vec<StaticMount>,
) -> ComposedApp {
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  composed_app_at_with_mounts(home, &repo_root, static_mounts)
}

/// [`composed_app_with_mounts`] over the checkout at `repo_root`.
#[cfg(test)]
pub(crate) fn composed_app_at_with_mounts(
  home: &Path,
  repo_root: &Path,
  static_mounts: Vec<StaticMount>,
) -> ComposedApp {
  use charliebot_compat::mimetypes::MimeTypes;
  use charliebot_services::child_env::Env;
  use charliebot_services::test_home;

  use crate::app;
  use crate::buildinfo::BuildInfo;
  use crate::state::AppState;

  let wired = charliebot_wiring::register_all().expect("the listed packages register");
  let features = test_home::features_at(home, repo_root, Env::new(), Arc::clone(&wired.hooks));
  charliebot_wiring::build_objects(Arc::clone(&features), &wired.late)
    .expect("the task objects build");
  let state = Arc::new(AppState {
    features: Arc::clone(&features),
    handles: wired.late.handles.clone(),
    build_info: BuildInfo { sha: "synthetic".to_string(), started_at: "synthetic".to_string() },
    static_mounts,
    mime_types: MimeTypes::builtin(),
    // The switch's unset default: the lazy form.
    lazy_highlight: true,
  });
  (app::build(state), features)
}

#[cfg(test)]
mod tests {
  use std::env;
  use std::fs;
  use std::path::Path;

  /// The page packages that carry frontend files. The other registered packages ship no template or static
  /// directory, so `package_directory` may resolve them to a path no checkout has.
  const PAGE_PACKAGES_WITH_FRONTEND_FILES: &[&str] = &[
    "features.artifacts",
    charliebot_browser::PACKAGE,
    "features.chat_threads",
    "features.code_server",
    "features.cron",
    "features.diag",
    "features.diff_view",
    "features.side_question",
    "features.host_auth",
    "features.terminal",
    "features.trace",
    "features.usage",
    "features.voice",
    "features.talk",
    "backends.claude_code",
    "backends.codex",
  ];

  #[test]
  #[ignore = "integration"]
  fn frontend_page_packages_resolve_to_directories_with_files() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    for package in PAGE_PACKAGES_WITH_FRONTEND_FILES {
      let directory = charliebot_services::pages::package_directory(&repo_root, package);
      assert!(
        directory.is_dir(),
        "{package} resolves to {} which is not a directory",
        directory.display()
      );
      let carries_files = ["templates", "static"].iter().any(|part| {
        fs::read_dir(directory.join(part))
          .map(|mut entries| entries.next().is_some())
          .unwrap_or(false)
      });
      assert!(
        carries_files,
        "{package} resolves to {} which holds no templates or static files",
        directory.display()
      );
    }
  }

  #[test]
  fn the_listed_packages_render_the_five_chat_lines() {
    let registry = charliebot_wiring::hooks().expect("the listed packages register");
    let hooks = registry.store_hooks();
    let renderers = hooks
      .runtime_events
      .expect("the runtime event hooks are built")
      .event_renderers()
      .expect("the renderers read");
    for event_type in [
      "slack_reply",
      "discord_reply",
      "feishu_reply",
      "web_reply",
      "web_reply_notice",
      "web_status",
      "scheduled_run_skipped",
      "claude_account_login_required",
    ] {
      assert!(
        renderers.iter().any(|(known, _)| known == event_type),
        "no renderer for {event_type}"
      );
    }
    assert!(renderers.iter().all(|(known, _)| known != "assistant"));
    assert!(registry.websocket_match("/ws/sessions/synthetic").is_some());
    for name in ["backup", "usage_ledger", "disk_sweep", "remote_tree_sweep"] {
      assert!(registry.scheduled_handler_named(name).is_some(), "no scheduled handler for {name}");
    }
  }

  #[test]
  fn test_feature_registers_cli_and_scheduled_handler() {
    let registry = charliebot_wiring::hooks().expect("the listed packages register");
    assert!(registry.scheduled_handler_named("disk_sweep").is_some());
  }

  #[test]
  fn run_log_compaction_is_the_one_handler_declared_must_be_scheduled() {
    let registry = charliebot_wiring::hooks().expect("the listed packages register");
    assert_eq!(registry.must_scheduled_handler_names().collect::<Vec<_>>(), ["run_log_compaction"]);
  }
}
