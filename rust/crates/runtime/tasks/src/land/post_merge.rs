//! The CI verdict of a landing that writes main first.
//!
//! A queued landing pushes the reviewed commit to main, releases the turn, and then observes the commit's CI here.
//! The observation waits until each required check has a run for every event its workflow declares and every such run
//! has concluded. It judges the red runs: a failing test is inherited when the parent commit (the main tip the write
//! replaced, `base_before`) failed the same check under the same test; every other failure is new, and a check that
//! names no test is new too. A parent that is the chain's previous write inherits nothing (`inherits_parent`). The
//! landing is `ci-failed` when a new failure exists and `landed` otherwise.
//! `new_failures` reads the same judgment back from GitHub, so a landing record never stores a second copy of it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use super::ci_gate::{self, NOT_STARTED_SECS, ObservedRun, TIMEOUT_SECS, WorkflowJobs, elapsed_secs, is_green};
use super::junit::{self, TestId};
use super::record::{
  LandingRecord, NewFailure, QueueEnd, STATE_CI_FAILED, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_LANDED,
  STATE_LANDING_ERROR, STATE_WAITING, read_landing_record, write_queued_record,
};
use super::shared::{GIT_READ_TIMEOUT, LandRemote, TaskLanding, workflow_files_at};
use crate::git;
use crate::github_api::run_gh;
use crate::land_queue::{self, Cadence};

/// The file at the repository root that names the required checks, one job name per line.
const REQUIRED_CHECKS_FILE: &str = "dev/required-checks.txt";
/// The artifact that a job uploads its JUnit report as: the job's name and this suffix.
const JUNIT_SUFFIX: &str = "-junit";
/// The events a required check must have run on the commit: the two that land a commit's CI.
const LANDING_EVENTS: [&str; 2] = ["push", "pull_request"];

/// The required check names at `sha`: the lines of dev/required-checks.txt there, without blanks and `#` comments.
pub(crate) async fn required_checks(worktree: &Path, sha: &str) -> anyhow::Result<Vec<String>> {
  let spec = format!("{sha}:{REQUIRED_CHECKS_FILE}");
  let (ok, text, err) = git::git_stdout(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("{sha} holds no {REQUIRED_CHECKS_FILE}: {}", err.trim());
  }
  let names = parse_required_checks(&text);
  if names.is_empty() {
    anyhow::bail!("{REQUIRED_CHECKS_FILE} at {sha} names no check");
  }
  Ok(names)
}

/// The check names in the text of dev/required-checks.txt: its lines without blanks and `#` comments.
pub(crate) fn parse_required_checks(text: &str) -> Vec<String> {
  text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_string).collect()
}

/// The events each required check must have run on: the push and pull_request events of the workflows that declare its
/// job.
pub(crate) struct Expectation {
  events: BTreeMap<String, BTreeSet<String>>,
}

impl Expectation {
  pub(crate) fn of(required: &[String], workflows: &[WorkflowJobs]) -> anyhow::Result<Self> {
    let mut events = BTreeMap::new();
    for name in required {
      let set: BTreeSet<String> = workflows
        .iter()
        .filter(|workflow| workflow.jobs.contains(name))
        .flat_map(|workflow| workflow.events.iter())
        .filter(|event| LANDING_EVENTS.contains(&event.as_str()))
        .cloned()
        .collect();
      if set.is_empty() {
        anyhow::bail!("required check {name} is the job of no push or pull_request workflow");
      }
      events.insert(name.clone(), set);
    }
    Ok(Self { events })
  }

  /// Whether a run is one that the required checks expect: a required check's name on an expected event.
  fn expects(&self, run: &ObservedRun) -> bool {
    run.event.as_ref().is_some_and(|event| self.events.get(&run.name).is_some_and(|set| set.contains(event)))
  }

  /// The `name (event)` pairs that no run of `runs` holds yet.
  pub(crate) fn missing(&self, runs: &[ObservedRun]) -> Vec<String> {
    let mut missing = Vec::new();
    for (name, set) in &self.events {
      for event in set {
        if !runs.iter().any(|run| &run.name == name && run.event.as_deref() == Some(event.as_str())) {
          missing.push(format!("{name} ({event})"));
        }
      }
    }
    missing
  }

  /// Whether an expected run has not concluded.
  fn running(&self, runs: &[ObservedRun]) -> bool {
    runs.iter().any(|run| self.expects(run) && run.conclusion.is_none())
  }

  /// The expected runs that concluded without a passing conclusion.
  fn red<'a>(&self, runs: &'a [ObservedRun]) -> Vec<&'a ObservedRun> {
    runs
      .iter()
      .filter(|run| self.expects(run) && run.conclusion.as_deref().is_some_and(|conclusion| !is_green(conclusion)))
      .collect()
  }
}

/// Observes the CI of the commit that a queued landing has just written to main, and returns the landing record it
/// ends with: `landed`, `ci-failed`, `ci-not-started` or `ci-timeout`. `written` is the record the write left:
/// `waiting`, with `sha`, `base_before` and `pushed_at` set. The bounds count from `pushed_at`.
pub(crate) async fn observe<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  cadence: Cadence,
) -> anyhow::Result<LandingRecord> {
  let sha = written.sha.clone();
  let base = written.base_before.clone().context("a record written to main names no base before the write")?;
  let pushed_at = written.pushed_at.clone().context("a record written to main names no push time")?;
  let expectation = expectation_at(ctx, &sha).await?;
  let inherits = inherits_parent(&written);
  let mut last = Vec::new();
  let head = loop {
    let elapsed = elapsed_secs(&pushed_at)?;
    if let Some(runs) = remote.observed_runs(ctx, &sha).await? {
      let missing = expectation.missing(&runs);
      if missing.is_empty() && !expectation.running(&runs) {
        break runs;
      }
      if !missing.is_empty() && elapsed > NOT_STARTED_SECS {
        return Ok(with_checks(written, STATE_CI_NOT_STARTED, &runs));
      }
      last = runs;
    }
    if elapsed > TIMEOUT_SECS {
      return Ok(with_checks(written, STATE_CI_TIMEOUT, &last));
    }
    tokio::time::sleep(cadence.poll).await;
  };
  let parent = loop {
    let elapsed = elapsed_secs(&pushed_at)?;
    if let Some(runs) = remote.observed_runs(ctx, &base).await?
      && !expectation.running(&runs)
    {
      break runs;
    }
    if elapsed > TIMEOUT_SECS {
      return Ok(with_checks(written, STATE_CI_TIMEOUT, &head));
    }
    tokio::time::sleep(cadence.poll).await;
  };
  let new_failures = judge(remote, ctx, &expectation, &head, &parent, inherits).await?;
  let state = if new_failures.is_empty() { STATE_LANDED } else { STATE_CI_FAILED };
  Ok(with_checks(written, state, &head))
}

/// Whether the head inherits the failures of its parent. A parent that is the chain's previous write does not: that
/// write is the red commit this landing's head answers, so a failure the head still has under the same test is new.
/// Any other parent, and a chain with no previous write, leaves the inheritance to the test names.
fn inherits_parent(record: &LandingRecord) -> bool {
  record.prior_write.is_none() || record.prior_write != record.base_before
}

/// Checks, before a commit is written to main, that its required checks can be read at the commit: the required list
/// names checks, and each one is the job of a push or pull_request workflow. The observation after the write reads the
/// same things, so a failure here refuses the write. A repository without the CI gate has no required checks to read.
pub(crate) async fn check_before_write(ctx: &TaskLanding, sha: &str, gated: bool) -> anyhow::Result<()> {
  if !gated {
    return Ok(());
  }
  expectation_at(ctx, sha).await.map(|_| ())
}

/// The `landing-error` record of a landing that stopped on the commit of `template`, with its cause named. The record
/// holds no queue entry: the queued command released its own, or names in `error` why it could not.
pub(crate) fn errored(template: LandingRecord, error: &anyhow::Error) -> LandingRecord {
  LandingRecord {
    state: STATE_LANDING_ERROR.to_string(),
    error: Some(format!("{error:#}")),
    queue_ref: None,
    ..template
  }
}

/// The verdict of `observe`, or the `landing-error` record of an observation that failed after the write. The commit is
/// on main either way, and the record names the cause, so it never stays `waiting`.
pub(crate) async fn observe_or_error<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  written: LandingRecord,
  cadence: Cadence,
) -> LandingRecord {
  let sha = written.sha.clone();
  match observe(remote, ctx, written.clone(), cadence).await {
    Ok(record) => record,
    Err(error) => {
      let cause = format!("{error:#}");
      tracing::error!(target: "charliebot_tasks", sha = %sha, cause = %cause, "land_observe_failed");
      errored(written, &error)
    }
  }
}

/// The end of a queued command, once its claim is released. `named` is the sha that the command's record names: the
/// queued head before the command writes main, the written commit after it. An error ends that `waiting` record as
/// `landing-error` with its cause, so no record stays `waiting` once the command ends. A landing that failed before its
/// write keeps its error as the command's end. One that failed after its write, while main holds the commit, ends as
/// its record. A record that a newer call replaced, and an end that is not an error, keep their end.
pub(crate) fn end_queued(ctx: &TaskLanding, named: &str, end: anyhow::Result<QueueEnd>) -> anyhow::Result<QueueEnd> {
  let Err(error) = &end else {
    return end;
  };
  let Some(record) = read_landing_record(&ctx.session_dir)? else {
    return end;
  };
  if record.state != STATE_WAITING || record.sha != named {
    return end;
  }
  let cause = format!("{error:#}");
  tracing::error!(target: "charliebot_tasks", sha = %named, cause = %cause, "land_queued_command_ended_in_error");
  let written = record.pushed_at.is_some();
  let record = errored(record, error);
  if !write_queued_record(&ctx.session_dir, named, &record)? {
    return Ok(QueueEnd::Superseded);
  }
  if written { Ok(QueueEnd::Record(Box::new(record))) } else { end }
}

/// The new failures of a `ci-failed` record, read back from GitHub: the judgment `observe` made, over the runs that the
/// record's commit and its parent hold now. It fails while an expected run of either commit is missing or running.
pub(crate) async fn new_failures_of<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: &LandingRecord,
) -> anyhow::Result<Vec<NewFailure>> {
  let base = record.base_before.as_deref().context("the record names no base before its write")?;
  let expectation = expectation_at(ctx, &record.sha).await?;
  let head = remote
    .observed_runs(ctx, &record.sha)
    .await?
    .context("the primary rate limit is spent; read the record again after it resets")?;
  let parent = remote
    .observed_runs(ctx, base)
    .await?
    .context("the primary rate limit is spent; read the record again after it resets")?;
  if !expectation.missing(&head).is_empty() || expectation.running(&head) {
    anyhow::bail!("the CI of {} is not complete; read the record again when it settles", record.sha);
  }
  if expectation.running(&parent) {
    anyhow::bail!("the CI of {base} is still running; read the record again when it settles");
  }
  judge(remote, ctx, &expectation, &head, &parent, inherits_parent(record)).await
}

/// The verdict a repeat `land` call returns for a head that main already holds: the record of its write. A `ci-failed`
/// record also reads its new failures back. A `waiting` record stands while the queued command that observes the commit
/// is pending; once that command has ended without a verdict, the call fails rather than write the head again. A queued
/// command is registered under the head it was armed for, `armed` (the local head), which a squash replaced by the
/// record's sha, so either sha names the command.
pub(crate) async fn written_verdict<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  record: &LandingRecord,
  armed: &str,
) -> anyhow::Result<LandingRecord> {
  match record.state.as_str() {
    STATE_CI_FAILED => {
      let new_failures = new_failures_of(remote, ctx, record).await?;
      Ok(LandingRecord { new_failures: Some(new_failures), ..record.clone() })
    }
    STATE_WAITING => {
      let wakes = ctx.queue_owner().pending().await?;
      let live =
        land_queue::queued_command_pending(&wakes, armed) || land_queue::queued_command_pending(&wakes, &record.sha);
      if !live {
        anyhow::bail!(
          "{} is on the base branch, and the queued command that observes its CI ended without a verdict",
          record.sha
        );
      }
      Ok(record.clone())
    }
    _ => Ok(record.clone()),
  }
}

/// The expectation of the required checks at `sha`, from the workflow files and the required list at that commit.
async fn expectation_at(ctx: &TaskLanding, sha: &str) -> anyhow::Result<Expectation> {
  let workflows = workflow_files_at(&ctx.worktree, sha).await?;
  Expectation::of(&required_checks(&ctx.worktree, sha).await?, &ci_gate::workflow_jobs(&workflows)?)
}

/// The new failures of the head's red runs: a failing test the parent's same check also failed under the same name is
/// inherited when `inherits`, every other failure is new, and a red run that names no failing test is one new failure of
/// its check.
async fn judge<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  head: &[ObservedRun],
  parent: &[ObservedRun],
  inherits: bool,
) -> anyhow::Result<Vec<NewFailure>> {
  let mut new_failures = Vec::new();
  for run in expectation.red(head) {
    let inherited = if inherits { inherited_tests(remote, ctx, expectation, parent, &run.name).await? } else { None };
    match remote.failing_tests(ctx, run).await? {
      Some(tests) if !tests.is_empty() => {
        for test in tests {
          if inherited.as_ref().is_some_and(|known| known.contains(&test)) {
            continue;
          }
          new_failures.push(NewFailure { check: run.name.clone(), test: Some(test.name), url: run.url.clone() });
        }
      }
      _ => new_failures.push(NewFailure { check: run.name.clone(), test: None, url: run.url.clone() }),
    }
  }
  Ok(new_failures)
}

/// The tests that the parent's red runs of the check `name` failed. A parent check with no expected run passes, so it
/// names an empty set; a red parent run that names no test makes the set unknown (`None`), and then nothing inherits.
async fn inherited_tests<R: LandRemote>(
  remote: &R,
  ctx: &TaskLanding,
  expectation: &Expectation,
  parent: &[ObservedRun],
  name: &str,
) -> anyhow::Result<Option<BTreeSet<TestId>>> {
  let mut known = BTreeSet::new();
  for run in parent.iter().filter(|run| run.name == name && expectation.expects(run)) {
    if run.conclusion.as_deref().is_some_and(is_green) {
      continue;
    }
    match remote.failing_tests(ctx, run).await? {
      Some(tests) if !tests.is_empty() => known.extend(tests),
      _ => return Ok(None),
    }
  }
  Ok(Some(known))
}

/// The landing record `template` becomes once `runs` settled: the state, the check rows, the last completed time and
/// no queue entry, since the entry is released by the write.
fn with_checks(template: LandingRecord, state: &str, runs: &[ObservedRun]) -> LandingRecord {
  LandingRecord {
    state: state.to_string(),
    checks: runs.iter().map(ObservedRun::row).collect(),
    ci_passed_at: runs.iter().filter_map(|run| run.completed_at.clone()).max(),
    queue_ref: None,
    new_failures: None,
    error: None,
    ..template
  }
}

/// The failing tests in the JUnit reports of one run's job, read from its `<job>-junit` artifact. `None` when the run
/// has no workflow run to hold an artifact, or the job uploaded no report. A report that is present must parse.
pub(crate) async fn github_failing_tests(
  workdir: &Path,
  repo: &str,
  run: &ObservedRun,
) -> anyhow::Result<Option<Vec<TestId>>> {
  let Some(run_id) = run.run_id else {
    return Ok(None);
  };
  let artifact = format!("{}{JUNIT_SUFFIX}", run.name);
  // The repository's artifacts of this name, each with the id of the workflow run that uploaded it: one run's artifact
  // of that name is the report, and none means the job uploaded no report.
  let listing = run_gh(
    workdir,
    &[
      "api".to_string(),
      "--paginate".to_string(),
      format!("repos/{repo}/actions/artifacts?name={artifact}&per_page=100"),
      "--jq".to_string(),
      format!(".artifacts[] | select(.workflow_run.id == {run_id}) | .name"),
    ],
  )
  .await?;
  if !listing.success {
    anyhow::bail!("gh api the artifacts named {artifact} failed: {}", listing.stderr.trim());
  }
  if String::from_utf8_lossy(&listing.stdout).lines().all(|name| name != artifact) {
    return Ok(None);
  }
  let scratch = ScratchDir::create()?;
  let download = run_gh(
    workdir,
    &[
      "run".to_string(),
      "download".to_string(),
      run_id.to_string(),
      "--repo".to_string(),
      repo.to_string(),
      "--name".to_string(),
      artifact.clone(),
      "--dir".to_string(),
      scratch.path().display().to_string(),
    ],
  )
  .await?;
  if !download.success {
    anyhow::bail!("gh run download {run_id} --name {artifact} failed: {}", download.stderr.trim());
  }
  let mut reports = xml_files(scratch.path())?;
  reports.sort();
  let mut tests = Vec::new();
  for report in reports {
    let xml = fs::read_to_string(&report).with_context(|| format!("cannot read {}", report.display()))?;
    tests.extend(junit::failing_tests(&xml).with_context(|| format!("{} of {artifact}", report.display()))?);
  }
  Ok(Some(tests))
}

/// The `.xml` files that directly hold a downloaded artifact.
fn xml_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
    let path = entry.with_context(|| format!("cannot list {}", dir.display()))?.path();
    if path.extension().is_some_and(|extension| extension == "xml") {
      files.push(path);
    }
  }
  Ok(files)
}

/// A directory under the system temporary directory that is removed when it drops.
struct ScratchDir(PathBuf);

impl ScratchDir {
  fn create() -> anyhow::Result<Self> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let path = std::env::temp_dir().join(format!("charliebot-junit-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&path).with_context(|| format!("cannot create {}", path.display()))?;
    Ok(Self(path))
  }

  fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for ScratchDir {
  fn drop(&mut self) {
    if let Err(error) = fs::remove_dir_all(&self.0) {
      tracing::warn!(
        target: "charliebot_tasks",
        path = %self.0.display(),
        error = %error,
        "land_junit_scratch_remove_failed"
      );
    }
  }
}
