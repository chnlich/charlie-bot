//! The host-owner DM sender of the fixture: it records each text under the context's home and sends nothing.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::Path;

use charliebot_services::hooks::FeatureContext;
use charliebot_services::{HookError, RuntimeHooks};
use futures_util::future::BoxFuture;

/// The file under a test home that holds each DM the test sender was given, one per line.
const OWNER_DMS_FILE: &str = "state/test-owner-dms";
/// The file under a test home whose presence makes the test sender fail each DM.
pub(crate) const OWNER_DM_FAILS_FILE: &str = "state/test-owner-dm-fails";

fn record_owner_dm<'a>(
  features: &'a FeatureContext,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    let home = features.config.get()?.charliebot_home.clone();
    let mut record =
      OpenOptions::new().create(true).append(true).open(home.join(OWNER_DMS_FILE))?;
    Write::write_all(&mut record, format!("{text}\n").as_bytes())?;
    anyhow::ensure!(!home.join(OWNER_DM_FAILS_FILE).exists(), "synthetic chat platform failure");
    Ok("synthetic-ts".to_string())
  })
}

/// Every DM the test sender was given under `home`, in order.
pub(crate) fn owner_dms(home: &Path) -> Vec<String> {
  match std::fs::read_to_string(home.join(OWNER_DMS_FILE)) {
    Ok(text) => text.lines().map(str::to_string).collect(),
    Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
    Err(error) => panic!("the DM record is unreadable: {error}"),
  }
}

pub(super) fn register(registry: &mut RuntimeHooks) -> Result<(), HookError> {
  registry.owner_dm(record_owner_dm)
}
