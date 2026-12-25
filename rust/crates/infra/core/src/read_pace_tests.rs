use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::{Pace, hold, reads_of, run_until, wait};

#[test]
fn the_read_count_of_a_volume_is_the_one_on_its_own_line() {
  let stats = " 259       0 nvme0n1 900 3 7000 40 1 2 3 4 0 5 6\n\
               \x20259       1 nvme0n1p1 812 3 6000 39 1 2 3 4 0 5 6\n";
  assert_eq!(reads_of(stats, (259, 1)), Some(812));
  assert_eq!(reads_of(stats, (8, 1)), None);
}

/// The reads a caller that reads once a call makes in ten simulated seconds, at 2,000 a second, while others make
/// `others_per_s` on the same volume.
fn own_reads_in_ten_seconds(others_per_s: f64) -> u64 {
  let start = Instant::now();
  let clock = Cell::new(start);
  let own = Cell::new(0_u64);
  let pace = Mutex::new(Some(Pace::new((0, 0), 2_000.0, 0, start)));
  let elapsed = || clock.get().duration_since(start);
  while elapsed() < Duration::from_secs(10) {
    // One read takes its own time on the disk, so an unheld caller does not loop at one instant.
    clock.set(clock.get() + Duration::from_micros(100));
    own.set(own.get() + 1);
    hold(
      &pace,
      1,
      |_| Ok(own.get() + (others_per_s * elapsed().as_secs_f64()) as u64),
      || clock.get(),
      |sleep| {
        clock.set(clock.get() + sleep);
        true
      },
    );
  }
  own.get()
}

#[test]
fn a_caller_with_no_disk_read_is_not_held_however_busy_the_volume_is() {
  let pace = Mutex::new(Some(Pace::new((0, 0), 2_000.0, 0, Instant::now())));
  hold(&pace, 0, |_| panic!("the volume is not read"), Instant::now, |_| panic!("no sleep"));
}

#[test]
fn a_volume_that_others_keep_over_the_rate_leaves_a_quarter_of_it() {
  let reads = own_reads_in_ten_seconds(2_500.0);
  assert!((4_500..=5_600).contains(&reads), "{reads}");
}

#[test]
fn a_quiet_volume_is_paced_at_the_whole_rate() {
  let reads = own_reads_in_ten_seconds(0.0);
  assert!((18_000..=21_000).contains(&reads), "{reads}");
}

#[test]
fn work_past_its_deadline_is_left_behind_and_its_walk_threads_stop() {
  static READS: AtomicUsize = AtomicUsize::new(0);
  let started = Instant::now();
  let deadline = started + Duration::from_millis(200);
  let cut = run_until(deadline, || {
    let items = vec![(); 1_000];
    crate::parallel_walk::map(&items, |()| {
      std::thread::sleep(Duration::from_millis(5));
      wait();
      READS.fetch_add(1, Ordering::SeqCst);
    });
  });
  assert!(cut.is_none());
  assert!(started.elapsed() < Duration::from_secs(5));
  std::thread::sleep(Duration::from_millis(100));
  let stopped_at = READS.load(Ordering::SeqCst);
  std::thread::sleep(Duration::from_millis(100));
  assert_eq!(READS.load(Ordering::SeqCst), stopped_at);
  assert_eq!(run_until(Instant::now() + Duration::from_secs(5), || 7), Some(7));
}
