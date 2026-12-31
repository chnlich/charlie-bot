//! The implement landing gate: the engine behind `charliebot land`.
//!
//! This module is the one owner of the implement landing. Every call re-reads git and GitHub state
//! and acts on it, and the landing record (`landing.json`) carries the state the queue's wake resumes,
//! so a review run that a trigger wake resumes and a later run in the task's own session take the same
//! path. The gate applies when the base is the repository's default branch, that branch declares a
//! workflow with a `pull_request` trigger, and the head holds `dev/required-checks.txt`; every other
//! landing records `landed-no-ci` and reads no check.
//!
//! Before any push and before the PR is created, the call checks the commits' messages and diffs, the decompressed
//! `*.gz` blobs they add or modify, the branch name and the PR's title and body for the exact value of a credential
//! the process holds (`outbound_checks`, the round's scanner). A hit refuses the call before anything leaves the
//! host, and the refusal names the kind, never the value. When the base branch's tree declares
//! `dev/check-skills-host-leak.sh`, the same check also verifies the configured hooks directory and scans the same
//! texts plus the commit identities and designated doc blobs for the local host patterns and the generic leak
//! rules; a repository that never declared the scanner keeps the credential stage alone.
//!
//! The call waits for no check and bounds itself (`call_bound`).
//!
//! Before any push, a diff that changes a CharlieBot web page refuses the call unless its PR body names the
//! approved demo, a `View: <path and query>` line naming the path and query, starting with `/`, of the page that opens
//! the changed state, and a screenshot at each window size (`web_screenshots`). The View lines are written into the
//! head commit's trailer block before the push.
//!
//! Under the gate the call rebases onto `origin/<base>` (a branch that holds a merge and whose base has moved is
//! squashed onto it instead, see `squash.rs`), pushes the task branch with `--force-with-lease`, keeps one draft PR for
//! the branch, and registers the landing queue's command (`charliebot land queue run --sha`, `land_queue`), so the
//! record reads `waiting`; an ungated head gets the same command with no PR. Before that command enters the queue, it
//! waits, with no queue entry and no turn, for the pull_request checks of the head (`head_gate`), and at the same time
//! runs the base's declared pre-land check on the head (`pre_land`, `entry_checks`), gated or not. A failing static
//! check, format check or structure test records `ci-failed` and names the check; a check that does not end within 60
//! minutes records `ci-timeout`. Beside these it judges the head's diff-selected integration tests
//! (`selected_integration`): a confirmed regression records `ci-failed` and names the test, and a run with no verdict
//! when the others pass holds nothing up. A green head enters at once. A failure that the newest concluded main commit
//! also has does not count. A failure that it lacks is inherited when the base commit the head was cut from, a
//! newer main commit, has it once that commit's pending runs conclude (`main_verdict::concluded_main`). Any other
//! failure records `ci-failed` with `new_failures` and the head does not enter the queue; a check that does not start
//! or end within its bound records `ci-not-started` or `ci-timeout` and names the check. While none of main's last ten
//! commits has concluded its runs, a failing head waits for one (`concluded_wait`). A required job that GitHub cancelled
//! from outside is judged with the rest of the head, then rerun once (`job_rerun`), and a job cancelled again records
//! `ci-timeout`. The newest run of a check that is skipped, with no newer run of that check, holds no verdict and records
//! `ci-timeout` the same way, except a push run that GitHub replaced before it started (`replaced`): that check takes the
//! verdict of the first later main commit whose run of it was not replaced, once that run concludes. A head that passes
//! a check that the newest concluded main commit fails goes to the front of the queue.
//! The entry then takes the turn, rebases
//! onto the base, and writes `<sha>:<base>` in one atomic push that also releases the turn and
//! the entry. The rebase does not wait for the head's checks again. The command then writes the commit to main and
//! records `landed`, or `landed-no-ci` when the gate does not hold it, at once: main's own CI is `scripts/release.sh`'s
//! gate, not the landing's, so no check of the written commit is read here. A failure of a replaced check's verdict
//! run counts against the commit that ran it, whose own landing judges it (`replaced`). The task reads a `ci-failed`
//! record's `new_failures` back from `land` and fixes them, at most `MAX_FIX_ROUNDS` times. A rebase that conflicts
//! records `rebase-conflict` with the conflicting paths in `error` (`rebase_conflict`) while a conflict round is left,
//! and the task's review run resolves them as that round. Conflict rounds are counted apart from fix rounds, at most
//! `MAX_CONFLICT_ROUNDS` of them; a conflict past the last one records `landing-error` and the task ends blocked. A
//! review that moves the head past the chain's last fix round lands it as usual: the limit bounds the reviews a chain
//! queues, not the commit the last review leaves (`land/review_rebase.rs`).
//! The command works in a scratch worktree of its own, detached at the queued commit and removed when
//! it ends, so the session's worktree takes no part: its checkout, edits and commits cannot stop a queued landing. The
//! session's landing record names the head that is current, and a newer `land` call of the task replaces the record
//! before it arms its own command. The not-started clock and the 90-minute timeout of the head's gate run from the
//! head's push. A busy main costs
//! `rebase_retries`, never a timeout. Main is pushed only by the queued write, after the leak scan and the backend
//! literal check pass for the commit; no state falls back to a direct push.
//!
//! A landing that moves the base branch, gated or not, leaves no open PR of the task branch behind:
//! the command reads the branch's PRs back after the push and closes each one GitHub has not marked
//! merged, so `landed` and `landed-no-ci` both mean the PR reads merged or closed.
//!
//! A refused write of the base starts another round only when the remote base verifiably advanced
//! past the write's leased base; every other refusal — a hook, a dead transport, a timeout, an
//! auth error — ends the call at once with git's stderr verbatim.

use std::collections::BTreeSet;
use std::fs::{DirBuilder, File};
use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_backend_check::added_lines::{
  AddedLines, DIFF_ARGS, keep_added_sites, parse_added_lines,
};
use charliebot_backend_check::{Vocabulary, gate};
use charliebot_core::git::{
  COMMIT_MSG_HOOK, PRE_COMMIT_HOOK, PRE_PUSH_HOOK, object_exists_args, remote_ref,
};
use charliebot_core::github_rest::{issue_comments_path, pull_path, pulls_path};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, SKILLS_DIR_NAME};
use charliebot_services::RuntimeHooks;
use charliebot_services::pages::WEB_DIR_NAME;
use flate2::read::MultiGzDecoder;
use time::OffsetDateTime;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};

use crate::direct_landing;
use crate::git;
use crate::github_api::EtagCache;
use crate::land_push::{PushRejection, push_rejection_kind};
use crate::land_queue::reexec::ReleaseReplaced;
use crate::land_queue::{self, Cadence, Claim, EntryName, Pushed, Renewal, Site, Step};
use crate::landing_caller::ReviewGuard;
use crate::landing_worktree::{self, LandingWorktree};
use crate::prompts::PROMPTS_DIR_NAME;
use crate::review_text;
use crate::web_screenshots::{self, ViewLine};
use applicability::{GateApplicability, gate_applicability};
use call_bound::step;
use open_pr::{OpenPr, parse_open_pr};

mod already_landed;
mod applicability;
mod call_bound;
pub(crate) mod ci_gate;
mod concluded_wait;
pub(crate) mod delivery;
mod entry_checks;
mod expectation;
mod failure_key;
mod github_retry;
mod head_gate;
mod held;
mod history;
mod job_rerun;
mod junit;
mod main_verdict;
#[cfg(test)]
mod main_verdict_tests;
mod merge_check;
mod notice;
mod open_pr;
mod pr_merge;
mod pre_land;
mod queue_round;
mod rebase_conflict;
mod rebase_gate;
mod record;
mod replaced;
mod review_gate;
#[cfg(test)]
mod review_gate_tests;
pub(crate) mod review_rebase;
#[cfg(test)]
mod review_rebase_tests;
pub(crate) mod selected_integration;
mod shared;
mod squash;
pub(crate) mod standing;
mod status_post;
mod task_branch;
mod time_limit;
pub(crate) mod watch_clock;
pub mod write_credential;
pub use ci_gate::CheckRow;
use ci_gate::{ObservedRun, PagedRead, RunsRead};
use failure_key::JobFailures;
pub use head_gate::PrHeadGate;
use held::{main_holds_head, write_reverted};
use main_verdict::Watch;
use queue_round::{Lane, Round, stopped_record};
use record::{Chain, chain_after, superseded, write_queued_record};
pub use record::{
  LANDING_FILE_NAME, LandingRecord, MAX_CONFLICT_ROUNDS, MAX_FIX_ROUNDS, NewFailure, QueueEnd,
  STATE_APPROVED_NOT_LANDED, STATE_CI_FAILED, STATE_CI_NOT_STARTED, STATE_CI_TIMEOUT, STATE_LANDED,
  STATE_LANDED_NO_CI, STATE_LANDING_ERROR, STATE_PR_MERGE_REQUIRED, STATE_REBASE_CONFLICT,
  STATE_REVIEW_NEEDED, STATE_WAITING, names_landed_commit, read_landing_record,
};
pub(crate) use record::{fix_rounds_left, write_landing_record};
use review_gate::FirstCall;
use review_rebase::ReviewCheck;
pub use selected_integration::SELECTED_INTEGRATION_SCRIPT;
pub use shared::LandOptions;
pub(crate) use shared::now_rfc3339;
use shared::{
  GIT_READ_TIMEOUT, GIT_WRITE_TIMEOUT, LandRemote, ResolvedPrText, commits_ahead, gh_json,
  gh_stdout, remote_main_tip, resolve_pr_text,
};
pub(crate) use shared::{TaskLanding, fetch_base, head_sha, refuse_uncommitted_changes};
use task_branch::origin_tip;
pub(crate) use task_branch::push_task_branch;
use write_credential::StatusRoute;

/// Rebase rounds one landing call allows before it refuses to keep racing main.
const MAX_LANDING_ROUNDS: usize = 5;
/// GitHub marks a PR merged about a second after its head sha reaches the base branch; a landing
/// waits this long for that mark on a PR whose head is the landed sha before it closes the PR.
const PR_MERGE_WAIT: Duration = Duration::from_secs(30);
const PR_MERGE_POLL: Duration = Duration::from_secs(2);

/// What one landing call decided, carried to the CLI for the per-state exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandState {
  Landed,
  LandedNoCi,
  ApprovedNotLanded,
  Waiting,
  RebaseConflict,
  ReviewNeeded,
  CiFailed,
  CiNotStarted,
  CiTimeout,
  PrMergeRequired,
  LandingError,
}

impl LandState {
  pub fn as_str(self) -> &'static str {
    match self {
      Self::Landed => STATE_LANDED,
      Self::LandedNoCi => STATE_LANDED_NO_CI,
      Self::ApprovedNotLanded => STATE_APPROVED_NOT_LANDED,
      Self::Waiting => STATE_WAITING,
      Self::RebaseConflict => STATE_REBASE_CONFLICT,
      Self::ReviewNeeded => STATE_REVIEW_NEEDED,
      Self::CiFailed => STATE_CI_FAILED,
      Self::CiNotStarted => STATE_CI_NOT_STARTED,
      Self::CiTimeout => STATE_CI_TIMEOUT,
      Self::PrMergeRequired => STATE_PR_MERGE_REQUIRED,
      Self::LandingError => STATE_LANDING_ERROR,
    }
  }

  /// `landed` and `landed-no-ci` exit 0; every other state carries its own code, so the caller can
  /// branch on the exit code alone. 1 is the CLI's error code and 2 its usage-error code: a failed
  /// call that printed no state exits 1, and `waiting` must not read as that.
  pub fn exit_code(self) -> i32 {
    match self {
      Self::Landed | Self::LandedNoCi | Self::ApprovedNotLanded => 0,
      Self::Waiting => 8,
      Self::RebaseConflict => 3,
      Self::ReviewNeeded => 10,
      Self::CiFailed => 4,
      Self::CiNotStarted => 5,
      Self::CiTimeout => 6,
      Self::PrMergeRequired => 7,
      Self::LandingError => 9,
    }
  }
}

impl TryFrom<&str> for LandState {
  type Error = String;

  fn try_from(state: &str) -> Result<Self, Self::Error> {
    match state {
      STATE_LANDED => Ok(Self::Landed),
      STATE_LANDED_NO_CI => Ok(Self::LandedNoCi),
      STATE_APPROVED_NOT_LANDED => Ok(Self::ApprovedNotLanded),
      STATE_WAITING => Ok(Self::Waiting),
      STATE_REBASE_CONFLICT => Ok(Self::RebaseConflict),
      STATE_REVIEW_NEEDED => Ok(Self::ReviewNeeded),
      STATE_CI_FAILED => Ok(Self::CiFailed),
      STATE_CI_NOT_STARTED => Ok(Self::CiNotStarted),
      STATE_CI_TIMEOUT => Ok(Self::CiTimeout),
      STATE_PR_MERGE_REQUIRED => Ok(Self::PrMergeRequired),
      STATE_LANDING_ERROR => Ok(Self::LandingError),
      other => Err(format!("unknown landing state {other}")),
    }
  }
}

/// The scanner that the credential check runs: the same file the improve round's writes run
/// (`dev/check-skills-host-leak.sh`), with the pattern loader it sources. The release binary carries both files, so the
/// landing needs no install step and holds no second matcher.
const LEAK_SCANNER: &str = include_str!("../../../../../dev/check-skills-host-leak.sh");
const LEAK_PATTERNS: &str = include_str!("../../../../../dev/leak-patterns.sh");
/// The scanner's exit code for a credential hit (`dev/check-skills-host-leak.sh`).
const CREDENTIAL_HIT_EXIT: i32 = 3;
const LEAK_SCAN_TIMEOUT: Duration = Duration::from_secs(60);

/// A private directory that holds the scanner, its pattern loader and the values file of one check. The directory is
/// removed when the check ends, so the values never outlive the landing call.
struct LeakStage {
  dir: PathBuf,
  home: PathBuf,
}

impl LeakStage {
  /// Creates the directory, mode 0700, and writes both scanner files into it. Any failure names the path it failed on.
  fn create(home: &Path) -> anyhow::Result<Self> {
    let dir = std::env::temp_dir().join(format!(
      "charliebot-land-check-{}-{}",
      std::process::id(),
      OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    DirBuilder::new().mode(0o700).create(&dir).map_err(|error| {
      anyhow::anyhow!("cannot create the leak check directory {}: {error}", dir.display())
    })?;
    let stage = LeakStage { dir, home: home.to_path_buf() };
    for (name, text) in
      [("check-skills-host-leak.sh", LEAK_SCANNER), ("leak-patterns.sh", LEAK_PATTERNS)]
    {
      let path = stage.dir.join(name);
      std::fs::write(&path, text).map_err(|error| {
        anyhow::anyhow!("cannot write the leak scanner {}: {error}", path.display())
      })?;
    }
    Ok(stage)
  }

  fn scanner(&self) -> PathBuf {
    self.dir.join("check-skills-host-leak.sh")
  }

  fn values(&self) -> PathBuf {
    self.dir.join("credential-values")
  }
}

impl Drop for LeakStage {
  fn drop(&mut self) {
    if let Err(error) = std::fs::remove_dir_all(&self.dir) {
      tracing::warn!(target: "charliebot_tasks", dir = %self.dir.display(), error = %error, "leak_check_stage_remove_failed");
    }
  }
}

/// Runs the scanner under bash with the profile home as `CHARLIEBOT_HOME`, its standard input read from *input* when
/// given. Returns the exit code, the standard output and the standard error. A scanner that cannot start is an error
/// that names it, and so is one that does not finish in time.
async fn run_scanner(
  stage: &LeakStage,
  args: &[&str],
  input: Option<&Path>,
) -> anyhow::Result<(i32, Vec<u8>, String)> {
  let scanner = stage.scanner();
  let mut command = Command::new("bash");
  command.arg(&scanner).args(args).env(CHARLIEBOT_HOME_ENV, &stage.home).kill_on_drop(true);
  if let Some(path) = input {
    let file = File::open(path).map_err(|error| {
      anyhow::anyhow!("cannot open the text for the leak check {}: {error}", path.display())
    })?;
    command.stdin(Stdio::from(file));
  }
  let output = tokio::time::timeout(LEAK_SCAN_TIMEOUT, command.output())
    .await
    .map_err(|_| {
      anyhow::anyhow!(
        "the leak scanner {} timed out after {}s",
        scanner.display(),
        LEAK_SCAN_TIMEOUT.as_secs()
      )
    })?
    .map_err(|error| {
      anyhow::anyhow!("cannot run the leak scanner {} with bash: {error}", scanner.display())
    })?;
  let code = output.status.code().ok_or_else(|| {
    anyhow::anyhow!("the leak scanner {} was killed by a signal", scanner.display())
  })?;
  Ok((code, output.stdout, String::from_utf8_lossy(&output.stderr).trim().to_string()))
}

/// One text of the landing that a check scans, with the field its hit would name. The text is bytes so a
/// decompressed `*.gz` blob checks the same way as a commit message.
struct CheckedText {
  field: String,
  text: Vec<u8>,
}

/// Writes each text into the stage and returns its `field<TAB>path` list file there.
fn write_check_list(
  stage: &LeakStage,
  name: &str,
  texts: &[CheckedText],
) -> anyhow::Result<PathBuf> {
  let mut list = String::new();
  let indexed_texts = texts.iter().enumerate();
  for (index, checked) in indexed_texts {
    let path = stage.dir.join(format!("{name}-text-{index}"));
    std::fs::write(&path, &checked.text).map_err(|error| {
      anyhow::anyhow!("cannot write the text for the leak check {}: {error}", path.display())
    })?;
    list.push_str(&format!("{}\t{}\n", checked.field, path.display()));
  }
  let list_path = stage.dir.join(format!("{name}-list"));
  std::fs::write(&list_path, list).map_err(|error| {
    anyhow::anyhow!("cannot write the leak check list {}: {error}", list_path.display())
  })?;
  Ok(list_path)
}

/// Checks the landing's texts for the exact value of a credential this process holds, in one scanner call: the
/// scanner's `--credential-check-list` reads each field's text from a file of the private stage. A hit refuses the
/// landing, and the message names the kind and the field that the scanner printed; the value never appears in it.
async fn check_texts(stage: &LeakStage, texts: &[CheckedText]) -> anyhow::Result<()> {
  let list_path = write_check_list(stage, "cred", texts)?;
  let values = stage.values().display().to_string();
  let list_path = list_path.display().to_string();
  let (code, stdout, stderr) =
    run_scanner(stage, &["--credential-check-list", &values, &list_path], None).await?;
  match code {
    0 => Ok(()),
    CREDENTIAL_HIT_EXIT => anyhow::bail!(
      "landing refused before any push or PR create: {}; the kind named is the reason",
      String::from_utf8_lossy(&stdout).trim()
    ),
    _ => anyhow::bail!(
      "the leak scanner refused the check of {} texts (exit {code}): {stderr}",
      texts.len()
    ),
  }
}

/// Checks the landing's texts with the scanner's leak rules in one `--check-list` call: the local host patterns,
/// plus the built-in rules unless *host_patterns_only*. `--require-local-patterns` makes the scan fail closed when
/// the profile home's pattern file is missing, unreadable or empty. A pattern hit refuses the landing with the
/// scanner's own `Leak hit in <field>` report; a setup refusal (exit 2) refuses it the same way. The caller can reword
/// the PR title and body in its run, so a hit there also says how to go on.
async fn check_leak_texts(
  stage: &LeakStage,
  name: &str,
  texts: &[CheckedText],
  host_patterns_only: bool,
) -> anyhow::Result<()> {
  let list_path = write_check_list(stage, name, texts)?.display().to_string();
  let mut args = vec!["--require-local-patterns"];
  if host_patterns_only {
    args.push("--host-patterns-only");
  }
  args.extend(["--check-list", list_path.as_str()]);
  let (code, stdout, stderr) = run_scanner(stage, &args, None).await?;
  match code {
    0 => Ok(()),
    1 => {
      let report = String::from_utf8_lossy(&stdout);
      let report = report.trim();
      let part = ["title", "body"]
        .into_iter()
        .find(|part| report.starts_with(&format!("Leak hit in PR {part}")));
      let advice = part.map_or_else(String::new, |part| {
        format!(
          "\nTake the named text out of the {part}, then repeat the call in this same run. This is no blocker."
        )
      });
      anyhow::bail!("landing refused before any push or PR create: {report}{advice}")
    }
    _ => anyhow::bail!("the leak scanner refused the {name} check (exit {code}): {stderr}"),
  }
}

/// Whether the landing's base ref declares the repository leak scanner: `git cat-file -e
/// <base_ref>:dev/check-skills-host-leak.sh`. The declaration lives in the base's tree, not the task branch's, so
/// deleting the scanner on the branch does not switch the host-pattern, doc and hook checks off — while a
/// repository that never declared it (a private one, which its own hostnames describe) keeps the credential
/// checks alone.
async fn base_declares_scanner(worktree: &Path, base_ref: &str) -> bool {
  let spec = format!("{base_ref}:dev/check-skills-host-leak.sh");
  git::git_stdout(worktree, &object_exists_args(&spec), GIT_READ_TIMEOUT, "git cat-file").await.0
}

/// The text a commit's patch adds to the remote: its added lines and file headers. A removed line adds no bytes to the
/// remote, and a cleanup that deletes a leaked literal must not be refused for the literal it deletes.
fn added_text(patch: &str) -> String {
  let mut text = String::new();
  for line in patch.lines() {
    if line.starts_with("+++ ") || line.starts_with("diff --git ") {
      text.push_str(line);
    } else if let Some(added) = line.strip_prefix('+') {
      text.push_str(added);
    } else {
      continue;
    }
    text.push('\n');
  }
  text
}

/// When the checkout pins `core.hooksPath`, every commit and push of this repository runs its hooks — a stale
/// directory or a missing hook would skip them silently, so the landing verifies the configured directory before
/// trusting the push. An unset `core.hooksPath` is not an error: a checkout without hooks pins nothing.
async fn check_hooks_path(repo_path: &Path) -> anyhow::Result<()> {
  let (ok, configured, _) = git::git_stdout(
    repo_path,
    &["config", "--get", "core.hooksPath"],
    GIT_READ_TIMEOUT,
    "git config",
  )
  .await;
  if !ok || configured.is_empty() {
    return Ok(());
  }
  let dir = PathBuf::from(&configured);
  let dir = if dir.is_absolute() { dir } else { repo_path.join(dir) };
  if !dir.is_dir() {
    anyhow::bail!(
      "core.hooksPath of {} names {configured}, which resolves to no directory; the push hooks would not run",
      repo_path.display()
    );
  }
  for hook in [PRE_COMMIT_HOOK, COMMIT_MSG_HOOK, PRE_PUSH_HOOK] {
    let executable = std::fs::metadata(dir.join(hook))
      .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
      .unwrap_or(false);
    if !executable {
      anyhow::bail!(
        "core.hooksPath of {} names {configured}, which lacks an executable {hook}; the push hooks would not run",
        repo_path.display()
      );
    }
  }
  Ok(())
}

/// The decompressed content of a gzip blob; an empty or corrupt member is a refusal, so a push never skips its
/// content. `MultiGzDecoder` reads concatenated members so trailing data cannot hide past the first member.
fn gunzip(name: &str, blob: &[u8]) -> anyhow::Result<Vec<u8>> {
  if blob.is_empty() {
    anyhow::bail!("cannot decompress {name} for the leak check: unexpected end of file");
  }
  let mut plain = Vec::new();
  MultiGzDecoder::new(blob)
    .read_to_end(&mut plain)
    .map_err(|error| anyhow::anyhow!("cannot decompress {name} for the leak check: {error}"))?;
  Ok(plain)
}

/// Whether *path* is a designated doc blob of the commit: `skills/**/*.md`, `prompts/**/*.md`, or a path the
/// commit's `web/features/*/leak_scan_files.txt` manifests name.
fn designated_doc(path: &str, manifest_paths: &BTreeSet<String>) -> bool {
  let in_doc_dir = [SKILLS_DIR_NAME, PROMPTS_DIR_NAME]
    .iter()
    .any(|dir| path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/')));
  (in_doc_dir && path.ends_with(".md")) || manifest_paths.contains(path)
}

/// Reads the blob of *path* at *sha*; a read failure is an error that names both.
async fn blob_at(worktree: &Path, sha: &str, path: &str) -> anyhow::Result<Vec<u8>> {
  let spec = format!("{sha}:{path}");
  let (ok, blob, err) =
    git::git_bytes(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("git show {spec} failed in {}: {err}", worktree.display());
  }
  Ok(blob)
}

/// The outbound checks of a landing, run before each push and before the pull request is created. The credential
/// stage checks every repository: the message and diff of each commit ahead of `base_ref`, the decompressed
/// `*.gz` blobs those commits add or modify, the task branch name, and the PR title and body when given. When the
/// base ref declares `dev/check-skills-host-leak.sh`, the same stage also verifies the configured hooks path and
/// runs the scanner's leak rules — the local host patterns over every text and identity, and the generic rules
/// over the messages, PR text and designated doc blobs. Any refusal stops the call before a byte leaves the host.
pub(crate) async fn outbound_checks(
  home: &Path,
  worktree: &Path,
  repo_path: &Path,
  branch_name: &str,
  base_ref: &str,
  pr_text: Option<&ResolvedPrText>,
) -> anyhow::Result<()> {
  let stage = LeakStage::create(home)?;
  let (code, values, stderr) = run_scanner(&stage, &["--credential-values"], None).await?;
  if code != 0 {
    anyhow::bail!(
      "the leak scanner could not read the credential values under {}: {stderr}",
      home.display()
    );
  }
  std::fs::write(stage.values(), values).map_err(|error| {
    anyhow::anyhow!("cannot write the credential values {}: {error}", stage.values().display())
  })?;

  let declared = base_declares_scanner(worktree, base_ref).await;
  let mut cred_texts: Vec<CheckedText> = Vec::new();
  let mut all_texts: Vec<CheckedText> = Vec::new();
  let mut doc_texts: Vec<CheckedText> = Vec::new();
  let range = format!("{base_ref}..HEAD");
  let (ok, shas, err) =
    git::git_stdout(worktree, &["rev-list", &range], GIT_READ_TIMEOUT, "git rev-list").await;
  if !ok {
    anyhow::bail!("git rev-list {range} failed in {}: {err}", worktree.display());
  }
  let sha_lines = shas.lines().filter(|line| !line.is_empty());
  for sha in sha_lines {
    let (ok, message, err) =
      git::git_stdout(worktree, &["show", "-s", "--format=%B", sha], GIT_READ_TIMEOUT, "git show")
        .await;
    if !ok {
      anyhow::bail!("git show {sha} failed in {}: {err}", worktree.display());
    }
    let field = format!("commit {sha} message");
    cred_texts.push(CheckedText { field: field.clone(), text: message.clone().into_bytes() });
    if declared {
      all_texts.push(CheckedText { field: field.clone(), text: message.clone().into_bytes() });
      doc_texts.push(CheckedText { field, text: message.into_bytes() });
      let (ok, identity, err) = git::git_stdout(
        worktree,
        &["show", "-s", "--format=%an <%ae>%n%cn <%ce>", sha],
        GIT_READ_TIMEOUT,
        "git show",
      )
      .await;
      if !ok {
        anyhow::bail!("git show identity {sha} failed in {}: {err}", worktree.display());
      }
      all_texts
        .push(CheckedText { field: format!("commit {sha} identity"), text: identity.into_bytes() });
    }
    let (ok, diff, err) = git::git_stdout(
      worktree,
      &["show", "--format=", "--patch", "--no-color", "--no-ext-diff", sha],
      GIT_READ_TIMEOUT,
      "git show",
    )
    .await;
    if !ok {
      anyhow::bail!("git show --patch {sha} failed in {}: {err}", worktree.display());
    }
    let field = format!("commit {sha} diff");
    if declared {
      all_texts.push(CheckedText { field: field.clone(), text: added_text(&diff).into_bytes() });
    }
    cred_texts.push(CheckedText { field, text: diff.into_bytes() });

    // The commit's designated doc paths: the skills and prompts glob plus the paths its own
    // web/features/*/leak_scan_files.txt manifests name.
    let mut manifest_paths = BTreeSet::new();
    if declared {
      let manifest_glob = format!("{WEB_DIR_NAME}/features/*/leak_scan_files.txt");
      let (ok, manifests, err) = git::git_stdout(
        worktree,
        &["ls-tree", "-r", "--name-only", sha, "--", manifest_glob.as_str()],
        GIT_READ_TIMEOUT,
        "git ls-tree",
      )
      .await;
      if !ok {
        anyhow::bail!("git ls-tree {sha} failed in {}: {err}", worktree.display());
      }
      let manifest_lines = manifests.lines().filter(|line| !line.is_empty());
      for manifest in manifest_lines {
        let text = String::from_utf8(blob_at(worktree, sha, manifest).await?)
          .map_err(|_| anyhow::anyhow!("the doc manifest {sha}:{manifest} is not UTF-8"))?;
        manifest_paths
          .extend(text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string));
      }
    }

    let (ok, touched, err) = git::git_stdout(
      worktree,
      &["diff-tree", "--root", "--no-commit-id", "--name-only", "-r", "--diff-filter=ACMR", sha],
      GIT_READ_TIMEOUT,
      "git diff-tree",
    )
    .await;
    if !ok {
      anyhow::bail!("git diff-tree {sha} failed in {}: {err}", worktree.display());
    }
    let touched_lines = touched.lines().filter(|line| !line.is_empty());
    for path in touched_lines {
      if path.ends_with(".gz") {
        let blob = blob_at(worktree, sha, path).await?;
        let plain = gunzip(&format!("{sha}:{path}"), &blob)?;
        let field = format!("commit {sha} blob {path}");
        cred_texts.push(CheckedText { field: field.clone(), text: plain.clone() });
        if declared {
          all_texts.push(CheckedText { field, text: plain });
        }
      }
      if declared && designated_doc(path, &manifest_paths) {
        let blob = blob_at(worktree, sha, path).await?;
        doc_texts.push(CheckedText { field: format!("commit {sha} doc {path}"), text: blob });
      }
    }
  }
  cred_texts
    .push(CheckedText { field: "branch name".to_string(), text: branch_name.as_bytes().to_vec() });
  if declared {
    all_texts.push(CheckedText {
      field: "branch name".to_string(),
      text: branch_name.as_bytes().to_vec(),
    });
  }
  if let Some(text) = pr_text {
    cred_texts
      .push(CheckedText { field: "PR title".to_string(), text: text.title.clone().into_bytes() });
    cred_texts
      .push(CheckedText { field: "PR body".to_string(), text: text.body.clone().into_bytes() });
    if declared {
      all_texts
        .push(CheckedText { field: "PR title".to_string(), text: text.title.clone().into_bytes() });
      all_texts
        .push(CheckedText { field: "PR body".to_string(), text: text.body.clone().into_bytes() });
      doc_texts
        .push(CheckedText { field: "PR title".to_string(), text: text.title.clone().into_bytes() });
      doc_texts
        .push(CheckedText { field: "PR body".to_string(), text: text.body.clone().into_bytes() });
    }
  }

  check_texts(&stage, &cred_texts).await?;
  if declared {
    check_hooks_path(repo_path).await?;
    check_leak_texts(&stage, "all", &all_texts, true).await?;
    check_leak_texts(&stage, "doc", &doc_texts, false).await?;
  }
  Ok(())
}

/// The paths the backend-literal check reads for a landing: each changed file that still exists, and for a changed Rust
/// file its crate. A `cfg(test)` module is test code by the declaration in its parent file, and that parent may be
/// unchanged, so the crate's sources are read together. A file the diff removed is left out; any other failure to stat
/// a changed path is an error, so a file the check cannot see never passes.
fn literal_check_paths(worktree: &Path, changed: &[String]) -> anyhow::Result<Vec<PathBuf>> {
  let mut paths = BTreeSet::new();
  for relative in changed {
    let file = worktree.join(relative);
    match std::fs::metadata(&file) {
      Ok(meta) if !meta.is_file() => continue,
      Ok(_) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => continue,
      Err(error) => {
        return Err(error)
          .with_context(|| format!("cannot read the changed path {}", file.display()));
      }
    }
    let is_rust = file.extension().is_some_and(|ext| ext == "rs");
    let path = if is_rust { crate_of(&file, worktree)?.unwrap_or(file) } else { file };
    paths.insert(path);
  }
  Ok(paths.into_iter().collect())
}

/// The directory of the nearest crate above `file` inside `worktree`: the first ancestor that holds a `Cargo.toml`.
fn crate_of(file: &Path, worktree: &Path) -> anyhow::Result<Option<PathBuf>> {
  let ancestors = file.ancestors().skip(1).take_while(|dir| dir.starts_with(worktree));
  for dir in ancestors {
    let manifest = dir.join("Cargo.toml");
    if manifest.try_exists().with_context(|| format!("cannot read {}", manifest.display()))? {
      return Ok(Some(dir.to_path_buf()));
    }
  }
  Ok(None)
}

/// Refuses a landing whose `paths` hold a hardcoded backend choice that the check does not exempt on a line the landing
/// adds, or whose memory store's entries hold one, and names each site. `added` holds those lines. The check reads the
/// host's vocabulary: the registered packages and the profile's `config.yaml`.
fn refuse_backend_literals(
  registry: &RuntimeHooks,
  home: &Path,
  worktree: &Path,
  paths: &[PathBuf],
  added: &AddedLines,
) -> anyhow::Result<()> {
  let roots = gate::roots(Some(worktree), home)?;
  let vocab = Vocabulary::load(registry, home, None)?;
  let hits = keep_added_sites(gate::open_hits(&vocab, &roots, paths)?, worktree, added)?;
  // The entries lie outside the work tree, so `keep_added_sites` would drop each of their sites: every one refuses.
  let memory = gate::memory_entry_hits(&vocab, &roots)?;
  let mut refusals = Vec::new();
  if !hits.is_empty() {
    refusals.push(format!(
      "a hardcoded backend choice on a line this landing adds:\n{}",
      gate::report(&hits, roots.repo.as_deref())
    ));
  }
  if !memory.is_empty() {
    let lines: Vec<String> = memory
      .iter()
      .map(|hit| format!("memory-entry hit: {}", gate::describe(hit, roots.repo.as_deref())))
      .collect();
    refusals.push(format!(
      "a hardcoded backend choice in the memory store's entries:\n{}",
      lines.join("\n")
    ));
  }
  if refusals.is_empty() {
    return Ok(());
  }
  anyhow::bail!("landing refused before any push or PR create: {}", refusals.join("\n"))
}

/// The backend-literal check of a landing. It scans the files the task branch changes against the base, whole, and
/// refuses only a literal on a line the landing adds: a line that the task base or the default branch already holds is
/// not a site of this landing.
async fn backend_literal_check(
  registry: &RuntimeHooks,
  home: &Path,
  worktree: &Path,
  base_ref: &str,
) -> anyhow::Result<()> {
  let changed = git::changed_paths(worktree, &format!("{base_ref}...HEAD")).await?;
  let default_ref = default_branch_ref(worktree).await?;
  let added = landing_added_lines(worktree, base_ref, &default_ref).await?;
  refuse_backend_literals(
    registry,
    home,
    worktree,
    &literal_check_paths(worktree, &changed)?,
    &added,
  )
}

/// The default branch's remote-tracking ref, fetched so that the comparison reads its current tip. A default branch
/// that cannot be read, fetched or resolved is an error: the check never narrows to the task base alone.
async fn default_branch_ref(worktree: &Path) -> anyhow::Result<String> {
  let (branch, _) = git::git_remote_default_branch_and_tip(worktree).await.map_err(|error| {
    anyhow::anyhow!("cannot read the default branch of {}: {error}", worktree.display())
  })?;
  fetch_base(worktree, &branch).await?;
  let reference = remote_ref(&branch);
  git::git_rev_parse(worktree, &reference)
    .await
    .ok_or_else(|| anyhow::anyhow!("{reference} does not resolve in {}", worktree.display()))?;
  Ok(reference)
}

/// The lines a landing adds: those that the three-dot diff against the task base and the three-dot diff against the
/// default branch both mark as added. Each diff numbers the head's lines, so the two sets compare line for line.
async fn landing_added_lines(
  worktree: &Path,
  base_ref: &str,
  default_ref: &str,
) -> anyhow::Result<AddedLines> {
  let against_base = added_lines(worktree, &format!("{base_ref}...HEAD")).await?;
  let against_default = added_lines(worktree, &format!("{default_ref}...HEAD")).await?;
  let mut both = AddedLines::new();
  for (path, lines) in against_base {
    let Some(default_lines) = against_default.get(&path) else { continue };
    let shared: BTreeSet<usize> = lines.intersection(default_lines).copied().collect();
    if !shared.is_empty() {
      both.insert(path, shared);
    }
  }
  Ok(both)
}

/// The new-side lines that `git diff <range>` marks as added, per file. A rename reads as a delete and an add, so the
/// renamed file keeps all its lines, and `--text` reads a file that git marks binary as text.
async fn added_lines(worktree: &Path, range: &str) -> anyhow::Result<AddedLines> {
  let mut args = DIFF_ARGS.to_vec();
  args.push(range);
  let (ok, out, err) = git::git_stdout(worktree, &args, GIT_READ_TIMEOUT, "git diff").await;
  if !ok {
    anyhow::bail!("git diff {range} failed in {}: {err}", worktree.display());
  }
  parse_added_lines(&out)
    .with_context(|| format!("reading git diff {range} in {}", worktree.display()))
}

/// Run one landing call. A gated head that passes its checks, and every ungated head, goes to the landing queue: the
/// command `charliebot land queue run --sha` takes the turn and writes `main`, and this call records `waiting` with the
/// queue's wake registered. A repeat call for a head that already landed returns its record. A repeat call for a head
/// whose queued command is still pending returns the waiting record unchanged: that command owns the rest of the
/// landing, and its entry keeps its key while it waits.
pub async fn land(
  registry: &RuntimeHooks,
  home: &Path,
  task_session_id: &str,
  options: &LandOptions,
) -> anyhow::Result<LandingRecord> {
  options.validate()?;
  let caller = crate::landing_caller::verify_land_caller(
    home,
    options.caller_run_token.as_deref(),
    Some(task_session_id),
  )?;
  let session_cgroup = SessionCgroupConfig::from_config(&registry.load_config(home)?);
  let ctx = TaskLanding::load(home, task_session_id, &session_cgroup).await?;
  let mut options = options.clone();
  options.review = ReviewGuard::of_run(caller.as_ref().map(|caller| &caller.run));
  call_bound::within(land_in(&ctx, registry, home, &options)).await
}

/// The body of `land` on a task venue that the caller has loaded. `land` reads the venue from `home` and calls this.
async fn land_in(
  ctx: &TaskLanding,
  registry: &RuntimeHooks,
  home: &Path,
  options: &LandOptions,
) -> anyhow::Result<LandingRecord> {
  // The session's own call works in the session's worktree; a queued command never reads it.
  if !ctx.worktree.is_dir() {
    anyhow::bail!("worktree {} of task {} does not exist", ctx.worktree.display(), ctx.session_id);
  }
  let published = review_text::review_published_branch(&ctx.base_branch);
  let base_ref = remote_ref(published);
  step("fetching the base");
  fetch_base(&ctx.worktree, published).await?;
  let landed_head = head_sha(&ctx.worktree).await?;
  let prev = read_landing_record(&ctx.session_dir)?;
  // A head whose commits main already holds reads back the verdict of its write, and writes nothing: a second write
  // would name the head as its own parent, and that parent would inherit every failure of the head. A queued landing
  // squashes or rebases its head before it writes, so the record can name a commit that the local head does not:
  // `main_holds_head` decides whether main holds the local head's change.
  // A write that main has reverted since is no longer held, whatever the head is: the call lands it again.
  let written = prev.as_ref().filter(|record| record.pushed_at.is_some());
  let reverted = match written {
    Some(record) => write_reverted(&ctx.worktree, &base_ref, record).await?,
    None => false,
  };
  if let Some(record) = written.filter(|_| !reverted)
    && (record.sha == landed_head || main_holds_head(&ctx.worktree, &base_ref, record).await?)
  {
    return standing::read_back(ctx, record.clone(), Some(&landed_head)).await;
  }
  let replay_from = held::replay_from(&ctx.worktree, &base_ref, written, reverted).await?;
  if let Some(record) =
    prev.as_ref().filter(|record| record.sha == landed_head && record.state == STATE_WAITING)
  {
    let wakes = ctx.queue_owner().pending().await?;
    if land_queue::queued_command_pending(&wakes, &record.sha) {
      return Ok(record.clone());
    }
  }
  // The enforcement point of `github.direct_land_repos`, read at this call: nothing is pushed, recorded or queued
  // for a repository it withholds. The returns above write nothing new.
  let cfg = registry.load_config(home)?;
  if let Some(name) =
    direct_landing::withheld(cfg.github.direct_land_repos.as_deref(), &ctx.repo_path)
      .await
      .map_err(anyhow::Error::msg)?
  {
    anyhow::bail!(
      "{name} is not in {}, so this task does not land on {published}; its commits stay on the task branch {}. A new \
       task with `## Delivery` `- branch` publishes such a branch",
      direct_landing::CONFIG_FIELD,
      ctx.branch_name
    );
  }
  // The rebase, the queued check and the push all read the committed head, so an uncommitted edit would be left out.
  refuse_uncommitted_changes(&ctx.worktree).await?;
  // A repo review run's record must allow this landing, and a refusal of it names the landing record it leaves
  // unchanged. Then the run lands the head its first review recorded, or a head whose tree is the clean rebase of that
  // change: any other head is recorded as `review-needed` before anything below rewrites it.
  options.review.refuse_landing(&ctx.session_dir)?;
  let (approval, unreviewed) = match review_rebase::check_review_head(
    ctx,
    published,
    options.review.start.as_ref(),
    &landed_head,
    prev.as_ref(),
    &base_ref,
  )
  .await?
  {
    ReviewCheck::Moved(record) => {
      write_landing_record(&ctx.session_dir, &record)?;
      return Ok(*record);
    }
    ReviewCheck::Lands { approval, unreviewed } => (approval, unreviewed),
  };
  // The change a review approved stays the chain's approved change until a later review approves another one.
  let approved_sha =
    approval.or_else(|| prev.as_ref().and_then(|record| record.approved_sha.clone()));
  step("checking the review evidence");
  // Check session views on every commit, including those outside the web page diff.
  let review_base = replay_from.as_deref().unwrap_or(&base_ref);
  let commits = history::commits_for_views(&ctx.worktree, review_base).await?;
  let commit_views: Vec<ViewLine> = commits
    .iter()
    .flat_map(|commit| web_screenshots::view_lines_of_message(&commit.body))
    .collect();
  web_screenshots::check_landing_views(&commit_views)?;
  let pr_body = report_body(&ctx.worktree, published, options).await?;
  let FirstCall { views, check: screenshot_check } =
    review_gate::first_call(ctx, home, review_base, pr_body, options, registry).await?;

  let pre_change_gated = matches!(
    gate_applicability(&ctx.repo_path, &ctx.worktree, published, &landed_head).await?,
    GateApplicability::Applies
  );
  let prev = prev.filter(|record| !is_landed(&record.state));
  let Chain { fix_rounds, conflict_rounds, prior_write } = chain_after(prev.as_ref())?;
  // The checks of the message and PR text run before the first change to the branch: a text they refuse leaves the head
  // where the session pushed it. The checks after the rebase and squash read the head those steps wrote.
  let pre_change_text =
    if pre_change_gated && !commits_ahead(&ctx.worktree, &base_ref).await?.is_empty() {
      Some(resolve_draft_pr_text(&ctx.worktree, published, options).await?)
    } else {
      None
    };
  step("scanning the outgoing text");
  outbound_checks(
    home,
    &ctx.worktree,
    &ctx.repo_path,
    &ctx.branch_name,
    &base_ref,
    pre_change_text.as_ref(),
  )
  .await?;
  step("rebasing onto the base");
  let mut retries = prev.as_ref().map_or(0, |record| record.rebase_retries);
  match rebase_onto_base(&ctx.worktree, &base_ref, replay_from.as_deref(), reverted).await? {
    RebaseStep::Conflict => {
      let conflict = rebase_conflict::capture(&ctx.worktree, &base_ref).await;
      abort_rebase(&ctx.worktree).await;
      let outcome = conflict?.outcome(conflict_rounds);
      let record = LandingRecord {
        state: outcome.state.to_string(),
        repo: ctx.repo.clone(),
        base: published.to_string(),
        sha: head_sha(&ctx.worktree).await?,
        pr_url: None,
        checks: Vec::new(),
        head_pushed_at: None,
        pushed_at: None,
        rebase_retries: retries,
        queue_ref: None,
        base_before: None,
        fix_rounds,
        conflict_rounds,
        prior_write,
        approved_sha,
        new_failures: None,
        screenshot_check: Some(screenshot_check.clone()),
        error: Some(outcome.cause),
      };
      write_landing_record(&ctx.session_dir, &record)?;
      return Ok(record);
    }
    RebaseStep::UpToDate => {}
    RebaseStep::Rewrote | RebaseStep::Squash => {
      if rewrite_counts_as_retry(prev.as_ref(), true) {
        retries += 1;
      }
    }
  }
  squash::squash_landing(ctx, published, options).await?;

  carry_view_trailers(&ctx.worktree, &views).await?;
  step("checking the backend literals");
  backend_literal_check(registry, home, &ctx.worktree, &base_ref).await?;
  let sha = head_sha(&ctx.worktree).await?;
  // The gate judges the head that is written: the rebase or squash may have brought the required list to a stale head.
  let gated = matches!(
    gate_applicability(&ctx.repo_path, &ctx.worktree, published, &sha).await?,
    GateApplicability::Applies
  );
  // Refused here, before any record or queued command names the head, so no `waiting` record outlives the refusal.
  expectation::check_before_write(ctx, &sha, gated).await?;
  let head_pushed_at = carried_pushed_at(prev.as_ref(), &sha, &now_rfc3339());
  let queue_ref =
    prev.as_ref().filter(|record| record.sha == sha).and_then(|record| record.queue_ref.clone());
  // A gated head that the rebase left with no commit of its own already holds its change on the base. No draft PR can
  // be opened for it, so it is armed without one, and the queued landing records the base commit that holds the change.
  // The head the rebase and squash wrote is checked before anything pushes it. Its title and body were checked before the
  // first change, and the head's messages and diffs are the ones the push sends.
  // A head that the rebase or squash made gated has its PR text checked here, since it was not gated before the change.
  let post_change_text = if pre_change_text.is_none()
    && gated
    && !commits_ahead(&ctx.worktree, &base_ref).await?.is_empty()
  {
    Some(resolve_draft_pr_text(&ctx.worktree, published, options).await?)
  } else {
    None
  };
  let checked_text = pre_change_text.as_ref().or(post_change_text.as_ref());
  outbound_checks(home, &ctx.worktree, &ctx.repo_path, &ctx.branch_name, &base_ref, checked_text)
    .await?;
  step("publishing the task branch and its pull request");
  let (pr_url, pr_number) = if gated && !commits_ahead(&ctx.worktree, &base_ref).await?.is_empty() {
    let pr_text = resolve_draft_pr_text(&ctx.worktree, published, options).await?;
    push_task_branch(ctx, &ctx.branch_name).await?;
    // Tried again through a server error. Each try lists the open PRs before it creates one, so a create that took
    // effect under a lost answer is found and not repeated.
    let (pr_url, pr_number) = github_retry::retry_transient("the draft pull request", async || {
      ensure_draft_pr(ctx, &ctx.repo, published, &pr_text).await
    })
    .await?;
    (Some(pr_url), pr_number)
  } else {
    (None, 0)
  };
  let record = LandingRecord {
    state: STATE_WAITING.to_string(),
    repo: ctx.repo.clone(),
    base: published.to_string(),
    sha,
    pr_url,
    checks: Vec::new(),
    head_pushed_at,
    pushed_at: None,
    rebase_retries: retries,
    queue_ref,
    base_before: None,
    fix_rounds,
    conflict_rounds,
    prior_write,
    approved_sha,
    new_failures: None,
    screenshot_check: Some(screenshot_check),
    error: None,
  };
  // The record comes first: the queued command reads it before it writes main, and a repeat call re-arms from it when
  // the registration failed.
  step("registering the queued command");
  write_landing_record(&ctx.session_dir, &record)?;
  land_queue::arm_landing(
    &ctx.queue_site(),
    &ctx.queue_owner(),
    u64::try_from(pr_number)?,
    &record.sha,
  )
  .await?;
  if let Some(line) = unreviewed {
    notice::announce(&ctx.worktree, record.pr_url.as_deref(), &line).await;
  }
  Ok(record)
}

/// Whether a landing state means the head is on the base branch.
pub(crate) fn is_landed(state: &str) -> bool {
  state == STATE_LANDED || state == STATE_LANDED_NO_CI
}

/// The GitHub remote of production. It keeps the ETags of its CI-watch reads, so a poll of an unchanged check list is a
/// conditional read.
#[derive(Default)]
pub(crate) struct GitHub {
  reads: EtagCache,
}

impl LandRemote for GitHub {
  async fn observed_runs(&self, ctx: &TaskLanding, sha: &str) -> anyhow::Result<RunsRead> {
    let workflows = shared::workflow_files_at(&ctx.worktree, sha).await?;
    github_retry::observed_runs(&ctx.worktree, &self.reads, &ctx.repo, sha, &workflows).await
  }

  async fn run_jobs(&self, ctx: &TaskLanding, jobs_url: &str) -> anyhow::Result<PagedRead> {
    github_retry::run_jobs(&ctx.worktree, &self.reads, jobs_url).await
  }

  async fn failing_tests(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> anyhow::Result<Option<JobFailures>> {
    github_retry::failing_tests(&ctx.worktree, &ctx.repo, run).await
  }

  async fn failed_steps(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> anyhow::Result<Vec<String>> {
    github_retry::failed_steps(&ctx.worktree, &ctx.repo, run).await
  }

  async fn job_log(&self, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<String> {
    github_retry::job_log(&ctx.worktree, &ctx.repo, run).await
  }

  async fn job_annotations(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> anyhow::Result<PagedRead> {
    github_retry::job_annotations(&ctx.worktree, &self.reads, &ctx.repo, run.id).await
  }

  async fn rerun_job(&self, ctx: &TaskLanding, run: &ObservedRun) -> anyhow::Result<()> {
    job_rerun::github_rerun(&ctx.worktree, &ctx.repo, &self.reads, run).await
  }

  async fn close_task_prs(
    &self,
    ctx: &TaskLanding,
    published: &str,
    sha: &str,
  ) -> anyhow::Result<()> {
    // Each try lists the task's open PRs again first, so a try after a lost answer closes only what is still open.
    github_retry::retry_transient("closing the task's pull requests", async || {
      close_task_prs(ctx, published, sha).await
    })
    .await
  }

  async fn ready_pr(&self, ctx: &TaskLanding, pr_url: &str) -> anyhow::Result<()> {
    shared::ready_pr_before_write(ctx, pr_url).await
  }

  async fn merge_pr(
    &self,
    ctx: &TaskLanding,
    pr_url: &str,
    sha: &str,
    text: &shared::CommitText,
  ) -> anyhow::Result<shared::PrMerge> {
    pr_merge::merge_on_github(ctx, pr_url, sha, text).await
  }

  async fn pr_text(&self, ctx: &TaskLanding, pr_url: &str) -> anyhow::Result<ResolvedPrText> {
    squash::read_pr_text(&ctx.worktree, pr_url).await
  }
}

/// The gate of a pull request's head for a queued merge.
pub async fn pr_head_gate(
  worktree: &Path,
  repo: &str,
  base_branch: &str,
  sha: &str,
  cadence: Cadence,
  limit_secs: i64,
) -> anyhow::Result<PrHeadGate> {
  let ctx = TaskLanding::for_pull_request(worktree, repo, base_branch);
  let since = now_rfc3339();
  head_gate::judge_pr_head(
    &GitHub::default(),
    &ctx,
    sha,
    Watch { since: &since, cadence, limit_secs },
  )
  .await
}

/// The command `charliebot land queue run --sha` runs: enters the queue, takes the turn when it is the earliest entry,
/// rebases, and writes `main` in one atomic push that also releases the turn and the entry.
/// It then records the written commit as landed at once. The caller check runs first.
pub async fn run_queued(
  registry: &RuntimeHooks,
  home: &Path,
  task_session_id: &str,
  sha: &str,
  caller_run_token: Option<&str>,
  cadence: Cadence,
) -> anyhow::Result<QueueEnd> {
  crate::landing_caller::refuse_land_caller(home, caller_run_token, Some(task_session_id))?;
  let session_cgroup = SessionCgroupConfig::from_config(&registry.load_config(home)?);
  let ctx = TaskLanding::load(home, task_session_id, &session_cgroup).await?;
  queued_landing(&ctx, registry, home, sha, &GitHub::default(), cadence).await
}

/// The queued landing of one task, over the remote `R`, in a scratch worktree of its own at `start_sha`. A SIGTERM or
/// SIGINT ends it with an error. Every end releases the queue entry this command holds, and an error ends its `waiting`
/// record as `landing-error` with its cause (`record::end_queued`). The scratch worktree is removed when this
/// returns, on every exit path.
async fn queued_landing<R: LandRemote>(
  ctx: &TaskLanding,
  registry: &RuntimeHooks,
  home: &Path,
  start_sha: &str,
  remote: &R,
  cadence: Cadence,
) -> anyhow::Result<QueueEnd> {
  // The listeners exist before the worktree does, so a stop that arrives while it is made is still seen.
  let mut terminate = signal(SignalKind::terminate()).context("could not listen for SIGTERM")?;
  let mut interrupt = signal(SignalKind::interrupt()).context("could not listen for SIGINT")?;
  // The claim and the sha that the record names live outside the body that a stop cancels, so both are there to end
  // the command on every exit.
  let mut held = Held { claim: None, entering: None, sha: start_sha.to_string() };
  // Only the head `charliebot land` recorded may run: a `--sha` that names any other commit never passed the landing's
  // checks, including the review-start comparison, so the call is refused before a scratch worktree exists.
  record::require_queued_head(&ctx.session_dir, start_sha)?;
  let scratch =
    match LandingWorktree::add(&ctx.repo_path, &landing_worktree::root_in(home), start_sha).await {
      Ok(scratch) => scratch,
      Err(error) => return record::end_queued(&ctx.session_dir, &held.sha, Err(error)),
    };
  let scratch_ctx = TaskLanding { worktree: scratch.path().to_path_buf(), ..ctx.clone() };
  let end = tokio::select! {
    end = queued_landing_in(&scratch_ctx, registry, home, start_sha, remote, cadence, &mut held) => end,
    _ = terminate.recv() => Err(anyhow::anyhow!("the queued landing of {start_sha} was stopped by SIGTERM")),
    _ = interrupt.recv() => Err(anyhow::anyhow!("the queued landing of {start_sha} was stopped by SIGINT")),
  };
  // A queue step found this process on a replaced binary. The re-executed command resumes the entry that `held` names,
  // so this end writes no record and releases nothing.
  if end.as_ref().is_err_and(|error| error.is::<ReleaseReplaced>()) {
    scratch.remove().await;
    return end;
  }
  let end = match held.claim.as_mut() {
    Some(claim) => claim.release_on_end(end).await,
    None => match held.entering.take() {
      Some((site, pr, owner)) => {
        land_queue::merge::release_entered(&site, &owner, pr, start_sha, end).await
      }
      None => end,
    },
  };
  scratch.remove().await;
  let end = record::end_queued(&ctx.session_dir, &held.sha, end);
  // The record, not `end`, tells whether the head landed: a step after the write can still fail.
  match record::read_landing_record(&ctx.session_dir) {
    Ok(Some(record)) if is_landed(&record.state) => {
      tokio::select! {
        () = pre_land::remove_checkout(ctx, pre_land::PRE_LAND_TIMEOUT) => {}
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
      }
    }
    Ok(_) => {}
    Err(error) => eprintln!("warning: the pre-land checkout is not removed: {error:#}"),
  }
  end
}

/// What a queued command holds until `queued_landing` ends it: the queue claim it entered, and the sha that its landing
/// record names. That sha is the queued head until the command writes main; from then on it is the commit it wrote, so a
/// stop or error after the write ends that record (`record::end_queued`).
struct Held {
  claim: Option<Claim>,
  /// The site, PR and owner of the entry that the enter is about to push. A stop can end the enter after its push
  /// reached origin and before the claim comes back, so an end with no claim removes that entry.
  entering: Option<(Site, u64, String)>,
  sha: String,
}

/// The body of a queued landing, which runs in `ctx.worktree`: the scratch worktree that `queued_landing` made.
/// The claim it enters and the sha its record names are left in `held`, which `queued_landing` ends on every end.
async fn queued_landing_in<R: LandRemote>(
  ctx: &TaskLanding,
  registry: &RuntimeHooks,
  home: &Path,
  start_sha: &str,
  remote: &R,
  cadence: Cadence,
  held: &mut Held,
) -> anyhow::Result<QueueEnd> {
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  let prev = read_landing_record(&ctx.session_dir)?.ok_or_else(|| {
    anyhow::anyhow!(
      "{} holds no landing record; `charliebot land` writes it before the queue runs",
      ctx.session_dir.display()
    )
  })?;
  let pr = match prev.pr_url.as_deref() {
    Some(url) => shared::parse_pr_url(url)?.1,
    None => 0,
  };
  let gated = matches!(
    gate_applicability(&ctx.repo_path, &ctx.worktree, &published, start_sha).await?,
    GateApplicability::Applies
  );
  let lane = Lane { ctx, registry, home, prev: &prev, gated, cadence, queued: start_sha };
  let site = ctx.queue_site();
  let owner = ctx.queue_owner();
  let mut round = Round {
    sha: start_sha.to_string(),
    head_pushed_at: carried_pushed_at(Some(&prev), start_sha, &now_rfc3339()),
    retries: prev.rebase_retries,
  };

  // A replacement binary rechecks the head before it starts heartbeats. Free the entry
  // during that check so a rate limit cannot strand the first waiter until pruning.
  let token = owner.token()?;
  let resumed = if gated && let Some(key) = &prev.queue_ref {
    let entry = EntryName::parse(key)?;
    anyhow::ensure!(entry.pr == pr && entry.owner == token, "unexpected queue entry {key}");
    land_queue::merge::release_entered(&site, &token, pr, start_sha, Ok(())).await?;
    Some(entry)
  } else {
    None
  };
  let order_ms = match entry_checks::queue_order(&lane, &round, remote).await? {
    Ok(order_ms) => order_ms,
    Err(end) => return Ok(end),
  };
  let name = resumed.unwrap_or_else(|| EntryName::from_order(order_ms, pr, &token));
  held.entering = Some((site.clone(), name.pr, name.owner.clone()));
  // The enter and the turn share one bound. A failed queue read that the wait can retry keeps the entry.
  let started = Instant::now();
  let entered =
    land_queue::merge::poll_within(started, ctx.queue_wait.bound, cadence, async || {
      land_queue::reexec::checkpoint()?;
      Claim::enter_or_resume(&site, &name, &round.sha).await.map(Some)
    })
    .await?;
  let claim = held.claim.insert(entered);
  let mut waiting = stopped_record(&lane, &round, STATE_WAITING);
  waiting.queue_ref = Some(claim.holder.clone());
  if !write_queued_record(&ctx.session_dir, start_sha, &waiting)? {
    return Ok(QueueEnd::Superseded);
  }
  let turned = land_queue::merge::poll_within(started, ctx.queue_wait.bound, cadence, async || {
    land_queue::reexec::checkpoint()?;
    if superseded(&ctx.session_dir, start_sha)? {
      return Ok(Some(false));
    }
    match land_queue::turn_step(claim, cadence).await {
      Ok(Step::Held) => Ok(Some(true)),
      Ok(Step::Waiting) => Ok(None),
      Err(error) => {
        // A newer landing call may have replaced the entry between the record check and the heartbeat.
        if superseded(&ctx.session_dir, start_sha)? {
          return Ok(Some(false));
        }
        Err(error)
      }
    }
  })
  .await?;
  if !turned {
    return Ok(QueueEnd::Superseded);
  }

  hold_and_publish(&lane, remote, claim, &mut round, &mut held.sha).await
}

/// The rounds of a turn holder: rebase onto main and write `main` in one push that also releases
/// the turn and the entry. A refused write that moved main starts another round.
async fn hold_and_publish<R: LandRemote>(
  lane: &Lane<'_>,
  remote: &R,
  claim: &mut Claim,
  round: &mut Round,
  record_sha: &mut String,
) -> anyhow::Result<QueueEnd> {
  let ctx = lane.ctx;
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  for _ in 0..MAX_LANDING_ROUNDS {
    if superseded(&ctx.session_dir, lane.queued)? {
      claim.release().await?;
      return Ok(QueueEnd::Superseded);
    }
    fetch_base(&ctx.worktree, &published).await?;
    // One read of main for the round: the rebase, the squash and the write's lease all name this sha, so the write
    // lands on the base the head was built on, and a main that moved since the read refuses the write.
    let tested_base = squash::pinned_base(&ctx.worktree, &published).await?;
    let waiting = stopped_record(lane, round, STATE_WAITING);
    if let Some(end) = already_landed::try_finish(
      remote,
      ctx,
      claim,
      waiting,
      &tested_base,
      lane.queued,
      &published,
      lane.gated,
      record_sha,
    )
    .await?
    {
      return Ok(end);
    }
    match rebase_onto_base(&ctx.worktree, &tested_base, None, true).await? {
      RebaseStep::Conflict => {
        let conflict = rebase_conflict::capture(&ctx.worktree, &tested_base).await;
        abort_rebase(&ctx.worktree).await;
        claim.release().await?;
        let outcome = conflict?.outcome(lane.prev.conflict_rounds);
        let record = LandingRecord {
          error: Some(outcome.cause),
          ..stopped_record(lane, round, outcome.state)
        };
        if !write_queued_record(&ctx.session_dir, lane.queued, &record)? {
          return Ok(QueueEnd::Superseded);
        }
        return Ok(QueueEnd::Record(Box::new(record)));
      }
      RebaseStep::UpToDate => {}
      RebaseStep::Rewrote | RebaseStep::Squash => round.retries += 1,
    }
    squash::squash_queued(ctx, &tested_base, lane.prev.pr_url.as_deref(), remote).await?;
    let head = head_sha(&ctx.worktree).await?;
    if head != round.sha {
      round.sha = head;
      round.head_pushed_at = Some(now_rfc3339());
      if let Renewal::Removed(err) = claim.renew_on(&round.sha).await? {
        // A newer landing call replaced this head's entry; the worktree's branch holds the head it serves.
        tracing::info!(
          target: "charliebot_tasks",
          holder = %claim.holder,
          error = %err,
          "land_queue_heartbeat_superseded"
        );
        claim.release().await?;
        return Ok(QueueEnd::Superseded);
      }
    }
    if let Some(end) = rebase_gate::stop_if_changed(lane, claim, round, &published).await? {
      return Ok(end);
    }
    // The status route is read before the write, so a route that cannot be read refuses the landing while main still
    // holds its base. Only the status write itself waits for the push (`post_written_status`).
    let route = write_credential::status_route(
      ctx.origin_on_github,
      ctx.charliebot_repo.as_deref(),
      &ctx.repo,
      lane.registry,
      lane.home,
    )?;
    // GitHub marks the task's PR merged only when the commit the write lands is the head its branch holds: the queued
    // head, which the branch keeps while no round rewrote it. A rewritten head's PR keeps the queued sha, which main
    // never holds, so the write leaves it for `close_task_prs` to close instead of marking it ready.
    if lane.gated && round.sha == lane.queued {
      let pr_url = lane.prev.pr_url.as_deref().context("gated landing has no pull request")?;
      if let Some(end) = github_retry::ready_pr(lane, claim, remote, round, pr_url).await? {
        return Ok(end);
      }
    }
    let pushed = match github_retry::push_to_main(lane, claim, round, &tested_base).await? {
      Ok(pushed) => pushed,
      Err(end) => return Ok(end),
    };
    match pushed {
      Pushed::Done => {
        claim.landed();
        return settle_written(lane, remote, round, &tested_base, record_sha, &route).await;
      }
      Pushed::Refused(err) => {
        if push_rejection_kind(&err) == PushRejection::RepositoryRules {
          if lane.gated
            && let Some(pr_url) = lane.prev.pr_url.as_deref()
          {
            return match pr_merge::finish(lane, remote, claim, round, pr_url, &tested_base).await? {
              Ok(base) => settle_written(lane, remote, round, &base, record_sha, &route).await,
              Err(end) => Ok(end),
            };
          }
          claim.release().await?;
          let record = stopped_record(lane, round, STATE_PR_MERGE_REQUIRED);
          if !write_queued_record(&ctx.session_dir, lane.queued, &record)? {
            return Ok(QueueEnd::Superseded);
          }
          return Ok(QueueEnd::Record(Box::new(record)));
        }
        let tip = remote_main_tip(&ctx.worktree, &published).await?;
        if tip == tested_base {
          claim.release().await?;
          anyhow::bail!(
            "the landing queue refused the write of {} to {published}: {err}",
            round.sha
          );
        }
        tracing::info!(target: "charliebot_tasks", base_tip = %tip, "land_queue_main_moved_rebase");
      }
    }
  }
  claim.release().await?;
  anyhow::bail!(
    "main kept moving past {MAX_LANDING_ROUNDS} landing rounds; run `charliebot land` again when main settles"
  )
}

/// The record of a landing whose commit is on main, written while the turn is released. A gated head's checks were
/// cleared before the queue (`head_gate`), so the write records `landed` at once and reads no check of the written
/// commit: main's own CI is `scripts/release.sh`'s gate. A landing whose head the gate does not hold records
/// `landed-no-ci`. A newer call that replaced the record keeps the session's record, and this call still returns the
/// record of the commit that main holds.
/// `record_sha` names the sha the record holds: the queued head until this write, then the written commit. Every write
/// after the `waiting` record names the written commit, because the rebase or squash may have changed the queued head.
async fn settle_written<R: LandRemote>(
  lane: &Lane<'_>,
  remote: &R,
  round: &Round,
  tested_base: &str,
  record_sha: &mut String,
  route: &StatusRoute,
) -> anyhow::Result<QueueEnd> {
  let ctx = lane.ctx;
  let published = review_text::review_published_branch(&ctx.base_branch).to_string();
  let state = if lane.gated { STATE_LANDED } else { STATE_LANDED_NO_CI };
  let record = LandingRecord {
    pushed_at: Some(now_rfc3339()),
    base_before: Some(tested_base.to_string()),
    ..stopped_record(lane, round, state)
  };
  // main holds the commit whether or not a newer call replaced the record, which that call keeps.
  if !write_queued_record(&ctx.session_dir, record_sha.as_str(), &record)? {
    tracing::info!(
      target: "charliebot_tasks",
      sha = %record.sha,
      state = %record.state,
      "land_queue_written_superseded"
    );
  }
  *record_sha = record.sha.clone();
  post_written_status(lane, route, &record.sha).await;
  remote.close_task_prs(ctx, &published, &record.sha).await.map_err(|error| {
    anyhow::anyhow!(
      "{published} holds {} and landing.json reads {}, but {error:#}",
      record.sha,
      record.state
    )
  })?;
  Ok(QueueEnd::Record(Box::new(record)))
}

/// Posts the `charliebot/screenshots` status of the commit that `main` now holds, on the route read before the write.
/// The write already landed, so a status that fails only warns: the record still reads landed and the task's PRs still
/// close.
async fn post_written_status(lane: &Lane<'_>, route: &StatusRoute, sha: &str) {
  let ctx = lane.ctx;
  match route {
    StatusRoute::Write(commands) => {
      let posted = github_retry::retry_transient("the commit status", async || {
        status_post::write_success(&ctx.status_api, commands, &ctx.repo, sha).await
      })
      .await;
      // `charliebot land` installs no log subscriber, so the warning goes to its stderr.
      if let Err(error) = posted {
        eprintln!("{}", status_post::failed_line(sha, &error));
      }
    }
    StatusRoute::NoReader => eprintln!("{}", status_post::no_reader_line(sha, &ctx.repo)),
    StatusRoute::NoGithub => {}
  }
}

/// The PR body a landing is judged on: the explicit body, else the body of the branch's single commit. A branch of
/// several commits without an explicit body has none (`report_body`).
async fn report_body(
  worktree: &Path,
  published_base: &str,
  options: &LandOptions,
) -> anyhow::Result<Option<String>> {
  if let Some(body) = &options.body {
    return Ok(Some(body.clone()));
  }
  let commits = commits_ahead(worktree, &remote_ref(published_base)).await?;
  Ok(match commits.as_slice() {
    [single] => Some(single.body.clone()),
    _ => None,
  })
}

/// Appends each View line to the head commit's trailer block, before the push.
async fn carry_view_trailers(worktree: &Path, views: &[ViewLine]) -> anyhow::Result<()> {
  if views.is_empty() {
    return Ok(());
  }
  let (ok, message, err) =
    git::git_stdout(worktree, &["log", "-1", "--format=%B"], GIT_READ_TIMEOUT, "git log").await;
  if !ok {
    anyhow::bail!("reading the head commit message failed in {}: {err}", worktree.display());
  }
  let missing: Vec<&ViewLine> = views
    .iter()
    .filter(|view| !message.lines().any(|line| line.trim() == view.to_string()))
    .collect();
  if missing.is_empty() {
    return Ok(());
  }
  let mut amended = message.trim_end().to_string();
  amended.push_str("\n\n");
  for view in missing {
    amended.push_str(&format!("{view}\n"));
  }
  // `--only` with no path rewrites the message alone: a staged file stays staged, out of the commit.
  let args = ["commit", "--amend", "--only", "-q", "-m", amended.as_str()];
  let (ok, _, err) =
    git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git commit --amend").await;
  if !ok {
    anyhow::bail!(
      "writing the View trailers into the head commit failed in {}: {err}",
      worktree.display()
    );
  }
  Ok(())
}

async fn abort_rebase(worktree: &Path) {
  let (ok, _, err) =
    git::git_stdout(worktree, &["rebase", "--abort"], GIT_WRITE_TIMEOUT, "git rebase --abort")
      .await;
  if !ok {
    tracing::warn!(target: "charliebot_tasks", worktree = %worktree.display(), error = %err, "land_rebase_abort_failed");
  }
}

/// The one rebase step: a rebase onto the base tip only when the tip is not already an ancestor,
/// so an unchanged head keeps its sha and its clocks. A branch that holds a merge is not rebased
/// (`RebaseStep::Squash`).
async fn rebase_onto_base(
  worktree: &Path,
  base_ref: &str,
  replay_from: Option<&str>,
  reverted: bool,
) -> anyhow::Result<RebaseStep> {
  if history::holds_base_tip(worktree, base_ref).await? {
    return Ok(RebaseStep::UpToDate);
  }
  if history::has_merge(worktree, base_ref).await? {
    return Ok(RebaseStep::Squash);
  }
  // Git's patch-id skip drops a commit that main already took, which keeps a later edit of main in place. For a
  // reverted write that skip would leave the change out, so the rebase then applies each commit again.
  let mut args = vec!["rebase"];
  if reverted {
    args.push("--reapply-cherry-picks");
  }
  match replay_from {
    Some(from) => args.extend(["--onto", base_ref, from]),
    None => args.push(base_ref),
  }
  let (ok, out, err) = git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git rebase").await;
  if ok {
    return Ok(RebaseStep::Rewrote);
  }
  let detail = format!("{out}\n{err}");
  if detail.contains("CONFLICT") || detail.contains("could not apply") {
    return Ok(RebaseStep::Conflict);
  }
  anyhow::bail!("git rebase {base_ref} failed in {}: {err}", worktree.display());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RebaseStep {
  Rewrote,
  UpToDate,
  Conflict,
  /// The base moved past a branch that holds a merge. The branch is not rebased, since a rebase would replay its
  /// merges: the squash step writes its one commit on the base instead.
  Squash,
}

/// Whether a rebase that rewrote the head counts as a retry: the landing's first rebase of a task
/// without a previous round is the initial base, not a loss against main; every later rewrite —
/// a push rejection's re-rebase, or a rebase after main moved — counts one.
fn rewrite_counts_as_retry(prev: Option<&LandingRecord>, first_round: bool) -> bool {
  !(first_round && prev.is_none())
}

/// The clock start a round carries: the same head sha keeps the previous round's push time, every
/// new sha — a rebase's rewrite or a reviewer's fix commit — starts both clocks again.
fn carried_pushed_at(prev: Option<&LandingRecord>, sha: &str, now: &str) -> Option<String> {
  match prev.filter(|record| record.sha == sha) {
    Some(record) => record.head_pushed_at.clone().or_else(|| Some(now.to_string())),
    None => Some(now.to_string()),
  }
}

async fn resolve_draft_pr_text(
  worktree: &Path,
  published_base: &str,
  options: &LandOptions,
) -> anyhow::Result<ResolvedPrText> {
  options.validate()?;
  let commits = if options.title.is_none() || options.body.is_none() {
    commits_ahead(worktree, &remote_ref(published_base)).await?
  } else {
    Vec::new()
  };
  resolve_pr_text(&commits, options)
}

/// The one draft PR the landing keeps: reused when one is open for the task branch, created
/// otherwise. Returns `(url, number)`.
async fn ensure_draft_pr(
  ctx: &TaskLanding,
  repo: &str,
  published_base: &str,
  text: &ResolvedPrText,
) -> anyhow::Result<(String, i64)> {
  let existing = open_task_prs(ctx, repo).await?.into_iter().next();
  let pr = match existing {
    Some(pr) => pr,
    None => match create_draft_pr(ctx, repo, published_base, text).await {
      Ok(created) => return Ok((created.url, created.number)),
      Err(create_error) => {
        let concurrent = open_task_prs(ctx, repo).await.map_err(|list_error| {
          anyhow::anyhow!(
            "creating the draft PR failed: {create_error:#}; checking for an open PR failed: {list_error:#}"
          )
        })?;
        let Some(pr) = concurrent.into_iter().next() else { return Err(create_error) };
        tracing::info!(target: "charliebot_tasks", branch = %ctx.branch_name, error = %create_error, "land_pr_create_raced");
        pr
      }
    },
  };
  if pr.title != text.title || pr.body != text.body {
    // `gh pr edit` fails on gh 2.101 before its write (the Projects (classic) lookup), so an open PR's
    // title and body go through the REST pull endpoint.
    gh_stdout(
      &ctx.worktree,
      &[
        "api",
        &pull_path(repo, pr.number),
        "-X",
        "PATCH",
        "-f",
        &format!("title={}", text.title),
        "-f",
        &format!("body={}", text.body),
      ],
    )
    .await?;
  }
  Ok((pr.url, pr.number))
}

async fn create_draft_pr(
  ctx: &TaskLanding,
  repo: &str,
  published_base: &str,
  text: &ResolvedPrText,
) -> anyhow::Result<OpenPr> {
  let created = gh_json(
    &ctx.worktree,
    &[
      "api",
      &pulls_path(repo),
      "-X",
      "POST",
      "-f",
      &format!("title={}", text.title),
      "-f",
      &format!("body={}", text.body),
      "-f",
      &format!("head={}", ctx.branch_name),
      "-f",
      &format!("base={published_base}"),
      // `-F` sends the JSON boolean; `-f` would send the string "true".
      "-F",
      "draft=true",
    ],
  )
  .await?;
  parse_open_pr(&created)
}

/// Leave no open PR of the task branch once the base branch holds *sha*.
///
/// GitHub marks a PR merged when its head sha reaches the base branch. The task branch holds the queued sha, so its
/// PR merges on GitHub's side only when the write needed no rebase; the call waits `PR_MERGE_WAIT` for that mark.
/// Every PR still open — a rebased head's, whose sha the base never holds — is closed
/// with a comment naming the landed sha. GitHub's own merge mark can overtake a close and refuse
/// it, so the read-back after the closes is the verdict. A task branch absent from origin has no
/// open PR, because GitHub closes a PR whose head branch is deleted, so that landing calls no `gh`.
/// An origin that is not on GitHub has no PR to close, so that landing calls no `gh` either.
async fn close_task_prs(ctx: &TaskLanding, published: &str, sha: &str) -> anyhow::Result<()> {
  if !ctx.origin_on_github {
    return Ok(());
  }
  if origin_tip(ctx, &ctx.branch_name).await?.is_none() {
    return Ok(());
  }
  let deadline = tokio::time::Instant::now() + PR_MERGE_WAIT;
  let mut open = open_task_prs(ctx, &ctx.repo).await?;
  while open.iter().any(|pr| pr.head_sha == sha) && tokio::time::Instant::now() < deadline {
    tokio::time::sleep(PR_MERGE_POLL).await;
    open = open_task_prs(ctx, &ctx.repo).await?;
  }
  let comment = format!("Landed on `{published}` as {sha} by `charliebot land`.");
  let mut refusals = Vec::new();
  for pr in &open {
    if let Err(error) = comment_and_close(ctx, pr.number, &comment).await {
      // GitHub can mark the PR merged while the close runs, which refuses the close; the read-back decides.
      refusals.push(format!("#{}: {error:#}", pr.number));
    }
  }
  // Each PR is read by its number, since the pull list can lag behind a close.
  let mut left = Vec::new();
  for pr in &open {
    let endpoint = pull_path(&ctx.repo, pr.number);
    let read = gh_json(&ctx.worktree, &["api", &endpoint]).await?;
    let state = read["state"].as_str().with_context(|| format!("{endpoint} answered no state"))?;
    if state == "open" {
      left.push(format!("#{}", pr.number));
    }
  }
  if !left.is_empty() {
    anyhow::bail!(
      "PR {} of {} still reads open after the close ({})",
      left.join(", "),
      ctx.branch_name,
      refusals.join("; ")
    );
  }
  for refusal in &refusals {
    tracing::info!(target: "charliebot_tasks", branch = %ctx.branch_name, refusal = %refusal, "land_pr_close_refused");
  }
  Ok(())
}

async fn comment_and_close(ctx: &TaskLanding, number: i64, comment: &str) -> anyhow::Result<()> {
  let repo = &ctx.repo;
  let comments = issue_comments_path(repo, number);
  let body = format!("body={comment}");
  gh_stdout(&ctx.worktree, &["api", &comments, "-X", "POST", "-f", &body]).await?;
  let pull = pull_path(repo, number);
  gh_stdout(&ctx.worktree, &["api", &pull, "-X", "PATCH", "-f", "state=closed"]).await?;
  Ok(())
}

async fn open_task_prs(ctx: &TaskLanding, repo: &str) -> anyhow::Result<Vec<OpenPr>> {
  let owner = repo.split_once('/').with_context(|| format!("{repo} names no owner"))?.0;
  let listed = gh_json(
    &ctx.worktree,
    &[
      "api",
      &pulls_path(repo),
      "-X",
      "GET",
      "-f",
      "state=open",
      "-f",
      &format!("head={owner}:{}", ctx.branch_name),
      "-f",
      "per_page=100",
    ],
  )
  .await?;
  let rows = listed.as_array().context("GitHub's pull list is no array")?;
  // GitHub ignores a `head` filter that it cannot read and lists every open PR, so each row is checked here too.
  rows
    .iter()
    .filter(|row| {
      row["head"]["ref"].as_str() == Some(ctx.branch_name.as_str())
        && row["head"]["repo"]["full_name"]
          .as_str()
          .is_some_and(|name| name.eq_ignore_ascii_case(repo))
    })
    .map(parse_open_pr)
    .collect()
}

#[cfg(test)]
mod tests;

// Every test in this module launches git, and each credential check also launches the bash leak scanner. A test that
// launches a process is an integration test (dev/check-integration-ignores.mjs), so each carries
// #[ignore = "integration"]: the unit gate skips it, and the integration jobs run it.
#[cfg(test)]
mod synthetic_repo_tests;
