//! The keyset cursor of the archived session listing, read from the request that names it.

use crate::metadata::UtcDateTime;
use crate::{StoreError, StoreResult};

/// The keyset cursor of an archived page: the `updated_at` and id of the last row the page showed. A request names it
/// as the `before` and `before_id` pair. `parse` reads that pair, so the listing only takes a cursor that parsed.
#[derive(Debug)]
pub struct ArchiveCursor {
  pub(crate) updated_at: UtcDateTime,
  pub(crate) id: String,
}

impl ArchiveCursor {
  /// Read the cursor a request names, or None when it names none. `before` and `before_id` come as one pair, and
  /// `before` must be a timezone-aware ISO timestamp. A cursor that fails either check is an invalid request (400).
  pub fn parse(before: Option<&str>, before_id: Option<&str>) -> StoreResult<Option<Self>> {
    match (before, before_id) {
      (None, None) => Ok(None),
      (Some(before), Some(before_id)) => {
        let updated_at = UtcDateTime::parse(before).map_err(|error| {
          StoreError::invalid(format!("before is not a valid ISO timestamp: {error}"))
        })?;
        if !has_timezone(before) {
          return Err(StoreError::invalid("before must be a timezone-aware ISO timestamp"));
        }
        Ok(Some(Self { updated_at, id: before_id.to_string() }))
      }
      _ => Err(StoreError::invalid("before and before_id form one cursor: pass both or neither")),
    }
  }
}

fn has_timezone(value: &str) -> bool {
  let time = value.split_once('T').map_or("", |(_, time)| time);
  time.ends_with('Z') || time.contains('+') || time.rfind('-').is_some()
}
