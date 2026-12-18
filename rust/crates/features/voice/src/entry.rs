//! The registration entry: the one item the package registry calls to mount the voice feature.

use std::sync::Arc;

use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, RuntimeHooks};

use crate::talk;
use crate::turn::VoiceTurnContribution;
use crate::{api, config, relay};

/// The talk page's link on the home page. `from=home` tells the page it was opened by a tap.
const TALK_HOME_CARD_URL: &str = "/talk?from=home";

pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)?;
  registry.websocket("/ws/voice/*", relay::handler)?;
  registry.websocket(talk::RELAY_PATH, talk::relay_handler)?;
  registry.turn_contribution("voice", Arc::new(VoiceTurnContribution))?;
  registry.template_global_stable("voice_backends", config::voice_backends)?;
  registry.template_global_stable("voice_default_backend", config::voice_default_backend)?;
  registry.config_section(config::section())?;
  registry.startup_check("voice_talk", talk::check_talk_credential)?;
  registry.template_global("talk_table", talk::talk_table_global)?;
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
    assert_eq!(gated[0].0.url, "/talk?from=home");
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
  fn register_lists_the_recent_recordings_home_card() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.voice", register).expect("register voice");

    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].name, "Recent recordings");
    assert_eq!(cards[0].url, "/voice-recordings");
  }
}
