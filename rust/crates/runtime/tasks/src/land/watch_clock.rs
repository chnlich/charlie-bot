//! The CI clock of a landing's watch: the rate-limited reads that the watch waits out, and the time that a required
//! check waits for a runner.
//!
//! The watch bounds the CI wait from the push: a required check with no run past `NOT_STARTED_SECS`, or a check still
//! unsettled past `TIMEOUT_SECS`, ends it. The clock counts the wall time since the push, less the time that the watch
//! leaves out, and it counts each second once however many of the spans below cover it.
//!
//! A rate-limited read says nothing about the CI, so the clock does not count the time that a limit holds the reads. A
//! read that GitHub's rate limit refuses is the `RateLimited` error: the watch waits for the reset that GitHub names,
//! on this clock, and then makes its pass again. The total time that rate limits may hold one watch is bounded by
//! `RATE_LIMIT_WAIT`, one primary quota window: a reset beyond that allowance ends the watch with `reason`.
//!
//! A required check that is queued waits for a runner, which is not CI time either. Each required check run, and each
//! run of a job that a required check `needs`, leaves out its queue span: from its queue time to its runner start, or,
//! while it still waits, to the read that last saw it queued. `WatchClock::note` records the spans, and the CI time
//! can be read only with the `Noted` that it returns, so no watch reads the time without its latest runs counted. A
//! watch whose bound is not `TIMEOUT_SECS` is a foreground call that must end in time, and it counts queue time.
//! A queued span covers only the time up to the last read that saw it, so the time after
//! that read counts as CI time, and a walk that stops reading a commit does not freeze the clock. The spans come from
//! GitHub's data, so a restarted watch that reads the same runs leaves out the same spans; the rate-limit waits, and the
//! spans of runs that a rerun replaced, are not read back on a restart. While a required check still waits, the seconds in which some required check waits total at
//! most `QUEUE_WAIT`; past that the watch ends with `QueueExpired`, since the checks never got a runner. Once every
//! check has its runner, a passed `QUEUE_WAIT` ends no watch, so the conclusion of each check decides the landing as
//! usual: queued time changes no conclusion, and a red required check still ends the landing `ci-failed`.

use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::time::Duration;

use anyhow::Context as _;
use charliebot_core::text_repr::string_field;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::Instant;

use super::ci_gate::{
  Expectation, NO_CHECK_RUN, ObservedRun, PagedRead, QUEUE_WAIT, RATE_LIMIT_WAIT, RunsRead,
  TIMEOUT_SECS,
};

/// A read that GitHub's rate limit refused. The read may be made again at `reset`, an epoch second.
#[derive(Debug)]
pub(crate) struct RateLimited {
  /// The read the limit holds, as a noun phrase such as "the checks of <sha>".
  read: String,
  /// The epoch second at which the limit lifts.
  pub(crate) reset: i64,
  /// The instant at which the limit lifts, as an RFC 3339 time.
  at: String,
}

impl RateLimited {
  /// The refusal of `read` that a limit holds until `reset`, an epoch second.
  pub(crate) fn new(read: String, reset: i64) -> anyhow::Result<Self> {
    let at = until(reset)?;
    Ok(Self { read, reset, at })
  }
}

impl Display for RateLimited {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    write!(f, "GitHub's rate limit holds {} until {}", self.read, self.at)
  }
}

impl std::error::Error for RateLimited {}

/// A watch whose required checks spent more than `QUEUE_WAIT` in the queue while one of them still waits for a runner.
#[derive(Debug)]
pub(crate) struct QueueExpired {
  /// The `name (event) of commit` of each check that is still queued, sorted; never empty.
  queued: Vec<String>,
  /// The seconds during which some required check of the watch waited for a runner.
  waited: i64,
}

impl Display for QueueExpired {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    let tail = format!(
      "{} s for runners in total, past the {} s the watch allows",
      self.waited,
      QUEUE_WAIT.as_secs()
    );
    write!(f, "{} never got a runner: they waited {tail}", self.queued.join(", "))
  }
}

impl std::error::Error for QueueExpired {}

/// Proof that a watch counted the runs it read, which `WatchClock::ci_elapsed` takes.
#[derive(Clone, Copy)]
pub(crate) struct Noted(());

/// The queue span of one check run: its queue time to its runner start, or, while it still waits, to the
/// read that saw it queued.
struct QueueSpan {
  /// The check as `name (event) of commit`, which a watch that expires names.
  label: String,
  /// The queue time: the job's `created_at` once the check has started, its `started_at` while it is queued.
  start: OffsetDateTime,
  /// The runner start; `None` while the check is still queued.
  end: Option<OffsetDateTime>,
  /// The read that saw the check. A span that is still queued is left out up to this read.
  read: OffsetDateTime,
}

/// The check runs of `commit` from a read of them, or the `RateLimited` error that a rate limit on the read is.
pub(crate) fn runs_of(read: RunsRead, commit: &str) -> anyhow::Result<Vec<ObservedRun>> {
  match read {
    RunsRead::Runs(runs) => Ok(runs),
    RunsRead::RateLimited { reset } => {
      Err(RateLimited::new(format!("the checks of {commit}"), reset)?.into())
    }
  }
}

/// Sleeps until `check_poll` has passed since `round` began, so the rounds of a check wait start one `check_poll` apart.
/// A round that runs longer than the interval is followed at once.
pub(crate) async fn sleep_to_next_check(check_poll: Duration, round: Instant) {
  tokio::time::sleep(check_poll.saturating_sub(round.elapsed())).await;
}

/// The CI clock of one watch: its push time, the rate-limit waits it made, the queue spans of the check runs it
/// waits on, the queue times of the jobs it has read, and the poll cadence.
pub(crate) struct WatchClock {
  pushed_at: OffsetDateTime,
  /// Each rate-limit wait, as the instant it began and its length.
  waits: Vec<(OffsetDateTime, Duration)>,
  /// The queue span of each check run that waits or waited for a runner, by commit and check run id. A read replaces a
  /// commit's open spans and keeps its closed ones, so a rerun does not count its predecessor's queue time.
  spans: HashMap<(String, i64), QueueSpan>,
  /// The queue time of each job, `created_at`, by job id, which is its check run id. A job's queue time never changes.
  created: HashMap<i64, OffsetDateTime>,
  poll: Duration,
  leaves_out_queue: bool,
}

impl WatchClock {
  /// A clock that counts from `pushed_at`, an RFC 3339 push time, and waits at least one `poll` on each rate limit.
  /// It leaves queue time out when the watch's bound `limit_secs` is `TIMEOUT_SECS`.
  pub(crate) fn start(pushed_at: &str, poll: Duration, limit_secs: i64) -> anyhow::Result<Self> {
    Ok(Self {
      pushed_at: parse_time(pushed_at)?,
      waits: Vec::new(),
      spans: HashMap::new(),
      created: HashMap::new(),
      poll,
      leaves_out_queue: limit_secs == TIMEOUT_SECS,
    })
  }

  /// The whole seconds of CI time since the push: the wall time less the seconds that rate limits held the reads and
  /// that a required check waited for a runner.
  pub(crate) fn ci_elapsed(&self, _noted: Noted) -> i64 {
    self.ci_elapsed_at(OffsetDateTime::now_utc())
  }

  /// The CI time at `now`: the wall time since the push less the seconds that `left_out` covers by then.
  fn ci_elapsed_at(&self, now: OffsetDateTime) -> i64 {
    (now - self.pushed_at).whole_seconds() - self.left_out(now)
  }

  /// The seconds of wall time since the push that the rate-limit waits and the queue spans cover, each second once.
  fn left_out(&self, now: OffsetDateTime) -> i64 {
    let waits = self
      .waits
      .iter()
      .map(|(start, wait)| (*start, *start + time::Duration::seconds_f64(wait.as_secs_f64())));
    let queued = self.spans.values().map(|span| (span.start, span.end.unwrap_or(span.read)));
    union_secs(waits.chain(queued).collect(), self.pushed_at, now)
  }

  /// The seconds during which some required check of the watch waited for a runner, each second once.
  fn queued_secs(&self, now: OffsetDateTime) -> i64 {
    let queued =
      self.spans.values().map(|span| (span.start, span.end.unwrap_or(span.read))).collect();
    union_secs(queued, self.pushed_at, now)
  }

  /// The rate-limit time that the waits have held so far.
  fn limited(&self) -> Duration {
    self.waits.iter().map(|(_, wait)| *wait).sum()
  }

  /// Plans the wait for a rate limit that holds a read until `reset`, an epoch second, and counts the wait as
  /// rate-limited time. The wait runs to the reset, and lasts at least one poll. `None` when the wait would take the
  /// rate-limited time past `RATE_LIMIT_WAIT`; nothing is counted then.
  pub(crate) fn plan(&mut self, reset: i64) -> Option<Duration> {
    let now = OffsetDateTime::now_utc();
    let until_reset = (reset - now.unix_timestamp()).max(0);
    let wait = Duration::from_secs(
      u64::try_from(until_reset).expect("a clamped second count is not negative"),
    )
    .max(self.poll);
    if self.limited() + wait > RATE_LIMIT_WAIT {
      return None;
    }
    self.waits.push((now, wait));
    Some(wait)
  }

  /// Waits out a rate limit that holds a read until `reset`. `false` when the watch's allowance cannot cover the wait.
  pub(crate) async fn wait_out(&mut self, reset: i64) -> bool {
    match self.plan(reset) {
      Some(wait) => {
        let at = until(reset).expect("a reset within the allowance is a representable time");
        eprintln!("{}", wait_notice("this watch's reads", wait, &at));
        tokio::time::sleep(wait).await;
        true
      }
      None => false,
    }
  }

  /// Records the queue spans of `sha`'s check runs that hold a required check up, as `runs` read them now. Fails with
  /// `QueueExpired` once the queued time of the watch passes `QUEUE_WAIT` while a check still waits for a runner; a
  /// check that has its runner is read as usual. A repeated read of the same runs changes nothing.
  ///
  /// A queued check's span starts at its `started_at`, which GitHub sets to the queue time while the check waits, and
  /// it is open until this read; a later read that sees the check started closes it at its runner start, and a read
  /// that no longer lists an open span drops it. A check that has started ran from its job's `created_at`, the queue
  /// time, to its `started_at`, the runner start. A check that started at or before the push waited outside the
  /// watch, so it needs no span and no job read. A job with no check run has no span either: its wait for a
  /// concurrency turn is CI time, which `TIMEOUT_SECS` bounds.
  pub(crate) async fn note<F, Fut>(
    &mut self,
    read_jobs: F,
    expectation: &Expectation,
    sha: &str,
    runs: &[ObservedRun],
  ) -> anyhow::Result<Noted>
  where
    F: Fn(String) -> Fut,
    Fut: Future<Output = anyhow::Result<PagedRead>>,
  {
    if !self.leaves_out_queue {
      return Ok(Noted(()));
    }
    let read = OffsetDateTime::now_utc();
    self.spans.retain(|(held, _), span| held != sha || span.end.is_some());
    for run in runs.iter().filter(|run| expectation.waits_for_runner(run) && run.id != NO_CHECK_RUN)
    {
      let started = run
        .started_at
        .as_deref()
        .with_context(|| format!("{} of {sha} has no start time", run.name))?;
      let started = parse_time(started)?;
      let span = if run.queued {
        Some((started, None))
      } else if started > self.pushed_at {
        let Some(jobs_url) = run.jobs_url.as_deref() else {
          anyhow::bail!("{} of {sha} joins no workflow run", run.name);
        };
        Some((self.queued_at(&read_jobs, jobs_url, run).await?, Some(started)))
      } else {
        None
      };
      if let Some((start, end)) = span {
        let span = QueueSpan { label: span_label(run, sha), start, end, read };
        self.spans.insert((sha.to_string(), run.id), span);
      }
    }
    let now = OffsetDateTime::now_utc();
    let waited = self.queued_secs(now);
    let bound = i64::try_from(QUEUE_WAIT.as_secs()).expect("the queue bound fits an i64");
    let mut queued: Vec<String> = self
      .spans
      .values()
      .filter(|span| span.end.is_none())
      .map(|span| span.label.clone())
      .collect();
    if waited > bound && !queued.is_empty() {
      queued.sort();
      return Err(QueueExpired { queued, waited }.into());
    }
    Ok(Noted(()))
  }

  /// The queue time of the job of `run` in the workflow run at `jobs_url`. The jobs are read when the watch has not
  /// seen the job yet, and a job that the read lacks is an error.
  async fn queued_at<F, Fut>(
    &mut self,
    read_jobs: &F,
    jobs_url: &str,
    run: &ObservedRun,
  ) -> anyhow::Result<OffsetDateTime>
  where
    F: Fn(String) -> Fut,
    Fut: Future<Output = anyhow::Result<PagedRead>>,
  {
    if let Some(at) = self.created.get(&run.id) {
      return Ok(*at);
    }
    let jobs = match read_jobs(jobs_url.to_string()).await? {
      PagedRead::Items(items) => items,
      PagedRead::RateLimited { reset } => {
        return Err(RateLimited::new("the jobs of a workflow run".to_string(), reset)?.into());
      }
    };
    for job in &jobs {
      let id =
        job.get("id").and_then(Value::as_i64).context("a job of a workflow run has no id")?;
      let at =
        string_field(job, "created_at").with_context(|| format!("job {id} has no created_at"))?;
      self.created.insert(id, parse_time(&at)?);
    }
    self
      .created
      .get(&run.id)
      .copied()
      .with_context(|| format!("job {} is not among the jobs at {jobs_url}", run.name))
  }
}

/// The total seconds that `spans` cover within [`from`, `to`], each second once however many spans cover it.
fn union_secs(
  mut spans: Vec<(OffsetDateTime, OffsetDateTime)>,
  from: OffsetDateTime,
  to: OffsetDateTime,
) -> i64 {
  spans.sort_by_key(|(start, _)| *start);
  let mut covered = from;
  let mut total = 0;
  for (start, end) in spans {
    let end = end.min(to);
    let start = start.max(covered);
    if end > start {
      total += (end - start).whole_seconds();
      covered = end;
    }
  }
  total
}

/// The check of `run` on `sha` as a queue span names it.
fn span_label(run: &ObservedRun, sha: &str) -> String {
  let short = sha.get(..12).unwrap_or(sha);
  format!("{} ({}) of {short}", run.name, run.event.as_deref().unwrap_or_default())
}

/// The instant of an RFC 3339 time, such as a push time or a GitHub timestamp.
pub(crate) fn parse_time(text: &str) -> anyhow::Result<OffsetDateTime> {
  OffsetDateTime::parse(text, &Rfc3339)
    .map_err(|error| anyhow::anyhow!("{text} is not RFC 3339: {error}"))
}

/// The rate-limited time that one landing step's own reads may wait in total. A step that makes a read outside a watch,
/// such as a PR read before the turn, waits out a limit on it the way a watch does, within `RATE_LIMIT_WAIT`.
#[derive(Default)]
pub(crate) struct ReadWait {
  waited: Duration,
}

impl ReadWait {
  /// Waits until the rate limit that holds `read` lifts at `reset`, an epoch second, and at least one second on. The
  /// `RateLimited` error when the waits so far with this one would pass `RATE_LIMIT_WAIT`.
  pub(crate) async fn wait_out(&mut self, read: &str, reset: i64) -> anyhow::Result<()> {
    let wait = time_to(reset);
    if self.waited + wait > RATE_LIMIT_WAIT {
      return Err(RateLimited::new(read.to_string(), reset)?.into());
    }
    self.waited += wait;
    eprintln!("{}", wait_notice(read, wait, &until(reset)?));
    tokio::time::sleep(wait).await;
    Ok(())
  }
}

/// The time from now to `reset`, an epoch second, and at least one second.
pub(crate) fn time_to(reset: i64) -> Duration {
  Duration::from_secs(reset.saturating_sub(now_secs()).max(1).unsigned_abs())
}

/// The line that announces a rate-limit wait: the read the limit holds, the wait, and the RFC 3339 reset time `at`.
pub(crate) fn wait_notice(read: &str, wait: Duration, at: &str) -> String {
  format!("waiting {}s for GitHub's rate limit on {read}, which resets at {at}", wait.as_secs())
}

/// The epoch second that a rate-limit wait reads as now. A test that pauses tokio time with `pause_clock_at` reads that
/// clock, so a wait and the reset it waits for are measured on one clock.
fn now_secs() -> i64 {
  #[cfg(test)]
  {
    if let Some((epoch, started)) = PAUSED_CLOCK.with(std::cell::Cell::get) {
      return epoch
        + i64::try_from(started.elapsed().as_secs())
          .expect("a paused test clock runs fewer than i64 seconds");
    }
  }
  OffsetDateTime::now_utc().unix_timestamp()
}

// The epoch second at which the paused clock started, and the tokio instant at which it started. The `PausedClock`
// that `pause_clock_at` returns clears it when the test ends.
#[cfg(test)]
thread_local! {
  static PAUSED_CLOCK: std::cell::Cell<Option<(i64, tokio::time::Instant)>> = const { std::cell::Cell::new(None) };
}

/// Starts the test clock at `epoch`, an epoch second, on the tokio clock. A test holds the returned guard until it
/// ends, and runs under `#[tokio::test(start_paused = true)]`, so each wait takes no real time.
#[cfg(test)]
pub(crate) fn pause_clock_at(epoch: i64) -> PausedClock {
  PAUSED_CLOCK.with(|clock| clock.set(Some((epoch, tokio::time::Instant::now()))));
  PausedClock
}

/// Holds the test clock from `pause_clock_at`. Dropping it stops the clock, so a later test on the same thread reads
/// the real time.
#[cfg(test)]
pub(crate) struct PausedClock;

#[cfg(test)]
impl Drop for PausedClock {
  fn drop(&mut self) {
    PAUSED_CLOCK.with(|clock| clock.set(None));
  }
}

/// The RFC 3339 time at which the rate limit that GitHub named by `reset`, an epoch second, lifts.
pub(crate) fn until(reset: i64) -> anyhow::Result<String> {
  Ok(OffsetDateTime::from_unix_timestamp(reset)?.format(&Rfc3339)?)
}

/// The reason a watch gives when the rate limit that holds a read is past its allowance.
pub(crate) fn reason(limited: &RateLimited) -> String {
  format!("{limited}, past the {} s the watch allows", RATE_LIMIT_WAIT.as_secs())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The RFC 3339 time `secs` seconds before now.
  fn seconds_ago(secs: i64) -> String {
    (OffsetDateTime::now_utc() - time::Duration::seconds(secs))
      .format(&Rfc3339)
      .expect("the time formats")
  }

  /// The instant `secs` seconds after the epoch.
  fn at(secs: i64) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs)
  }

  #[test]
  fn a_limit_is_waited_out_to_its_reset_and_left_out_of_the_ci_time() {
    let mut clock = WatchClock::start(&seconds_ago(100), Duration::from_millis(5), TIMEOUT_SECS)
      .expect("the push time parses");
    let wait = clock
      .plan(OffsetDateTime::now_utc().unix_timestamp() + 30)
      .expect("30 s is within the allowance");
    assert!((Duration::from_secs(29)..=Duration::from_secs(30)).contains(&wait), "{wait:?}");
    let (start, _) = clock.waits[0];
    let end = start + time::Duration::seconds_f64(wait.as_secs_f64());
    // Nothing is left out before the wait starts: the CI time is the 100 s since the push.
    assert!((99..=101).contains(&clock.ci_elapsed_at(start)), "{}", clock.ci_elapsed_at(start));
    // At the wait's end the wall time is 30 s longer and the 30 s are left out, so the CI time is still 100 s.
    assert!((99..=101).contains(&clock.ci_elapsed_at(end)), "{}", clock.ci_elapsed_at(end));
  }

  #[test]
  fn a_limit_past_the_allowance_is_not_waited_for_and_counts_nothing() {
    let mut clock = WatchClock::start(&seconds_ago(100), Duration::from_millis(5), TIMEOUT_SECS)
      .expect("the push time parses");
    let far = OffsetDateTime::now_utc().unix_timestamp() + 7200;
    assert_eq!(clock.plan(far), None);
    assert!(
      clock.plan(OffsetDateTime::now_utc().unix_timestamp() + 60).is_some(),
      "nothing was counted"
    );
  }

  #[test]
  fn overlapping_spans_count_each_second_once() {
    let spans = vec![(at(0), at(100)), (at(50), at(150)), (at(400), at(500))];
    assert_eq!(union_secs(spans, at(0), at(1000)), 250);
  }

  #[test]
  fn a_span_is_clipped_to_the_watch() {
    let spans = vec![(at(-100), at(50)), (at(900), at(2000))];
    assert_eq!(union_secs(spans, at(0), at(1000)), 150);
  }

  #[test]
  fn a_rate_limit_inside_a_queue_span_is_left_out_once() {
    let now = OffsetDateTime::now_utc();
    let mut clock = WatchClock::start(&seconds_ago(300), Duration::from_millis(5), TIMEOUT_SECS)
      .expect("the push time parses");
    clock.waits.push((now - time::Duration::seconds(200), Duration::from_secs(60)));
    let start = now - time::Duration::seconds(200);
    let label = String::from("Build (push) of sha");
    let span = QueueSpan { label, start, end: None, read: now };
    clock.spans.insert((String::from("sha"), 1), span);
    // 300 s of wall time, of which the queue span covers 200 s and the wait lies inside it: 100 s of CI time.
    let elapsed = clock.ci_elapsed(Noted(()));
    assert!((99..=101).contains(&elapsed), "{elapsed}");
  }

  #[test]
  fn a_queued_span_that_no_later_read_sees_counts_its_queue_time_from_its_read() {
    let mut clock = WatchClock {
      pushed_at: at(0),
      waits: Vec::new(),
      spans: HashMap::new(),
      created: HashMap::new(),
      poll: Duration::from_millis(5),
      leaves_out_queue: true,
    };
    let label = String::from("Build (push) of sha");
    let span = QueueSpan { label, start: at(100), end: None, read: at(200) };
    clock.spans.insert((String::from("sha"), 1), span);
    // Queued from 100 s to its read at 200 s: at 300 s, 200 s of the 300 s are CI time.
    assert_eq!(clock.ci_elapsed_at(at(300)), 200);
    // No read sees the span after 200 s, so the 800 s after that read count: 900 s of CI time at 1000 s.
    assert_eq!(clock.ci_elapsed_at(at(1000)), 900);
  }

  #[test]
  fn a_wait_notice_names_the_read_the_wait_and_the_reset_time() {
    let at = until(1_800_000_000).expect("the reset is a time");
    let line = wait_notice("the checks of abc", Duration::from_secs(90), &at);
    for part in ["the checks of abc", "90s", "2027-01-15T08:00:00Z"] {
      assert!(line.contains(part), "{line}");
    }
  }

  #[tokio::test]
  async fn a_read_wait_past_the_allowance_is_the_rate_limit_error_with_its_reset() {
    let mut waits = ReadWait::default();
    let reset = OffsetDateTime::now_utc().unix_timestamp() + 2 * RATE_LIMIT_WAIT.as_secs() as i64;
    let error =
      waits.wait_out("the checks of abc", reset).await.expect_err("the wait is past the allowance");
    let limited = error.downcast::<RateLimited>().expect("the error is the rate limit");
    assert_eq!(limited.reset, reset);
  }
}
