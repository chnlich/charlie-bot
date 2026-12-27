//! The registration entry: the one item the package registry calls to mount the voice feature.

use std::sync::Arc;

use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_tasks::task_runtime::TaskRuntime;

use crate::recordings_warmup::ListWarmup;
use crate::talk;
use crate::turn::VoiceTurnContribution;
use crate::{api, config, relay};

pub fn register(registry: &mut RuntimeHooks, tasks: &Late<TaskRuntime>) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  registry.service(Arc::new(ListWarmup))?;
  let tasks = tasks.clone();
  registry
    .router(move |features| talk::look::routes(features, tasks.clone()), talk::look::matches)?;
  registry.websocket("/ws/voice/*", relay::handler)?;
  registry.websocket(talk::RELAY_PATH, talk::relay_handler)?;
  registry.websocket(talk::trial::TRIAL_RELAY_PATH, talk::trial::relay_handler)?;
  registry.turn_contribution("voice", Arc::new(VoiceTurnContribution))?;
  registry.template_global_stable("voice_backends", config::voice_backends)?;
  registry.template_global_stable("voice_default_backend", config::voice_default_backend)?;
  registry.template_global_stable("voice_config_file_name", config::voice_config_file_name)?;
  registry.config_section(config::section())?;
  registry.credential_check("voice_talk", talk::check_talk_credential)?;
  registry.template_global_stable("talk_table", talk::talk_table_global)?;
  registry.template_global_stable("talk_enabled", talk::talk_enabled_global)?;
  registry.template_global_stable("talk_session", talk::talk_session_global)?;
  registry.template_global_stable("talk_trial", talk::talk_trial_global)?;
  registry.home_card(HomeCard {
    name: "Recent recordings",
    url: api::RECORDINGS_PAGE_PATH,
    description: "Play voice recordings from every session.",
  })
}

/// The registration without a task runtime, for a test that never calls the look route, which alone reads it.
#[cfg(test)]
pub(crate) fn register_alone(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  register(registry, &Late::new())
}

#[cfg(test)]
mod tests {
  use charliebot_services::hooks::Phase;

  use super::*;

  #[test]
  fn test_server_startup_builds_no_speech_model_and_imports_no_local_engine() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register_alone).expect("register voice");

    for phase in [Phase::Early, Phase::Ready] {
      assert!(registry.services_in(phase).iter().all(|service| service.name() != "speech"));
    }
  }

  #[test]
  #[ignore = "integration"]
  fn the_talk_tab_renders_only_when_the_talk_block_is_configured() {
    use std::path::Path;

    use axum::http::Request;
    use charliebot_services::child_env::Env;
    use charliebot_services::test_home;
    use serde_json::json;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let render = |config: &str| {
      let home = tempfile::tempdir().expect("a temporary home");
      std::fs::write(home.path().join("config.yaml"), config).expect("write the config");
      let mut hooks = RuntimeHooks::new();
      hooks.install_package("features.voice", register_alone).expect("register voice");
      // The talk tree's templates are listed by its own package.
      hooks.install_package("features.talk", |_| Ok(())).expect("register talk");
      let features = test_home::features_at(home.path(), &repo_root, Env::new(), Arc::new(hooks));
      let (request, ()) = Request::new(()).into_parts();
      features
        .services
        .templating
        .render_page_html(&features, "talk/page_tab_buttons.html", &json!({}), &request, &[])
        .expect("the tab button part renders")
    };

    let configured = render(
      "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    session: session-1\n    speech_model: synthetic-speech\n",
    );
    assert!(configured.contains("btn-talk"), "{configured}");
    let no_session = render(
      "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n",
    );
    assert!(
      !no_session.contains("btn-talk"),
      "a talk block without a default session shows no tab: {no_session:?}"
    );
    let plain = render("");
    assert!(!plain.contains("btn-talk"), "a host without the talk block shows no tab: {plain:?}");
  }

  #[test]
  #[ignore = "integration"]
  fn the_chat_page_hands_the_voice_script_the_configuration_file_in_use() {
    charliebot_core::config::source::set_config_star_evaluator(charliebot_config_star::evaluate);
    use std::path::Path;

    use axum::http::Request;
    use charliebot_services::child_env::Env;
    use charliebot_services::test_home;
    use serde_json::json;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    for (file, text) in [("config.yaml", ""), ("config.star", "{}\n")] {
      let home = tempfile::tempdir().expect("a temporary home");
      std::fs::write(home.path().join(file), text).expect("write the config");
      let mut hooks = RuntimeHooks::new();
      hooks.install_package("features.voice", register_alone).expect("register voice");
      let features = test_home::features_at(home.path(), &repo_root, Env::new(), Arc::new(hooks));
      let (request, ()) = Request::new(()).into_parts();
      let head = features
        .services
        .templating
        .render_page_html(&features, "voice/page_head.html", &json!({}), &request, &[])
        .expect("the voice head part renders");
      assert!(head.contains(&format!("VOICE_CONFIG_FILE = \"{file}\"")), "{head}");
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn without_the_trial_block_no_trial_route_or_page_part_exists() {
    use std::path::Path;

    use axum::extract::State;
    use axum::http::{Request, StatusCode};
    use charliebot_services::child_env::Env;
    use charliebot_services::test_home;
    use serde_json::json;

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../..");
    let serve = async |config: &str| {
      let home = tempfile::tempdir().expect("a temporary home");
      std::fs::write(home.path().join("config.yaml"), config).expect("write the config");
      std::fs::create_dir(home.path().join("sessions")).expect("the sessions directory");
      let mut hooks = RuntimeHooks::new();
      hooks.install_package("features.voice", register_alone).expect("register voice");
      // The talk tree's templates are listed by its own package.
      hooks.install_package("features.talk", |_| Ok(())).expect("register talk");
      let features = test_home::features_at(home.path(), &repo_root, Env::new(), Arc::new(hooks));
      let (request, ()) = Request::new(()).into_parts();
      let page = ["talk/page_scripts.html", "talk/page_tab_panels.html"]
        .map(|part| {
          features
            .services
            .templating
            .render_page_html(&features, part, &json!({}), &request, &[])
            .expect("the talk part renders")
        })
        .concat();
      let status = talk::trial::create_session(State(features)).await.status();
      (page, status)
    };
    let talk = "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    session: session-1\n    speech_model: synthetic-speech\n";
    let trial = format!(
      "{talk}    trial:\n      session: session-2\n      model: synthetic-live\n      endpoint: wss://synthetic.invalid/live\n      credential: gemini.api_key\n"
    );

    let (page, status) = serve(talk).await;
    // The scripts read `window.TALK_TRIAL_SESSION` either way; only a trial sets it.
    assert!(
      !page.contains("talk-trial") && !page.contains("window.TALK_TRIAL_SESSION ="),
      "{page}"
    );
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (page, status) = serve(&trial).await;
    assert!(page.contains("talk-trial") && page.contains("window.TALK_TRIAL_SESSION ="), "{page}");
    assert_eq!(status, StatusCode::OK);
  }

  #[test]
  fn register_lists_the_recent_recordings_home_card() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register_alone).expect("register voice");

    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].name, "Recent recordings");
    assert_eq!(cards[0].url, "/voice-recordings");
  }
}
