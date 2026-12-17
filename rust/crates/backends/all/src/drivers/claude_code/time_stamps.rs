//! Converts the timestamps a Claude payload carries into the store's UTC time.

use charliebot_store::metadata::UtcDateTime;
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

/// The UTC time of a payload's Unix-seconds reading, its fraction kept.
pub(super) fn unix_seconds(value: f64) -> UtcDateTime {
  let seconds = value.floor() as i64;
  let nanos = ((value - seconds as f64) * 1_000_000_000.0) as i64;
  let datetime = OffsetDateTime::from_unix_timestamp(seconds)
    .expect("rate-limit reset timestamp is in range")
    + Duration::nanoseconds(nanos);
  to_utc_datetime(datetime)
}

/// The store's UTC time of an offset datetime, as the RFC3339 text round-trip `UtcDateTime` parses back.
pub(super) fn to_utc_datetime(value: OffsetDateTime) -> UtcDateTime {
  let text = value.format(&Rfc3339).expect("UTC timestamps format as RFC3339");
  UtcDateTime::parse(&text).expect("RFC3339 timestamps parse")
}
