//! The `usage_capture_phases` log line: the milliseconds one capture spent in each of its steps, and what listing the
//! run logs asked of the disk.

use std::time::Instant;

/// The step times of one capture. Each step takes the time since the step before it, so the fields cover the capture
/// without gaps. The line is logged on drop, so a capture that fails logs it too.
pub(crate) struct CapturePhases {
  started: Instant,
  last: Instant,
  /// The ledger's open where the capture opens it, the captured signatures and the transaction start.
  pub(crate) open_ms: u64,
  pub(crate) transcripts_ms: Vec<(&'static str, u64)>,
  pub(crate) charliebot_logs_ms: u64,
  pub(crate) run_listing_ms: u64,
  pub(crate) run_listing_stat_calls: u64,
  /// The bytes the listing threads read from disk, zero when the page cache served it all. Absent from the line when
  /// the listing did not run or a thread's `/proc` io was unreadable.
  pub(crate) run_listing_read_bytes: Option<u64>,
  /// The run loop without `run_origins`.
  pub(crate) run_loop_ms: u64,
  pub(crate) run_origins_ms: u64,
  pub(crate) price_fill_ms: u64,
  pub(crate) snapshot_ms: u64,
  /// The commit, and the ledger's close where the capture opened it.
  pub(crate) commit_ms: u64,
}

impl CapturePhases {
  pub(crate) fn start() -> Self {
    let now = Instant::now();
    Self {
      started: now,
      last: now,
      open_ms: 0,
      transcripts_ms: Vec::new(),
      charliebot_logs_ms: 0,
      run_listing_ms: 0,
      run_listing_stat_calls: 0,
      run_listing_read_bytes: None,
      run_loop_ms: 0,
      run_origins_ms: 0,
      price_fill_ms: 0,
      snapshot_ms: 0,
      commit_ms: 0,
    }
  }

  pub(crate) fn finish_batch(&mut self) {
    if self.last == self.started {
      self.open_ms = self.lap();
    } else {
      self.commit_ms = self.lap();
    }
  }

  /// The milliseconds since the previous call, or since the start.
  pub(crate) fn lap(&mut self) -> u64 {
    let now = Instant::now();
    let elapsed = now.duration_since(self.last).as_millis() as u64;
    self.last = now;
    elapsed
  }
}

impl Drop for CapturePhases {
  fn drop(&mut self) {
    if self.last == self.started {
      self.open_ms = self.lap();
    }
    tracing::info!(
      open_ms = self.open_ms,
      transcripts_ms = ?self.transcripts_ms,
      charliebot_logs_ms = self.charliebot_logs_ms,
      run_listing_ms = self.run_listing_ms,
      run_listing_stat_calls = self.run_listing_stat_calls,
      run_listing_read_bytes = self.run_listing_read_bytes,
      run_loop_ms = self.run_loop_ms,
      run_origins_ms = self.run_origins_ms,
      price_fill_ms = self.price_fill_ms,
      snapshot_ms = self.snapshot_ms,
      commit_ms = self.commit_ms,
      total_ms = self.started.elapsed().as_millis() as u64,
      "usage_capture_phases"
    );
  }
}
