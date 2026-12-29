//! The fake backends that several test targets register. They need the backends crate, which the targets link and the
//! `test-fixtures` library does not.

#![allow(dead_code)]

use std::cell::RefCell;

use charliebot_agents::cli_base::CliHost;
use charliebot_backends::drivers::claude_code::fallback_notice::ClaudeFallbackDetector;
use charliebot_core::config::BackendOption;
use charliebot_services::backend::{BackendLifecycle, FallbackDetector};
use charliebot_services::{HookError, RuntimeHooks};

thread_local! {
  /// The fake Devin host of the next `test.devin` registration. The test sets it just before registering, on the
  /// thread that registers.
  pub static DEVIN_HOST: RefCell<Option<CliHost>> = const { RefCell::new(None) };
}

pub fn register_test_devin(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  let host = DEVIN_HOST
    .with(|cell| cell.borrow_mut().take())
    .expect("the test sets the fake Devin host before registering");
  charliebot_backends::drivers::devin::register_with_host(registry, host)
}

/// The lifecycle of `fallback_script`: the real detector, so a run's events exercise the detection a cc-claude
/// process's events do.
pub struct FallbackLifecycle;

impl BackendLifecycle for FallbackLifecycle {
  fn fallback_detector(&self, option: &BackendOption) -> Option<Box<dyn FallbackDetector>> {
    ClaudeFallbackDetector::new(option)
      .map(|detector| Box::new(detector) as Box<dyn FallbackDetector>)
  }
}
