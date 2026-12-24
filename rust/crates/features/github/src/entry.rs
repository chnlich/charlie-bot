//! The GitHub package's registrations: the draft support, and the pull-request listener with its poll and turn rules.

use std::sync::Arc;

use charliebot_services::{HookError, Late, RuntimeHooks};
use charliebot_session_api::Handles;

use crate::draft;
use crate::listen::poll::PullRequestPollService;
use crate::listen::turn::GithubTurn;
use crate::listen::{GithubListener, NAME};

/// `register`: the platform's draft support, listener hook, turn contribution and poll service.
pub fn register(registry: &mut RuntimeHooks, handles: &Late<Handles>) -> Result<(), HookError> {
  registry.draft_platform(NAME, draft::platform_factory())?;
  registry.listener_platform(NAME, Arc::new(GithubListener))?;
  registry.turn_contribution(NAME, Arc::new(GithubTurn { handles: handles.clone() }))?;
  registry.service(Arc::new(PullRequestPollService::new(handles.clone())))
}
