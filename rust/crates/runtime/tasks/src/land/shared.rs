//! The landing's shared definitions: the venue and options a landing acts on, the PR text a branch supplies, and the
//! git and gh reads that supply it. `land.rs` runs the landing, `squash.rs` writes its one commit, and both read the
//! values here, so neither module imports the other.

use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::git::{REMOTE_NAME, heads_ref, strip_remote_ref};
use charliebot_core::github_rest;
use charliebot_core::repo_root::{REPO_ROOT_ENV, RepoRoot};
use charliebot_core::running_release::BINARY_NAME;
use charliebot_store::layout;
use charliebot_store::metadata::read_session_metadata;
use charliebot_store::run_records::{self, RunRecord};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::ci_gate::{ObservedRun, PagedRead, RunsRead};
use super::failure_key::JobFailures;
use super::watch_clock::RateLimited;
use crate::git;
use crate::github_api::{GhOutput, run_gh};
use crate::land_queue::merge::QueueWait;
use crate::land_queue::{self, Owner, Site};
use crate::landing_caller::ReviewGuard;
use crate::work_branch::TASK_BRANCH_PREFIX;

pub(super) const GIT_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const GIT_WRITE_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(120);

/// PR text supplied to `charliebot land`. On a gated path an omitted value derives from the task branch's single
/// commit. A branch of several commits needs both values on every path; a linear branch uses them in its squash commit.
/// `evidence_dir` holds the demo and the screenshots that a web page change's body names by file name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LandOptions {
  pub title: Option<String>,
  pub body: Option<String>,
  pub evidence_dir: Option<PathBuf>,
  /// The calling run's token, which the CLI reads from `CHARLIEBOT_RUN_TOKEN`. `None` for a call that no run makes.
  pub caller_run_token: Option<String>,
  /// The review guard of the verified caller: `land` sets it from a repo review run, so the default means the call came
  /// from no repo review run. `land_in` checks its record after a repeat call's settled return. A head that moved past
  /// the review start goes to `review_rebase`, which records it as `review-needed` unless it is the clean rebase.
  pub review: ReviewGuard,
  /// The caller confirms that a web page change which only adds logging, comments or catch bindings needs no screenshots.
  pub logging_only_confirmed: bool,
}

impl LandOptions {
  /// Explicit titles must contain non-whitespace text, and an explicit evidence directory must exist, before any
  /// landing work starts.
  pub fn validate(&self) -> anyhow::Result<()> {
    if self.title.as_deref().is_some_and(|title| title.trim().is_empty()) {
      anyhow::bail!("--title must not be empty");
    }
    if let Some(dir) = &self.evidence_dir
      && !dir.is_dir()
    {
      anyhow::bail!("--evidence-dir {} is not a directory", dir.display());
    }
    Ok(())
  }
}

/// The repo, base, branch, worktree and session directory one landing acts on, all from the task record. The worktree
/// is where the landing's git runs: the session's own, or a queued command's scratch worktree.
#[derive(Clone)]
pub(crate) struct TaskLanding {
  pub(crate) session_id: String,
  pub(crate) repo: String,
  /// Whether origin is a GitHub repository. Only a GitHub origin has PRs to close after a landing.
  pub(crate) origin_on_github: bool,
  /// The CharlieBot repository, `owner/name`, whose checkout `CHARLIEBOT_REPO_ROOT` names: the repository whose
  /// `charliebot/screenshots` status the gh gate reads. `None` where the origin is not GitHub or the variable is unset.
  pub(crate) charliebot_repo: Option<String>,
  /// The GitHub REST API that the status write posts to: `github_rest::API_BASE`, or a test's stand-in.
  pub(crate) status_api: String,
  pub(crate) worktree: PathBuf,
  pub(crate) repo_path: PathBuf,
  pub(crate) base_branch: String,
  pub(crate) branch_name: String,
  pub(crate) session_dir: PathBuf,
  /// The program that registers and cancels the queued command's wake.
  pub(crate) queue_program: PathBuf,
  /// The bounds of a queued landing's wait for the turn: `load` gives a wake its own, and a test shortens them.
  pub(crate) queue_wait: QueueWait,
  /// The session cgroup placement of the queued landing's wakes: the cgroup that the session's runs use, under the
  /// server's configured caps. Every caller of a landing passes the configuration of its own process.
  pub(crate) session_cgroup: SessionCgroupConfig,
}

impl TaskLanding {
  /// The venue of a check on a pull request's head, when no task session holds it: the repository, its base branch and
  /// the worktree that reads them. The checks and their base read need no other field, so the session fields stay
  /// empty, no landing writes through this venue, and it names no CharlieBot checkout: no status route reads it. With
  /// no session, it places no wake, so its cgroup placement is off.
  pub(crate) fn for_pull_request(worktree: &Path, repo: &str, base_branch: &str) -> Self {
    Self {
      session_id: String::new(),
      repo: repo.to_string(),
      origin_on_github: true,
      charliebot_repo: None,
      status_api: github_rest::API_BASE.to_string(),
      worktree: worktree.to_path_buf(),
      repo_path: worktree.to_path_buf(),
      base_branch: base_branch.to_string(),
      branch_name: String::new(),
      session_dir: PathBuf::new(),
      queue_program: PathBuf::new(),
      queue_wait: QueueWait::WAKE,
      session_cgroup: SessionCgroupConfig::disabled(),
    }
  }

  /// The queue's git side: the task's worktree, whose `origin` holds the queue refs.
  pub(super) fn queue_site(&self) -> Site {
    Site::with_read_limit(self.worktree.clone(), self.queue_wait.read_limit)
  }

  /// The queue's session side: the waiting entries carry this session, and its wakes are its triggers.
  pub(super) fn queue_owner(&self) -> Owner {
    Owner {
      session_id: self.session_id.clone(),
      session_dir: self.session_dir.clone(),
      worktree: self.worktree.clone(),
      program: self.queue_program.clone(),
      session_cgroup: self.session_cgroup.clone(),
    }
  }

  /// The newest run record that carries a branch and worktree names the landing, plus the task
  /// spec's repo and base. A run record inherits its predecessor's repo fields, so the newest
  /// record with a branch always names the live landing venue. `session_cgroup` places the session's wakes.
  pub(crate) async fn load(
    home: &Path,
    task_session_id: &str,
    session_cgroup: &SessionCgroupConfig,
  ) -> anyhow::Result<Self> {
    let session_dir = charliebot_core::config::sessions_dir_in(home).join(task_session_id);
    if !session_dir.is_dir() {
      anyhow::bail!("task session {task_session_id} does not exist in {}", home.display());
    }
    let meta_path = layout::metadata_path(&session_dir);
    let meta = read_session_metadata(&meta_path)
      .map_err(|error| anyhow::anyhow!("{}: {error}", meta_path.display()))?
      .ok_or_else(|| anyhow::anyhow!("{} has no session metadata", meta_path.display()))?;
    let task = meta
      .task
      .as_ref()
      .ok_or_else(|| anyhow::anyhow!("task {task_session_id} records no task spec"))?;
    let runs_dir = layout::runs_dir(&session_dir);
    let mut runs: Vec<RunRecord> = Vec::new();
    for entry in std::fs::read_dir(&runs_dir)
      .map_err(|error| anyhow::anyhow!("{}: {error}", runs_dir.display()))?
    {
      let entry = entry.map_err(|error| anyhow::anyhow!("{}: {error}", runs_dir.display()))?;
      let path = layout::run_metadata_path(&entry.path());
      match run_records::read_run_record_file(&path) {
        Ok(run) => runs.push(run),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(anyhow::anyhow!("{}: {error}", path.display())),
      }
    }
    runs.sort_by_key(|run| (run.started_at, run.id.clone()));
    let latest = runs
      .iter()
      .rev()
      .find(|run| {
        run.branch_name.as_deref().is_some_and(|branch| !branch.is_empty())
          && run.worktree_path.as_deref().is_some_and(|path| !path.is_empty())
      })
      .ok_or_else(|| {
        anyhow::anyhow!("task {task_session_id} has no run record with a branch and worktree")
      })?;
    let repo_path = task
      .repo_path
      .clone()
      .or_else(|| latest.repo_path.clone())
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow::anyhow!("task {task_session_id} records no repository"))?;
    // The work run records the landing base its start resolved to (`work_branch::landing_base`). The task
    // spec's base is the start point, which for a continuation is another task's branch, so the landing
    // never reads it.
    let base_branch = latest
      .base_branch
      .clone()
      .filter(|value| !value.is_empty())
      .ok_or_else(|| anyhow::anyhow!("task {task_session_id} records no landing base"))?;
    let worktree = latest.worktree_path.clone().expect("the filter keeps a worktree path");
    let branch_name = latest.branch_name.clone().expect("the filter keeps a branch name");
    Self::at_venue(
      task_session_id,
      session_dir,
      &repo_path,
      &worktree,
      &base_branch,
      &branch_name,
      session_cgroup,
    )
    .await
  }

  /// The landing context of a work run's delivery: the venue that the run recorded.
  pub(crate) async fn for_work(
    work: &RunRecord,
    session_dir: &Path,
    session_cgroup: &SessionCgroupConfig,
  ) -> anyhow::Result<Self> {
    let repo_path = work.repo_path.as_deref().context("the work run records no repository")?;
    let worktree = work.worktree_path.as_deref().context("the work run records no worktree")?;
    let branch_name = work.branch_name.as_deref().context("the work run records no branch")?;
    let base_branch = work.base_branch.as_deref().context("the work run records no base branch")?;
    Self::at_venue(
      &work.session_id,
      session_dir.to_path_buf(),
      repo_path,
      worktree,
      base_branch,
      branch_name,
      session_cgroup,
    )
    .await
  }

  /// The landing context of one venue: its task session, repository (named by origin's GitHub identity), worktree,
  /// base and branch.
  async fn at_venue(
    session_id: &str,
    session_dir: PathBuf,
    repo_path: &str,
    worktree: &str,
    base_branch: &str,
    branch_name: &str,
    session_cgroup: &SessionCgroupConfig,
  ) -> anyhow::Result<Self> {
    // A record written before the landing base was resolved from the owner holds the start point. Landing it would
    // write the task branch, so the landing refuses it and names the fix.
    anyhow::ensure!(
      !strip_remote_ref(base_branch).unwrap_or(base_branch).starts_with(TASK_BRANCH_PREFIX),
      "task {session_id} records task branch {base_branch} as its landing base, which is only a start point; dispatch \
       the task again with --base-branch set to the base that it lands on"
    );
    let (repo, origin_on_github) = git::origin_repo_info(Path::new(repo_path)).await?;
    Ok(Self {
      session_id: session_id.to_string(),
      repo,
      origin_on_github,
      // Only a GitHub origin has a status route that reads the CharlieBot repository, so only it reads the checkout.
      charliebot_repo: if origin_on_github { charliebot_repo().await? } else { None },
      status_api: github_rest::API_BASE.to_string(),
      worktree: PathBuf::from(worktree),
      repo_path: PathBuf::from(repo_path),
      base_branch: base_branch.to_string(),
      branch_name: branch_name.to_string(),
      session_dir,
      queue_program: PathBuf::from(BINARY_NAME),
      queue_wait: QueueWait::WAKE,
      session_cgroup: session_cgroup.clone(),
    })
  }
}

/// The CharlieBot repository, `owner/name`, that the checkout named by `CHARLIEBOT_REPO_ROOT` has as its origin, or
/// `None` where the variable is unset. The venue constructor calls it for a GitHub origin only, and the status route
/// reads the venue's field rather than the variable.
pub(super) async fn charliebot_repo() -> anyhow::Result<Option<String>> {
  let value = std::env::var_os(REPO_ROOT_ENV);
  if value.is_none() {
    return Ok(None);
  }
  let root = RepoRoot::new(value)?;
  let (repo, _) = git::origin_repo_info(root.path()).await?;
  Ok(Some(repo))
}

/// The title and body of the squash commit; `None` leaves GitHub the pull request's own.
pub(crate) type CommitText = Option<(String, String)>;

/// What one merge request came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrMerge {
  /// The base holds this commit.
  Merged(String),
  /// GitHub cannot merge yet: the base just moved, or it still computes whether the head merges.
  Busy(String),
  Refused(String),
}

/// The GitHub calls of a queued landing: CI reads, task PR updates, and the close of a landed branch's PRs. The queued
/// command takes its GitHub through this seam, so its queue protocol runs against a bare repository in tests.
pub(crate) trait LandRemote {
  /// The check runs of `sha`, each joined to its workflow run; `RateLimited` while GitHub's rate limit holds the read.
  fn observed_runs(
    &self,
    ctx: &TaskLanding,
    sha: &str,
  ) -> impl Future<Output = anyhow::Result<RunsRead>>;
  /// The jobs of the workflow run at `jobs_url`, each with its `created_at`; `RateLimited` while GitHub's rate limit
  /// holds the list.
  fn run_jobs(
    &self,
    ctx: &TaskLanding,
    jobs_url: &str,
  ) -> impl Future<Output = anyhow::Result<PagedRead>>;
  /// The annotations of the job of a check run, which say why GitHub cancelled it; `RateLimited` while GitHub's rate
  /// limit holds the list.
  fn job_annotations(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> impl Future<Output = anyhow::Result<PagedRead>>;
  /// Reruns the job of a check run that GitHub cancelled; GitHub then lists a newer run of the check on the commit.
  fn rerun_job(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> impl Future<Output = anyhow::Result<()>>;
  /// The failures of one job's JUnit reports; `None` when the job uploaded no report.
  fn failing_tests(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> impl Future<Output = anyhow::Result<Option<JobFailures>>>;
  /// The failed steps of one job; empty when no step of the job failed.
  fn failed_steps(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> impl Future<Output = anyhow::Result<Vec<String>>>;
  /// The plain-text log of one job.
  fn job_log(
    &self,
    ctx: &TaskLanding,
    run: &ObservedRun,
  ) -> impl Future<Output = anyhow::Result<String>>;
  fn close_task_prs(
    &self,
    ctx: &TaskLanding,
    published: &str,
    sha: &str,
  ) -> impl Future<Output = anyhow::Result<()>>;
  /// Mark the landing PR ready before the main write when GitHub has it in draft.
  fn ready_pr(&self, ctx: &TaskLanding, pr_url: &str) -> impl Future<Output = anyhow::Result<()>>;
  /// One request to squash-merge the landing PR at head `sha` (`pr_merge::merge_once`).
  fn merge_pr(
    &self,
    ctx: &TaskLanding,
    pr_url: &str,
    sha: &str,
    text: &CommitText,
  ) -> impl Future<Output = anyhow::Result<PrMerge>>;
  /// The title and body of a draft PR: the squash text of a queued head that holds several commits.
  fn pr_text(
    &self,
    ctx: &TaskLanding,
    pr_url: &str,
  ) -> impl Future<Output = anyhow::Result<ResolvedPrText>>;
}

pub(super) async fn gh_json(workdir: &Path, args: &[&str]) -> anyhow::Result<Value> {
  let stdout = gh_stdout(workdir, args).await?;
  serde_json::from_slice(&stdout)
    .map_err(|error| anyhow::anyhow!("gh {} printed no JSON: {error}", args.join(" ")))
}

pub(super) async fn gh_stdout(workdir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
  let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
  let output = run_gh(workdir, &owned).await?;
  if !output.success {
    anyhow::bail!("gh {} failed: {}", owned.join(" "), output.stderr.trim());
  }
  Ok(output.stdout)
}

pub(crate) fn now_rfc3339() -> String {
  OffsetDateTime::now_utc().format(&Rfc3339).expect("the RFC 3339 format accepts now")
}

/// The `owner/repo` and number of a PR URL of any GitHub host, `<scheme>://<host>/<owner>/<repo>/pull/<number>`.
pub(super) fn parse_pr_url(url: &str) -> anyhow::Result<(String, u64)> {
  let path = url.split(['?', '#']).next().unwrap_or_default().trim_end_matches('/');
  let parsed = path.split_once("://").and_then(|(_, rest)| {
    match rest.split('/').collect::<Vec<_>>().as_slice() {
      [host, owner, repo, "pull", number]
        if !host.is_empty() && !owner.is_empty() && !repo.is_empty() =>
      {
        Some((format!("{owner}/{repo}"), number.parse().ok()?))
      }
      _ => None,
    }
  });
  parsed.with_context(|| format!("{url} is no pull request URL"))
}

/// A main push can cause GitHub to merge the draft PR that the landing created. Mark it ready first so the merged PR
/// records a ready review state.
pub(super) async fn ready_pr_before_write(ctx: &TaskLanding, pr_url: &str) -> anyhow::Result<()> {
  let pr = parse_pr_url(pr_url)?.1;
  let run = |args: Vec<String>| async move { run_gh(&ctx.worktree, &args).await };
  ready_if_draft(&run, &ctx.repo, pr).await
}

/// Marks PR `pr` ready when it is a draft. The write holds the landing turn here, so a rate limit on the draft read
/// warns and the landing goes on, as `mark_ready` does.
pub(super) async fn ready_if_draft<Run, Fut>(run: &Run, repo: &str, pr: u64) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  match land_queue::pr_is_draft_once(run, repo, pr).await {
    Ok(true) => mark_ready(run, repo, pr).await,
    Ok(false) => Ok(()),
    Err(error) => {
      let limited = error.downcast::<RateLimited>()?;
      eprintln!("PR {pr} of {repo} was not marked ready, and the landing goes on: {limited}");
      Ok(())
    }
  }
}

/// Marks PR `pr` of `repo` ready. The mark only sets the review state of the PR that the write merges, and `gh pr
/// ready` has no REST form, so a rate limit warns and the landing goes on.
pub(super) async fn mark_ready<Run, Fut>(run: &Run, repo: &str, pr: u64) -> anyhow::Result<()>
where
  Run: Fn(Vec<String>) -> Fut,
  Fut: Future<Output = anyhow::Result<GhOutput>>,
{
  let args = ["pr", "ready", &pr.to_string(), "--repo", repo].map(str::to_string);
  let output = run(args.to_vec()).await?;
  if output.success {
    return Ok(());
  }
  if !output.stderr.to_ascii_lowercase().contains("rate limit") {
    anyhow::bail!("gh {} failed: {}", args.join(" "), output.stderr.trim());
  }
  eprintln!(
    "PR {pr} of {repo} was not marked ready, and the landing goes on: {}",
    output.stderr.trim()
  );
  Ok(())
}

/// One commit's subject and body from the branch range used to derive a gated PR description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CommitMessage {
  pub(super) subject: String,
  pub(super) body: String,
}

/// The writing guide that the refusal names when a branch holds several commits.
pub(super) const PR_TEXT_GENRE: &str = "skill writing-style, genre commits-and-prs";

/// PR text after applying explicit values to the commit-derived defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedPrText {
  pub(super) title: String,
  pub(super) body: String,
}

/// The non-merge commits the task branch holds ahead of `base`, a revision (a main sha or its remote-tracking ref), newest
/// first, each as its subject and body. A merge carries no work of its own, so the title and body rules and the squash
/// message count the work commits only.
pub(super) async fn commits_ahead(
  worktree: &Path,
  base: &str,
) -> anyhow::Result<Vec<CommitMessage>> {
  let range = format!("{base}..HEAD");
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["log", "--no-merges", "-z", "--format=%s%n%b", &range],
    GIT_READ_TIMEOUT,
    "git log",
  )
  .await;
  if !ok {
    anyhow::bail!("git log {range} failed: {err}");
  }
  Ok(parse_commit_messages(&out))
}

pub(super) fn parse_commit_messages(output: &str) -> Vec<CommitMessage> {
  output
    .split('\0')
    .filter(|record| !record.trim().is_empty())
    .map(|record| {
      let (subject, body) = record.split_once('\n').unwrap_or((record, ""));
      CommitMessage { subject: subject.to_string(), body: body.trim().to_string() }
    })
    .collect()
}

/// The title and body for a landing: explicit values win, and an omitted value derives from the single
/// commit. A branch of several commits has no one commit to derive them from, so it takes both values
/// from the caller.
pub(super) fn resolve_pr_text(
  commits: &[CommitMessage],
  options: &LandOptions,
) -> anyhow::Result<ResolvedPrText> {
  options.validate()?;
  if commits.len() > 1 {
    return match (&options.title, &options.body) {
      (Some(title), Some(body)) => Ok(ResolvedPrText { title: title.clone(), body: body.clone() }),
      _ => anyhow::bail!(
        "the branch has {} commits ahead of origin: a landing of several commits needs --title and --body \
         or --body-file, written by {}",
        commits.len(),
        PR_TEXT_GENRE
      ),
    };
  }
  let commit = commits.first();
  let title = match (&options.title, commit) {
    (Some(title), _) => title.clone(),
    (None, Some(commit)) => {
      if commit.subject.trim().is_empty() {
        anyhow::bail!("cannot derive a PR title from an empty commit subject");
      }
      commit.subject.clone()
    }
    (None, None) => {
      anyhow::bail!("cannot derive a PR title: the branch has no commits ahead of origin")
    }
  };
  let body = match (&options.body, commit) {
    (Some(body), _) => body.clone(),
    (None, Some(commit)) => commit.body.trim().to_string(),
    (None, None) => String::new(),
  };
  Ok(ResolvedPrText { title, body })
}
/// The workflow files declared at *rev*: `(path, content)` pairs for `.github/workflows/*.{yml,yaml}`.
/// A repository without that directory has none — the no-CI repository case, not an error. The directory is read by
/// pathspec, which exits 0 for a missing directory, so a git that exits non-zero, or cannot start, is a failure that
/// the error names: no caller reads it as a repository without workflow files.
pub(super) async fn workflow_files_at(
  workdir: &Path,
  rev: &str,
) -> anyhow::Result<Vec<(String, String)>> {
  const DIR: &str = ".github/workflows/";
  let (ok, out, err) = git::git_stdout(
    workdir,
    &["ls-tree", "--name-only", rev, "--", DIR],
    GIT_READ_TIMEOUT,
    "git ls-tree",
  )
  .await;
  if !ok {
    anyhow::bail!("the workflow files of {rev} cannot be read: {err}");
  }
  let mut files = Vec::new();
  for path in
    out.lines().map(str::trim).filter(|path| path.ends_with(".yml") || path.ends_with(".yaml"))
  {
    let (ok, content, err) =
      git::git_stdout(workdir, &["show", &format!("{rev}:{path}")], GIT_READ_TIMEOUT, "git show")
        .await;
    if !ok {
      anyhow::bail!("the workflow file {path} of {rev} cannot be read: {err}");
    }
    files.push((path.to_string(), content));
  }
  Ok(files)
}

/// The sha that `refs/heads/<published>` holds on origin.
pub(super) async fn remote_main_tip(worktree: &Path, published: &str) -> anyhow::Result<String> {
  let refname = heads_ref(published);
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["ls-remote", REMOTE_NAME, &refname],
    GIT_READ_TIMEOUT,
    "git ls-remote",
  )
  .await;
  if !ok {
    anyhow::bail!("git ls-remote origin {refname} failed: {err}");
  }
  out
    .split_whitespace()
    .next()
    .map(str::to_string)
    .ok_or_else(|| anyhow::anyhow!("origin has no {refname}"))
}

/// The sha of the worktree's HEAD.
pub(crate) async fn head_sha(worktree: &Path) -> anyhow::Result<String> {
  git::git_rev_parse(worktree, "HEAD")
    .await
    .ok_or_else(|| anyhow::anyhow!("HEAD does not resolve in {}", worktree.display()))
}

/// Fetches `published` from origin into `worktree`, retrying a passing failure. A failed fetch names the worktree and the
/// branch.
pub(crate) async fn fetch_base(worktree: &Path, published: &str) -> anyhow::Result<()> {
  let args = ["fetch", REMOTE_NAME, published];
  let fetch = || git::git_stdout(worktree, &args, GIT_WRITE_TIMEOUT, "git fetch");
  let (ok, _, err) = crate::fetch_retry::retry_fetch(
    crate::fetch_retry::FETCH_RETRY_PAUSE,
    crate::land_push::is_passing_base_fetch_failure,
    fetch,
  )
  .await;
  if !ok {
    anyhow::bail!("git fetch origin {published} failed in {}: {err}", worktree.display());
  }
  Ok(())
}

/// The most paths the refusal of an uncommitted change names.
const DIRTY_LINES: usize = 20;

/// Refuses a worktree that holds uncommitted changes to tracked files, and names them.
pub(crate) async fn refuse_uncommitted_changes(worktree: &Path) -> anyhow::Result<()> {
  let (ok, dirty, err) = git::git_stdout(
    worktree,
    &["status", "--porcelain", "--untracked-files=no"],
    GIT_READ_TIMEOUT,
    "git status",
  )
  .await;
  anyhow::ensure!(ok, "git status failed in {}: {err}", worktree.display());
  let listed: Vec<&str> = dirty.lines().take(DIRTY_LINES).collect();
  anyhow::ensure!(
    listed.is_empty(),
    "the worktree {} holds uncommitted changes to tracked files; commit or restore them before the delivery:\n{}",
    worktree.display(),
    listed.join("\n")
  );
  Ok(())
}
