//! The record of one opening cold read of a Waiting on you item: the item's digest and link, the terms the read left
//! unexplained, and the backend and judge answers that gave them. `ask_rounds` counts the held reads of a link from
//! these records, which is what caps the opening check's holds.

use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read;
use serde_json::{Value, json};

use crate::cold_read_record::{self, CheckRecord};
use crate::reply;
use crate::reply_shared::{ITEM_SHA256, WebReplyError};
use crate::status;

/// Record one opening cold read of a Waiting on you item under the check `opening`: the item's digest, its link, the
/// terms the read failed, and its answer when a judge call ran. Returns the item's digest.
pub(crate) async fn record_check(
  features: &FeatureContext,
  session_id: &str,
  raw_item: &Value,
  backend: &str,
  answer: Option<&str>,
  findings: &[String],
) -> Result<Value, WebReplyError> {
  reply::require_manager_session(features, session_id).await?;
  let item = status::parse_item(raw_item)?;
  let digest = status::item_sha256(&item)?;
  cold_read_record::record(
    features,
    session_id,
    CheckRecord {
      name: cold_read::OPENING,
      backend,
      answer,
      digest_field: ITEM_SHA256,
      digest: &digest,
      findings: Some(findings),
      passed: None,
      run: None,
      link: item.link.as_deref(),
      target: None,
    },
  )
  .await?;
  Ok(json!({ITEM_SHA256: digest}))
}
