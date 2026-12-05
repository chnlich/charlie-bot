//! The external-usage snapshot a runtime owner reads. The quota panel's feature registers its reader at startup, so the
//! chat page's first screen carries the body `GET /api/ext-usage` answers with, from the same owner.

use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

/// The external-usage snapshot: the annotated providers, or the error body while the panel holds no entry.
pub trait ExtUsageSnapshot: Send + Sync {
  /// The body `GET /api/ext-usage` answers with at `now`.
  fn body(&self, now: UtcDateTime) -> anyhow::Result<Value>;
}
