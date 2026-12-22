//! The delivery's check of a work run's landing: whether the landing may be reported delivered.
//!
//! The caller has settled the landing against main (`standing::settle`) and names the commit main holds for the work.
//! A gated landing is delivered when its record names that commit and reads `landed`: the head's checks were judged
//! before the write (`head_gate`), and main's own CI is `scripts/release.sh`'s gate, not the delivery's.

use std::path::Path;

use super::applicability::{GateApplicability, gate_applicability};
use super::record::{LandingRecord, STATE_LANDED};
use crate::review_text;

/// The delivery's outcome for a work run's landing.
pub(crate) enum Delivery {
  /// The landing is delivered.
  Clear { note: String },
  /// The landing is not delivered, for the reason named.
  Refused { reason: String },
}

/// The delivery's check of the commit `commit` that main holds for the work, on `base_branch` in the repository at
/// `repo`. `record` is the session's landing record, whatever commit it names.
pub(crate) async fn check(
  repo: &Path,
  base_branch: &str,
  record: Option<&LandingRecord>,
  commit: &str,
) -> anyhow::Result<Delivery> {
  let published = review_text::review_published_branch(base_branch);
  if !matches!(gate_applicability(repo, repo, published, commit).await?, GateApplicability::Applies)
  {
    return Ok(Delivery::Clear { note: String::new() });
  }
  match record {
    Some(record) if record.sha == commit && record.state == STATE_LANDED => {
      Ok(Delivery::Clear { note: String::new() })
    }
    Some(record) if record.sha == commit => {
      let error = record.error.as_deref().map(|error| format!(": {error}")).unwrap_or_default();
      Ok(Delivery::Refused {
        reason: format!("the landing record holds state {}{error}", record.state),
      })
    }
    Some(record) => Ok(Delivery::Refused {
      reason: format!(
        "landed without the CI gate: the landing record names {}, not {commit}",
        record.sha
      ),
    }),
    None => Ok(Delivery::Refused {
      reason: "landed without the CI gate: the task holds no landing record".to_string(),
    }),
  }
}
