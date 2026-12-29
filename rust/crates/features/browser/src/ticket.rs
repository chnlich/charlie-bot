//! The step ticket: what lets a `wait` read the word of its one step after the run that asked has ended. It carries the
//! site, the step and an expiry, signed with the access key, so the server stores nothing for it.

use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_core::run_token::{b64url_decode, b64url_encode};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::code;

/// The text the signature covers before the payload. It holds spaces, so no signature works as a run token's or as the
/// connection code.
const SIGNED_TEXT: &str = "charliebot browser step ";
const LIFE_SECONDS: u64 = 24 * 60 * 60;

#[derive(Deserialize, Serialize)]
struct Step {
  site: String,
  step: String,
  /// Unix seconds.
  expires: u64,
}

fn now() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).expect("the clock is past 1970").as_secs()
}

fn signature(key: &str, payload: &str) -> String {
  code::sign(key, format!("{SIGNED_TEXT}{payload}").as_bytes())
}

/// A ticket for the step `step` of `site`, good for 24 hours.
pub(crate) fn issue(key: &str, site: &str, step: &str) -> String {
  issue_until(key, site, step, now() + LIFE_SECONDS)
}

fn issue_until(key: &str, site: &str, step: &str, expires: u64) -> String {
  let claims = Step { site: site.to_string(), step: step.to_string(), expires };
  let payload =
    b64url_encode(&serde_json::to_vec(&claims).expect("a ticket's claims are a JSON object"));
  format!("{payload}.{}", signature(key, &payload))
}

/// The step that `ticket` reads for `site`, unless it is forged, expired or another site's.
pub(crate) fn step(ticket: &str, key: &str, site: &str) -> Option<String> {
  let (payload, shown) = ticket.split_once('.')?;
  if !bool::from(shown.as_bytes().ct_eq(signature(key, payload).as_bytes())) {
    return None;
  }
  let claims: Step = serde_json::from_slice(&b64url_decode(payload).ok()?).ok()?;
  (claims.site == site && now() < claims.expires).then_some(claims.step)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A ticket reads its own step of its own site, under its own key, until it expires.
  #[test]
  fn a_ticket_reads_one_step_of_one_site_until_it_expires() {
    let ticket = issue("k-1", "shop", "one");
    assert_eq!(step(&ticket, "k-1", "shop"), Some("one".to_string()));
    assert_eq!(step(&ticket, "k-1", "bank"), None);
    assert_eq!(step(&ticket, "k-2", "shop"), None);
    assert_eq!(step(&issue_until("k-1", "shop", "one", now()), "k-1", "shop"), None);
    let (_, signed) = ticket.split_once('.').expect("two parts");
    let other = issue("k-1", "shop", "two");
    let (payload, _) = other.split_once('.').expect("two parts");
    assert_eq!(step(&format!("{payload}.{signed}"), "k-1", "shop"), None);
  }
}
