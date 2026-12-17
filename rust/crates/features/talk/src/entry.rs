//! The registration entry of the talk page: its router. The home card that opens it belongs to the voice feature,
//! which owns the `voice.talk` block it is gated on.

use charliebot_services::{HookError, RuntimeHooks};

use crate::api;

/// `register`: the page's router and the gated home card that opens it.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(api::routes, api::matches)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn register_mounts_the_page_route_and_no_home_card() {
    let mut registry = RuntimeHooks::new();

    registry.install_package("features.talk", register).expect("register talk");

    assert!(registry.home_cards().is_empty());
    assert!(registry.gated_home_cards().is_empty());
    assert!(api::matches("/talk"));
  }
}
