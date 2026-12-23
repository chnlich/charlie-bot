//! The file server's public surface: the registration the package list calls.

use charliebot_compat::file_urls::FILE_SERVER_ROOT_URL;
use charliebot_services::pages::HomeCard;
use charliebot_services::{HookError, RuntimeHooks};

use crate::internals::{matches, routes};

/// `register`: the router, then the home card.
pub fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.router(routes, matches)?;
  registry.home_card(HomeCard {
    name: "File browser",
    url: FILE_SERVER_ROOT_URL,
    description: "Browse any file on this host's filesystem.",
  })
}
