//! The registration entry of the talk feature: its web tree. The Talk tab of the session page lives in
//! `web/features/talk`; `install_package` lists that tree's page parts and static files after this call. The live
//! session the tab opens is `POST /api/voice/talk` in the voice package, which also owns the `voice.talk.session`
//! and `voice.talk.speech_model` gate the tab's entries read.

use charliebot_services::{HookError, RuntimeHooks};

/// `register`: the package mounts no routes; the page package listing carries its web tree.
pub fn register(_registry: &mut RuntimeHooks) -> Result<(), HookError> {
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn register_lists_the_page_package_and_no_home_card() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.talk", register).expect("register talk");

    assert!(registry.home_cards().is_empty());
    assert!(registry.gated_home_cards().is_empty());
    assert_eq!(registry.page_packages(), ["features.talk"]);
  }
}
