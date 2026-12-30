//! The validated patch of one status set: the marks and status items the set names. `status.rs`
//! parses a set into it, and the `shorthand-glossed` gate reads it. It depends only on the record's field keys, so the
//! gate can read it without importing the status module.

use crate::metadata::WaitingItem;
use crate::status_record::{
  GOAL_FIELD, KEEP_IMPROVING, NOW_FIELD, QUOTA_PACED, REMAINING_FIELD, WAITING_FIELD,
};

/// The validated `StatusPatch`. An item the object leaves out is `None`; an item it names is `Some`, and a null goal
/// or now is `Some(None)`, which clears the stored value.
#[derive(Clone, Debug)]
pub struct StatusPatch {
  pub(crate) keep_improving: Option<bool>,
  pub(crate) quota_paced: Option<bool>,
  pub(crate) goal: Option<Option<String>>,
  pub(crate) now: Option<Option<String>>,
  pub(crate) waiting: Option<Vec<WaitingItem>>,
  pub(crate) remaining: Option<Vec<String>>,
}

impl StatusPatch {
  /// The items the patch names, in `ITEMS` order.
  pub(crate) fn named(&self) -> Vec<&'static str> {
    let mut named = Vec::new();
    if self.goal.is_some() {
      named.push(GOAL_FIELD);
    }
    if self.now.is_some() {
      named.push(NOW_FIELD);
    }
    if self.waiting.is_some() {
      named.push(WAITING_FIELD);
    }
    if self.remaining.is_some() {
      named.push(REMAINING_FIELD);
    }
    if self.keep_improving.is_some() {
      named.push(KEEP_IMPROVING);
    }
    if self.quota_paced.is_some() {
      named.push(QUOTA_PACED);
    }
    named
  }
}
