//! The usage endpoint's 5xx outage, shared by every Claude login that polls the endpoint. One outage gets one error: the
//! account that sees the outage's first 5xx returns it, and the later 5xx answers stay silent until the endpoint answers
//! without a 5xx.

use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::StatusCode;

/// The outage state of the usage endpoint. It opens at a 5xx answer and closes at the next answer that is not a 5xx.
#[derive(Default)]
pub struct UsageOutage {
  open: AtomicBool,
}

impl UsageOutage {
  /// Records one answer's status. Returns true when the answer opens an outage, which is a 5xx while none is open. Any
  /// other status closes the outage.
  pub fn record(&self, status: StatusCode) -> bool {
    if status.is_server_error() {
      !self.open.swap(true, Ordering::SeqCst)
    } else {
      self.open.store(false, Ordering::SeqCst);
      false
    }
  }
}
