//! The registration entry: the one item the package registry calls to mount the voice feature.

use std::sync::Arc;

use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, RuntimeHooks};

use crate::talk;
use crate::turn::VoiceTurnContribution;
use crate::{api, config, relay};

/// The talk tab's link on the home page. The empty `session` opens the shell, whose talk boot fills it from the
/// configured default session before the app reads the URL; `talk=1` opens the tab and `from=home` marks the tap
/// entry.
const TALK_HOME_CARD_URL: &str = "/?session=&talk=1&from=home";

pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  registry.websocket("/ws/voice/*", relay::handler)?;
  registry.websocket(talk::RELAY_PATH, talk::relay_handler)?;
  registry.websocket(talk::trial::TRIAL_RELAY_PATH, talk::trial::relay_handler)?;
  registry.turn_contribution("voice", Arc::new(VoiceTurnContribution))?;
  registry.template_global_stable("voice_backends", config::voice_backends)?;
  registry.template_global_stable("voice_default_backend", config::voice_default_backend)?;
  registry.config_section(config::section())?;
  registry.startup_check("voice_talk", talk::check_talk_credential)?;
  registry.template_global("talk_table", talk::talk_table_global)?;
  registry.template_global_stable("talk_enabled", talk::talk_enabled_global)?;
  registry.template_global_stable("talk_session", talk::talk_session_global)?;
  registry.template_global_stable("talk_trial", talk::talk_trial_global)?;
  registry.home_card_gated(
    HomeCard {
      name: "Talk to the chief",
      url: TALK_HOME_CARD_URL,
      description: "Speak to the chief session and hear every session's replies read aloud, on this phone.",
    },
    talk::talk_configured,
  )?;
  registry.home_card(HomeCard {
    name: "Recent recordings",
    url: api::RECORDINGS_PAGE_PATH,
    description: "Recent voice recordings across every session, playable, with each run's startup report and failure.",
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn register_gates_the_talk_home_card_on_the_voice_talk_block() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register).expect("register voice");

    let gated = registry.gated_home_cards();
    assert_eq!(gated.len(), 1);
    assert_eq!(gated[0].0.url, "/?session=&talk=1&from=home");
  }

  #[test]
  fn test_server_startup_builds_no_speech_model_and_imports_no_local_engine() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register).expect("register voice");

    for phase in
      [charliebot_services::hooks::Phase::Early, charliebot_services::hooks::Phase::Ready]
    {
      assert!(registry.services_in(phase).iter().all(|service| service.name() != "speech"));
    }
  }

  #[test]
  #[ignore = "integration"]
  fn the_sidebar_talk_link_renders_only_when_the_talk_block_is_configured() {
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
      hooks.install_package("features.voice", register).expect("register voice");
      let features = test_home::features_at(home.path(), &repo_root, Env::new(), Arc::new(hooks));
      let (request, ()) = Request::new(()).into_parts();
      features
        .services
        .templating
        .render_page_html(&features, "voice/page_sidebar_tabs.html", &json!({}), &request, &[])
        .expect("the sidebar part renders")
    };

    let configured = render(
      "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n    session: session-1\n    speech_model: synthetic-speech\n",
    );
    assert!(configured.contains("href=\"/?session=&amp;talk=1&amp;from=sidebar\""), "{configured}");
    let no_session = render(
      "voice:\n  talk:\n    model: synthetic-live\n    endpoint: https://synthetic.invalid/v1beta\n    credential: gemini.api_key\n",
    );
    assert!(
      !no_session.contains("sidebar-talk"),
      "a talk block without a default session shows no link: {no_session:?}"
    );
    let plain = render("");
    assert!(
      !plain.contains("sidebar-talk"),
      "a host without the talk block shows no link: {plain:?}"
    );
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
      hooks.install_package("features.voice", register).expect("register voice");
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
    assert!(!page.contains("talk-trial") && !page.contains("TALK_TRIAL"), "{page}");
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (page, status) = serve(&trial).await;
    assert!(page.contains("talk-trial") && page.contains("TALK_TRIAL"), "{page}");
    assert_eq!(status, StatusCode::OK);
  }

  #[test]
  fn register_lists_the_recent_recordings_home_card() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register).expect("register voice");

    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].name, "Recent recordings");
    assert_eq!(cards[0].url, "/voice-recordings");
  }
}
