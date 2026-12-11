//! The pre-land check: the model-free tests that a base branch declares, run on the head before a landing writes it.
//!
//! The base declares the check by carrying `dev/check-pre-land.sh` at its tip, as it declares the leak scanner. The
//! landing runs the base's copy of the script, read from the base, on the head: a head that edits the script changes no
//! check that runs. A base without the script has no check. The head is tested as committed, so a worktree with
//! uncommitted changes to tracked files refuses: the script would test those changes instead. A failing script refuses
//! the landing and quotes the last lines of its output, which name each failed test.
//!
//! `check` runs in the session's worktree at a `land` call, before any push. `check_holding_turn` runs it on the
//! rebased head of a queued write while the command holds the landing turn. Its beats renew the turn for the length
//! of the run, and a renewal that ends the turn ends the run with that end.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::Context as _;
use tokio::process::{Child, Command};

use super::record::QueueEnd;
use super::shared::GIT_READ_TIMEOUT;
use crate::git;

/// The script that a base declares to run its pre-land check, relative to the repository root.
pub(crate) const PRE_LAND_CHECK: &str = "dev/check-pre-land.sh";
/// How long one run of the check may take before its landing refuses it.
const PRE_LAND_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// The last lines of the check's output that a refusal quotes.
const TAIL_LINES: usize = 40;
/// The changed tracked paths that a refusal lists.
const DIRTY_LINES: usize = 20;

/// Runs the check of `base` on the head of `worktree` when `base` declares one. A check that does not pass refuses the
/// landing.
pub(crate) async fn check(worktree: &Path, base: &str) -> anyhow::Result<()> {
  let Some(script) = declared_check(worktree, base).await? else {
    return Ok(());
  };
  let child = start(worktree, &script)?;
  let output = tokio::time::timeout(PRE_LAND_TIMEOUT, child.wait_with_output())
    .await
    .map_err(|_| timed_out())?
    .with_context(|| format!("waiting for {PRE_LAND_CHECK} in {}", worktree.display()))?;
  judge(output)
}

/// Runs the check of `base` on the head of `worktree` while the landing holds its turn. `renew` runs at each `beat`,
/// the turn's renewal interval, until the check ends. An end that `renew` returns stops the check and is the landing's
/// end. Returns `None` when the check passed or does not apply.
pub(crate) async fn check_holding_turn<F>(
  worktree: &Path,
  base: &str,
  beat: Duration,
  mut renew: F,
) -> anyhow::Result<Option<QueueEnd>>
where
  F: AsyncFnMut() -> anyhow::Result<Option<QueueEnd>>,
{
  let Some(script) = declared_check(worktree, base).await? else {
    return Ok(None);
  };
  let run = start(worktree, &script)?.wait_with_output();
  tokio::pin!(run);
  let mut beats = tokio::time::interval(beat);
  let deadline = tokio::time::sleep(PRE_LAND_TIMEOUT);
  tokio::pin!(deadline);
  loop {
    tokio::select! {
      output = &mut run => {
        let output = output.with_context(|| format!("waiting for {PRE_LAND_CHECK} in {}", worktree.display()))?;
        return judge(output).map(|()| None);
      }
      _ = beats.tick() => {
        if let Some(end) = renew().await? {
          return Ok(Some(end));
        }
      }
      _ = &mut deadline => return Err(timed_out()),
    }
  }
}

/// The script that `base` declares for the check, or None when the base declares none. The worktree must show no change
/// to a tracked file, since the check tests the head as committed; a base that declares no check is answered before the
/// worktree is read.
async fn declared_check(worktree: &Path, base: &str) -> anyhow::Result<Option<String>> {
  let spec = format!("{base}:{PRE_LAND_CHECK}");
  if !git::git_stdout(worktree, &["cat-file", "-e", &spec], GIT_READ_TIMEOUT, "git cat-file").await.0 {
    return Ok(None);
  }
  let (ok, dirty, err) =
    git::git_stdout(worktree, &["status", "--porcelain", "--untracked-files=no"], GIT_READ_TIMEOUT, "git status").await;
  if !ok {
    anyhow::bail!("git status failed in {}: {err}", worktree.display());
  }
  if !dirty.trim().is_empty() {
    let listed: Vec<&str> = dirty.lines().take(DIRTY_LINES).collect();
    anyhow::bail!(
      "landing refused before the write: the pre-land check tests the committed head, and {} has uncommitted \
       changes:\n{}",
      worktree.display(),
      listed.join("\n")
    );
  }
  let (ok, script, err) = git::git_stdout(worktree, &["show", &spec], GIT_READ_TIMEOUT, "git show").await;
  if !ok {
    anyhow::bail!("cannot read {spec}: {err}");
  }
  Ok(Some(script))
}

/// Starts `script`, the base's copy of the check, in `worktree`. The child ends with its run's future, so a dropped run
/// stops the check.
fn start(worktree: &Path, script: &str) -> anyhow::Result<Child> {
  Command::new("bash")
    .arg("-c")
    .arg(script)
    .current_dir(worktree)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .with_context(|| format!("cannot run {PRE_LAND_CHECK} in {}", worktree.display()))
}

/// The landing's refusal for a check that did not pass: the script's exit status and the last lines of its output.
fn judge(output: Output) -> anyhow::Result<()> {
  if output.status.success() {
    return Ok(());
  }
  let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
  let lines: Vec<&str> = text.lines().collect();
  let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
  anyhow::bail!("landing refused before the write: {PRE_LAND_CHECK} {}\n{tail}", output.status)
}

fn timed_out() -> anyhow::Error {
  anyhow::anyhow!(
    "landing refused before the write: {PRE_LAND_CHECK} did not end within {} minutes",
    PRE_LAND_TIMEOUT.as_secs() / 60
  )
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::path::PathBuf;
  use std::process::Command as StdCommand;
  use std::time::Instant;

  use super::*;

  fn git(repo: &Path, args: &[&str]) {
    let output = StdCommand::new("git").arg("-C").arg(repo).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  }

  /// A repository with one commit per entry of `scripts`: `Some(body)` writes the check with that body, `None` removes
  /// it.
  fn repo_with_checks(root: &Path, scripts: &[Option<&str>]) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir(&repo).expect("the repository directory is created");
    git(&repo, &["init", "-q", "-b", "main"]);
    for (index, body) in scripts.iter().enumerate() {
      let path = repo.join(PRE_LAND_CHECK);
      match body {
        Some(body) => {
          fs::create_dir_all(path.parent().expect("the check has a directory")).expect("the dev directory is created");
          fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).expect("the check is written");
          fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("the check is executable");
        }
        None => {
          if path.exists() {
            fs::remove_file(&path).expect("the check is removed");
          }
        }
      }
      git(&repo, &["add", "-A"]);
      let message = format!("check {index}");
      git(
        &repo,
        &["-c", "user.name=Synthetic", "-c", "user.email=synthetic@example.test", "commit", "-q", "--allow-empty"]
          .iter()
          .copied()
          .chain(["-m", message.as_str()])
          .collect::<Vec<_>>(),
      );
    }
    repo
  }

  #[tokio::test]
  async fn a_base_that_declares_no_check_runs_nothing() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The head's check would fail; the base declares none, so the landing never runs it.
    let repo = repo_with_checks(root.path(), &[None, Some("echo 'pre-land check failed: probe'\nexit 1")]);
    check(&repo, "HEAD~1").await.expect("an undeclared base has no check to refuse the landing");
  }

  #[tokio::test]
  async fn a_head_cannot_pass_a_base_check_it_edits() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    // The base's check fails and names the test; the head edits the script to pass. The base's copy runs.
    let repo = repo_with_checks(
      root.path(),
      &[Some("echo 'pre-land check failed: no_crate_has_a_module_cycle'\nexit 1"), Some("exit 0")],
    );
    let text = format!("{:#}", check(&repo, "HEAD~1").await.expect_err("the base's failing check refuses the head"));
    assert!(text.contains("no_crate_has_a_module_cycle"), "{text}");
    assert!(text.contains(PRE_LAND_CHECK), "{text}");
  }

  #[tokio::test]
  async fn a_passing_base_check_lands_the_head() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exit 0"), Some("exit 0")]);
    check(&repo, "HEAD~1").await.expect("the passing check lands the head");
  }

  #[tokio::test]
  async fn uncommitted_changes_to_a_tracked_file_refuse_before_the_check_runs() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exit 0"), Some("exit 0")]);
    fs::write(repo.join(PRE_LAND_CHECK), "#!/usr/bin/env bash\nexit 1\n").expect("the tracked file is edited");
    let text = format!("{:#}", check(&repo, "HEAD~1").await.expect_err("the dirty worktree refuses"));
    assert!(text.contains("uncommitted changes") && text.contains(PRE_LAND_CHECK), "{text}");
  }

  #[tokio::test]
  async fn an_untracked_file_does_not_refuse_the_head() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exit 0"), Some("exit 0")]);
    fs::write(repo.join("notes.txt"), "scratch\n").expect("the untracked file is written");
    check(&repo, "HEAD~1").await.expect("the committed head is what the check tests");
  }

  #[tokio::test]
  async fn a_renewal_that_ends_the_turn_stops_a_check_that_has_not_ended() {
    let root = tempfile::tempdir().expect("temporary directory is available");
    let repo = repo_with_checks(root.path(), &[Some("exec sleep 120"), Some("exit 0")]);
    let started = Instant::now();
    let ended = check_holding_turn(&repo, "HEAD~1", Duration::from_millis(10), async || Ok(Some(QueueEnd::Superseded)))
      .await
      .expect("the renewal ends the wait");
    assert!(matches!(ended, Some(QueueEnd::Superseded)), "the renewal's end is the landing's end");
    assert!(started.elapsed() < Duration::from_secs(60), "the check was not waited for: {:?}", started.elapsed());
  }
}
