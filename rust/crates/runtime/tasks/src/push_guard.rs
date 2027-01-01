//! The Git `pre-push` guard of a work run: which pushes a repository work run may make.
//!
//! The rule is the work-run push rule of `prompts/worker.md`: a work run pushes only its own task branch to `origin`,
//! without force, and nothing else. A work run of a task with a force-push grant may also force-push the granted branch
//! under a lease on its start tip (`force_push_grant`), except the default branch of a repository that
//! `github.direct_land_repos` does not list (`direct_landing::default_branch_refusal`). A script-run task, a verify task and a cold-read task push
//! nothing. The one other push is the landing queue's: a quick-edit run's `charliebot land queue pr-merge` pushes
//! `refs/land-turn/main` and the `refs/land-queue/` entries, and its push carries `LAND_QUEUE_PUSH_ENV`. A marked push
//! is judged by the queue rule alone (`queue_refusal`), so it grants no branch, tag or main push. A review run and a
//! manager turn pass every ref: their scripts push `refs/notes/review` and land through `charliebot land`.
//! Every run is refused a push into a branch that a worktree of the local repository it lands in has checked out
//! (`push_guard_checked_out`), since such a push would move that checkout under it.

use std::path::Path;
use std::process::{Command, Stdio};

use charliebot_core::git::{GIT_PROGRAM, REMOTE_NAME, ancestry_args, heads_ref};
use charliebot_core::run_kind::RunKind;
use charliebot_store::RunRecord;
use charliebot_store::metadata::TaskType;
use tokio::runtime::Builder;

use crate::caller_identity::CallerIdentity;
use crate::direct_landing;
use crate::land_queue::is_queue_ref;
use crate::push_guard_checked_out;

/// One line of the hook's stdin: `<local ref> <local sha> <remote ref> <remote sha>`.
pub(crate) struct PushLine<'a> {
  pub(crate) local_ref: &'a str,
  pub(crate) local_sha: &'a str,
  pub(crate) remote_ref: &'a str,
  pub(crate) remote_sha: &'a str,
}

/// Whether a work run of `task_type` may push its own task branch to `origin`: the implement and quick-edit workflows,
/// and a run whose record names no type. A script-run, verify or cold-read task has no push step. The push guard
/// refuses every other push, and the work prompt names the push only where this admits it.
pub fn task_type_allows_branch_push(task_type: Option<TaskType>) -> bool {
  matches!(task_type, None | Some(TaskType::Implement | TaskType::QuickEdit))
}

/// The refusal of the commit that a work run's `pre-commit` or `commit-msg` hook guards, or `None` to forward the
/// commit to the repository's own hook. A script-run task has no commit step, so its commits are refused. `repo` is the
/// canonical working tree the commit is made in, and `memory` the canonical profile memory repository, whose commits a
/// script-run task may still make: the memory repository is exempt whether or not a commit runs through this hook.
pub fn commit_refusal(caller: &CallerIdentity, repo: &Path, memory: &Path) -> Option<String> {
  if caller.run.kind != RunKind::Work || repo.starts_with(memory) {
    return None;
  }
  if caller.task.as_ref().and_then(|task| task.task_type) != Some(TaskType::ScriptRun) {
    return None;
  }
  Some(format!(
    "work run {} refuses this commit: a script-run task must not create commits. Report the result in the run; the \
     review run or the manager commits any change.",
    caller.run.id
  ))
}

/// The refusal of the push that `input` describes, or `None` when the push may run. `repo` is the directory the hook
/// runs in, where the fast-forward check reads history. `landing_queue` is whether the push carries the landing queue's
/// marker (`LAND_QUEUE_PUSH_ENV`), which judges it by the queue rule instead of the branch rule. `direct_land_repos`
/// reads `github.direct_land_repos`; only a push of the granted branch calls it.
pub fn refusal(
  caller: &CallerIdentity,
  remote_name: &str,
  remote_url: &str,
  input: &[u8],
  repo: &Path,
  landing_queue: bool,
  direct_land_repos: &dyn Fn() -> anyhow::Result<Option<Vec<String>>>,
) -> anyhow::Result<Option<String>> {
  let lines = push_lines(input)?;
  if let Some(reason) = checked_out_refusal(remote_url, repo, &lines)? {
    return Ok(Some(reason));
  }
  if caller.run.kind != RunKind::Work {
    return Ok(None);
  }
  if lines.is_empty() {
    return Ok(None);
  }
  if landing_queue {
    return Ok(queue_refusal(caller, remote_name, &lines));
  }
  let task_type = caller.task.as_ref().and_then(|task| task.task_type);
  if let Some(task_type) = task_type
    && !task_type_allows_branch_push(Some(task_type))
  {
    return Ok(Some(format!(
      "work run {} refuses every git push: a {} task has no push step. Report the result in the run; the review run or \
       the manager lands any change.",
      caller.run.id,
      task_type.as_str()
    )));
  }
  let Some(branch) = caller.run.branch_name.as_deref().filter(|branch| !branch.is_empty()) else {
    return Ok(Some(format!(
      "work run {} refuses every git push: its record names no task branch, so the guard cannot tell which branch the \
       run may push.",
      caller.run.id
    )));
  };
  let grant = caller.task.as_ref().and_then(|task| task.force_push_branch.as_deref());
  if remote_name != REMOTE_NAME {
    return Ok(Some(format!(
      "work run {} refuses to push to {remote_name}: {}{} The review run lands the change through `charliebot land` or \
       the project's merge entry.",
      caller.run.id,
      branch_rule(branch),
      grant_clause(grant)
    )));
  }
  for line in &lines {
    if is_zero_oid(line.local_sha) || line.local_ref == "(delete)" {
      return Ok(Some(push_refusal(
        &caller.run.id,
        remote_name,
        line.remote_ref,
        branch,
        grant,
        "deleting a remote ref is not allowed",
      )));
    }
    if let Some(granted) = grant
      && line.remote_ref == heads_ref(granted)
    {
      if let Some(reason) = default_branch_reason(direct_land_repos, repo, granted) {
        // No grant clause: it would name the refused branch as allowed.
        return Ok(Some(push_refusal(
          &caller.run.id,
          remote_name,
          line.remote_ref,
          branch,
          None,
          &reason,
        )));
      }
      if let Some(reason) = grant_refusal(&caller.run, granted, line.remote_sha) {
        return Ok(Some(push_refusal(
          &caller.run.id,
          remote_name,
          line.remote_ref,
          branch,
          grant,
          &reason,
        )));
      }
      continue;
    }
    let own_branch = heads_ref(branch);
    if line.remote_ref != own_branch {
      return Ok(Some(push_refusal(
        &caller.run.id,
        remote_name,
        line.remote_ref,
        branch,
        grant,
        "only the run's own task branch may be pushed",
      )));
    }
    if !is_zero_oid(line.remote_sha) && !is_fast_forward(repo, line.remote_sha, line.local_sha)? {
      return Ok(Some(push_refusal(
        &caller.run.id,
        remote_name,
        line.remote_ref,
        branch,
        grant,
        "the update is not a fast-forward, and force-pushing is not allowed; fetch the remote branch first",
      )));
    }
  }
  Ok(None)
}

/// The reason the grant on `granted` does not cover it in `repo`, or `None` when it does. A config or a default branch
/// that cannot be read refuses the granted push with that error, and leaves the run's other pushes to their own rules.
fn default_branch_reason(
  direct_land_repos: &dyn Fn() -> anyhow::Result<Option<Vec<String>>>,
  repo: &Path,
  granted: &str,
) -> Option<String> {
  let check = || -> Result<Option<String>, String> {
    let listed = direct_land_repos().map_err(|error| format!("{error:#}"))?;
    let runtime =
      Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
    runtime.block_on(direct_landing::default_branch_refusal(listed.as_deref(), repo, granted))
  };
  check().unwrap_or_else(Some)
}

/// The refusal of a push into a branch that a worktree of the local repository it lands in has checked out. It applies
/// to every run: a push to a remote that is a local checkout must not move the checkout under it.
fn checked_out_refusal(
  remote_url: &str,
  repo: &Path,
  lines: &[PushLine<'_>],
) -> anyhow::Result<Option<String>> {
  let Some(local) = push_guard_checked_out::local_repo(remote_url, repo) else {
    return Ok(None);
  };
  let destinations: Vec<&str> = lines.iter().map(|line| line.remote_ref).collect();
  push_guard_checked_out::refusal(&local, &destinations)
}

/// The refusal of a push with the landing queue's marker, or `None` when every ref of it is a queue ref that the run may
/// write. Only a quick-edit task's `charliebot land queue pr-merge` writes the queue. Any other work run is refused,
/// including a run whose record names no task type, because the guard cannot rule out that it is an implement run. A
/// push that names any ref but the queue's is refused whole, so the marker never admits a branch, a tag or main.
fn queue_refusal(
  caller: &CallerIdentity,
  remote_name: &str,
  lines: &[PushLine<'_>],
) -> Option<String> {
  let quick_edit =
    caller.task.as_ref().and_then(|task| task.task_type) == Some(TaskType::QuickEdit);
  for line in lines {
    let reason = if !quick_edit {
      "only a quick-edit task's `charliebot land queue pr-merge` writes the landing queue"
    } else if remote_name != REMOTE_NAME {
      "the landing queue writes only to origin"
    } else if !is_queue_ref(line.remote_ref) {
      "a landing queue push may name only refs/land-turn/main and refs/land-queue/ entries, so the whole push is refused"
    } else {
      continue;
    };
    return Some(format!(
      "work run {} refuses to push {} to {remote_name}: {reason}. Report the result in the run; the review run or the \
       manager lands any change.",
      caller.run.id, line.remote_ref
    ));
  }
  None
}

/// The refusal of one refused ref line, naming the allowed push, the granted branch when the run holds a grant, and the
/// landing path.
fn push_refusal(
  run_id: &str,
  remote_name: &str,
  remote_ref: &str,
  branch: &str,
  grant: Option<&str>,
  reason: &str,
) -> String {
  format!(
    "work run {run_id} refuses to push {remote_ref} to {remote_name}: {reason}. {}{} The review run lands the change \
     through `charliebot land` or the project's merge entry.",
    branch_rule(branch),
    grant_clause(grant)
  )
}

/// The sentence that states the branch rule of a work run, which both refusals name: its own task branch, without force,
/// and the landing queue's pushes of a quick-edit run.
fn branch_rule(branch: &str) -> String {
  format!(
    "A work run may push only its own task branch refs/heads/{branch} to {REMOTE_NAME}, without force; a quick-edit \
     run's `charliebot land queue pr-merge` also pushes the landing queue refs."
  )
}

/// The sentence that names a run's grant in a refusal, or nothing for a run that holds no grant.
fn grant_clause(grant: Option<&str>) -> String {
  grant.map_or_else(String::new, |granted| {
    format!(
      " Its force-push grant allows only a lease-checked force push of refs/heads/{granted} to {REMOTE_NAME}, and never \
       of the default branch of a repository that {} does not list.",
      direct_landing::CONFIG_FIELD
    )
  })
}

/// The non-empty stdin lines, each parsed into its four fields. A line of another shape is an error, because the guard
/// cannot check it.
pub(crate) fn push_lines(input: &[u8]) -> anyhow::Result<Vec<PushLine<'_>>> {
  let text = std::str::from_utf8(input)
    .map_err(|error| anyhow::anyhow!("the pre-push input is not UTF-8: {error}"))?;
  let mut lines = Vec::new();
  for line in text.lines() {
    let line = line.trim_end_matches('\r');
    if line.trim().is_empty() {
      continue;
    }
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [local_ref, local_sha, remote_ref, remote_sha] = fields.as_slice() else {
      anyhow::bail!(
        "the pre-push input line {line:?} does not hold <local-ref> <local-sha> <remote-ref> <remote-sha>"
      );
    };
    lines.push(PushLine { local_ref, local_sha, remote_ref, remote_sha });
  }
  Ok(lines)
}

/// Whether `oid` is the all-zero object name of a created or deleted ref, in the 40- or 64-hex-digit form.
pub(crate) fn is_zero_oid(oid: &str) -> bool {
  (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|byte| byte == b'0')
}

/// The reason a granted push of `remote_sha` to `refs/heads/<granted>` by `run` is refused, or `None` when the grant
/// admits it. The remote branch must still hold the tip that the run recorded at its start; an absent branch matches
/// only an absent branch.
fn grant_refusal(run: &RunRecord, granted: &str, remote_sha: &str) -> Option<String> {
  let Some(start) = run.force_push_start_sha.as_deref() else {
    return Some(format!("this run holds no start tip for the grant on refs/heads/{granted}"));
  };
  if same_tip(start, remote_sha) {
    return None;
  }
  Some(format!(
    "refs/heads/{granted} moved after this run started: it held {start} then and holds {remote_sha} now, so the remote \
     keeps its commits"
  ))
}

/// Whether two tips name the same commit, where two absent branches (all-zero names) match whatever their length.
fn same_tip(start: &str, remote: &str) -> bool {
  (is_zero_oid(start) && is_zero_oid(remote)) || start == remote
}

/// Whether `remote_sha` is reachable from `local_sha`, which makes the update a fast-forward. A commit the local
/// repository lacks is not reachable, so the check refuses it.
fn is_fast_forward(repo: &Path, remote_sha: &str, local_sha: &str) -> anyhow::Result<bool> {
  let status = Command::new(GIT_PROGRAM)
    .args(ancestry_args(remote_sha, local_sha))
    .current_dir(repo)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .map_err(|error| {
      anyhow::anyhow!("running git merge-base --is-ancestor {remote_sha} {local_sha}: {error}")
    })?;
  Ok(status.success())
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};

  use charliebot_core::run_token::RunTokenClaims;
  use serde_json::json;
  use tempfile::TempDir;

  use super::*;
  use crate::land_queue::TURN_REF;

  /// A profile without `github.direct_land_repos`.
  fn no_field() -> anyhow::Result<Option<Vec<String>>> {
    Ok(None)
  }

  const BRANCH: &str = "charliebot/task-1794400000-synthetic";

  /// A repository with one commit on `main` and one commit on the task branch, so the task tip is ahead of `main`.
  struct Repo {
    _root: TempDir,
    path: PathBuf,
    main_sha: String,
    task_sha: String,
  }

  fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
      .arg("-C")
      .arg(dir)
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .args(args)
      .output()
      .expect("git runs");
    assert!(
      output.status.success(),
      "git {args:?} failed: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git prints UTF-8").trim().to_string()
  }

  fn repo() -> Repo {
    let root = tempfile::tempdir().expect("a temporary directory");
    let path = root.path().join("repo");
    fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    git(&path, &["config", "user.name", "Synthetic"]);
    git(&path, &["config", "user.email", "synthetic@example.test"]);
    fs::write(path.join("base.txt"), "base\n").unwrap();
    git(&path, &["add", "base.txt"]);
    git(&path, &["commit", "-q", "-m", "base"]);
    let main_sha = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["switch", "-q", "-c", BRANCH]);
    fs::write(path.join("task.txt"), "task\n").unwrap();
    git(&path, &["add", "task.txt"]);
    git(&path, &["commit", "-q", "-m", "task"]);
    let task_sha = git(&path, &["rev-parse", "HEAD"]);
    Repo { _root: root, path, main_sha, task_sha }
  }

  fn caller(kind: &str, task_type: Option<&str>, branch_name: Option<&str>) -> CallerIdentity {
    let run = serde_json::from_value(json!({
      "id": "synthetic-run",
      "session_id": "synthetic-session",
      "kind": kind,
      "repo_path": "/synthetic/repo",
      "branch_name": branch_name,
    }))
    .expect("the run record parses");
    let mut spec = json!({ "goal": "a synthetic goal", "task_type": task_type });
    if task_type == Some("cold-read") {
      spec["cold_read"] =
        json!({ "page_path": "synthetic.md", "genre": "readme", "trigger": "synthetic" });
    }
    let task = serde_json::from_value(spec).expect("the task spec parses");
    CallerIdentity {
      claims: RunTokenClaims {
        session_id: "synthetic-session".to_string(),
        run_id: "synthetic-run".to_string(),
        agent: "worker".to_string(),
      },
      run,
      task: Some(task),
      archived: false,
    }
  }

  fn line(local_ref: &str, local_sha: &str, remote_ref: &str, remote_sha: &str) -> String {
    format!("{local_ref} {local_sha} {remote_ref} {remote_sha}\n")
  }

  #[test]
  #[ignore = "integration"]
  fn an_implement_run_passes_only_its_own_branch_to_origin() {
    let repo = repo();
    let implement = caller("work", Some("implement"), Some(BRANCH));
    let own = format!("refs/heads/{BRANCH}");
    let zero = "0".repeat(40);

    let first_push = line(&own, &repo.task_sha, &own, &zero);
    assert_eq!(
      refusal(&implement, "origin", "origin", first_push.as_bytes(), &repo.path, false, &no_field)
        .unwrap(),
      None
    );

    let fast_forward = line(&own, &repo.task_sha, &own, &repo.main_sha);
    assert_eq!(
      refusal(
        &implement,
        "origin",
        "origin",
        fast_forward.as_bytes(),
        &repo.path,
        false,
        &no_field
      )
      .unwrap(),
      None
    );

    for remote_ref in
      ["refs/heads/main", "refs/heads/improve/example-1", "refs/notes/review", "refs/tags/v1"]
    {
      let refused = line(&own, &repo.task_sha, remote_ref, &zero);
      let message =
        refusal(&implement, "origin", "origin", refused.as_bytes(), &repo.path, false, &no_field)
          .unwrap()
          .expect("the ref is refused");
      assert!(message.contains(remote_ref), "{message}");
      assert!(message.contains(&own), "{message}");
      assert!(message.contains("charliebot land"), "{message}");
    }

    let deletion = line("(delete)", &zero, &own, &repo.task_sha);
    assert!(
      refusal(&implement, "origin", "origin", deletion.as_bytes(), &repo.path, false, &no_field)
        .unwrap()
        .is_some()
    );

    let other_remote = line(&own, &repo.task_sha, &own, &zero);
    assert!(
      refusal(
        &implement,
        "upstream",
        "upstream",
        other_remote.as_bytes(),
        &repo.path,
        false,
        &no_field
      )
      .unwrap()
      .is_some()
    );

    let rewound = line(&own, &repo.main_sha, &own, &repo.task_sha);
    let message =
      refusal(&implement, "origin", "origin", rewound.as_bytes(), &repo.path, false, &no_field)
        .unwrap()
        .expect("the rewind is refused");
    assert!(message.contains("not a fast-forward"), "{message}");
  }

  #[test]
  #[ignore = "integration"]
  fn a_quick_edit_run_and_a_run_without_a_task_type_push_their_own_branch() {
    let repo = repo();
    let own = format!("refs/heads/{BRANCH}");
    let push = line(&own, &repo.task_sha, &own, &"0".repeat(40));
    for task_type in [Some("quick-edit"), None] {
      let caller = caller("work", task_type, Some(BRANCH));
      assert_eq!(
        refusal(&caller, "origin", "origin", push.as_bytes(), &repo.path, false, &no_field)
          .unwrap(),
        None
      );
    }
  }

  #[test]
  #[ignore = "integration"]
  fn a_script_run_and_every_other_task_type_refuse_every_push() {
    let repo = repo();
    let own = format!("refs/heads/{BRANCH}");
    let push = line(&own, &repo.task_sha, &own, &"0".repeat(40));
    for task_type in ["script-run", "verify", "cold-read"] {
      let caller = caller("work", Some(task_type), Some(BRANCH));
      let message =
        refusal(&caller, "origin", "origin", push.as_bytes(), &repo.path, false, &no_field)
          .unwrap()
          .expect("the push is refused");
      assert!(message.contains("refuses every git push"), "{message}");
    }
  }

  #[test]
  #[ignore = "integration"]
  fn a_landing_queue_push_is_admitted_for_a_quick_edit_run_and_nothing_else() {
    let repo = repo();
    let zero = "0".repeat(40);
    let turn = line("HEAD", &repo.task_sha, TURN_REF, &zero);
    let entry_delete =
      line("(delete)", &zero, "refs/land-queue/1794355200000-1-owner", &repo.task_sha);
    let quick_edit = caller("work", Some("quick-edit"), Some(BRANCH));
    assert_eq!(
      refusal(&quick_edit, "origin", "origin", turn.as_bytes(), &repo.path, true, &no_field)
        .unwrap(),
      None
    );
    assert_eq!(
      refusal(
        &quick_edit,
        "origin",
        "origin",
        entry_delete.as_bytes(),
        &repo.path,
        true,
        &no_field
      )
      .unwrap(),
      None
    );

    let implement = caller("work", Some("implement"), Some(BRANCH));
    let message =
      refusal(&implement, "origin", "origin", turn.as_bytes(), &repo.path, true, &no_field)
        .unwrap()
        .expect("refused");
    assert!(message.contains("only a quick-edit task's"), "{message}");
    let no_type = caller("work", None, Some(BRANCH));
    assert!(
      refusal(&no_type, "origin", "origin", turn.as_bytes(), &repo.path, true, &no_field)
        .unwrap()
        .is_some()
    );

    let other_remote =
      refusal(&quick_edit, "upstream", "upstream", turn.as_bytes(), &repo.path, true, &no_field)
        .unwrap();
    assert!(other_remote.is_some_and(|message| message.contains("only to origin")));

    let own = format!("refs/heads/{BRANCH}");
    let mixed = format!("{turn}{}", line("HEAD", &repo.task_sha, &own, &zero));
    let message =
      refusal(&quick_edit, "origin", "origin", mixed.as_bytes(), &repo.path, true, &no_field)
        .unwrap()
        .expect("refused");
    assert!(message.contains(&own), "{message}");
    let not_an_entry = line("HEAD", &repo.task_sha, "refs/land-queue/garbage", &zero);
    assert!(
      refusal(
        &quick_edit,
        "origin",
        "origin",
        not_an_entry.as_bytes(),
        &repo.path,
        true,
        &no_field
      )
      .unwrap()
      .is_some()
    );
    let tag = line("HEAD", &repo.task_sha, "refs/tags/v1", &zero);
    assert!(
      refusal(&quick_edit, "origin", "origin", tag.as_bytes(), &repo.path, true, &no_field)
        .unwrap()
        .is_some()
    );
  }

  #[test]
  #[ignore = "integration"]
  fn a_work_run_without_a_task_branch_refuses_every_push() {
    let repo = repo();
    let own = format!("refs/heads/{BRANCH}");
    let push = line(&own, &repo.task_sha, &own, &"0".repeat(40));
    let caller = caller("work", Some("implement"), None);
    let message =
      refusal(&caller, "origin", "origin", push.as_bytes(), &repo.path, false, &no_field)
        .unwrap()
        .expect("the push is refused");
    assert!(message.contains("names no task branch"), "{message}");
  }

  #[test]
  #[ignore = "integration"]
  fn a_review_run_and_an_empty_input_pass() {
    let repo = repo();
    let review = caller("review", Some("implement"), Some(BRANCH));
    let notes = line("refs/notes/review", &repo.task_sha, "refs/notes/review", &"0".repeat(40));
    assert_eq!(
      refusal(&review, "origin", "origin", notes.as_bytes(), &repo.path, false, &no_field).unwrap(),
      None
    );
    let implement = caller("work", Some("implement"), Some(BRANCH));
    assert_eq!(
      refusal(&implement, "origin", "origin", b"", &repo.path, false, &no_field).unwrap(),
      None
    );
    assert_eq!(
      refusal(&implement, "origin", "origin", b"\n\n", &repo.path, false, &no_field).unwrap(),
      None
    );
  }

  #[test]
  #[ignore = "integration"]
  fn a_push_into_a_branch_checked_out_in_a_local_remote_is_refused_for_every_run() {
    let repo = repo();
    let url = repo.path.to_str().expect("a UTF-8 path");
    let review = caller("review", Some("implement"), Some(BRANCH));
    let into_checked_out =
      line(&heads_ref(BRANCH), &repo.task_sha, &heads_ref(BRANCH), &repo.main_sha);
    assert!(
      refusal(&review, "local", url, into_checked_out.as_bytes(), &repo.path, false, &no_field)
        .unwrap()
        .is_some()
    );
    let free = line("refs/heads/main", &repo.main_sha, "refs/heads/free", &repo.main_sha);
    assert_eq!(
      refusal(&review, "local", url, free.as_bytes(), &repo.path, false, &no_field).unwrap(),
      None
    );
  }

  #[test]
  #[ignore = "integration"]
  fn an_input_line_of_another_shape_is_an_error() {
    let repo = repo();
    let implement = caller("work", Some("implement"), Some(BRANCH));
    let error =
      refusal(&implement, "origin", "origin", b"only-two fields\n", &repo.path, false, &no_field)
        .unwrap_err();
    assert!(format!("{error:#}").contains("does not hold"), "{error:#}");
  }

  /// An unlisted repository whose origin's default branch is `trunk`, so `main` and `release/main` are ordinary.
  #[test]
  #[ignore = "integration"]
  fn a_grant_covers_every_branch_of_an_unlisted_repository_but_its_default() {
    let repo = repo();
    let origin = repo.path.with_file_name("origin.git");
    let origin_path = origin.to_str().expect("a UTF-8 path");
    git(&repo.path, &["init", "-q", "--bare", "-b", "trunk", origin_path]);
    git(&repo.path, &["remote", "add", "origin", origin_path]);
    git(&repo.path, &["push", "-q", "origin", "main:trunk"]);
    let unlisted = || Ok(Some(Vec::new()));
    let zero = "0".repeat(40);
    let push = |granted: &str, listed: &dyn Fn() -> anyhow::Result<Option<Vec<String>>>| {
      let mut caller = caller("work", Some("implement"), Some(BRANCH));
      caller.task.as_mut().unwrap().force_push_branch = Some(granted.to_string());
      caller.run.force_push_start_sha = Some(zero.clone());
      let input = line("HEAD", &repo.task_sha, &heads_ref(granted), &zero);
      refusal(&caller, "origin", origin_path, input.as_bytes(), &repo.path, false, listed).unwrap()
    };
    for branch in ["main", "release/main", "topic", BRANCH] {
      assert_eq!(push(branch, &unlisted), None, "{branch}");
    }
    let message = push("trunk", &unlisted).expect("the default branch is refused");
    assert!(message.contains(direct_landing::CONFIG_FIELD), "{message}");
    assert_eq!(push("trunk", &no_field), None);

    let unreadable = || anyhow::bail!("synthetic config error");
    let message = push("trunk", &unreadable).expect("refused");
    assert!(message.contains("synthetic config error"), "{message}");
    fs::remove_dir_all(&origin).unwrap();
    let message = push("topic", &unlisted).expect("refused");
    assert!(message.contains("cannot tell whether"), "{message}");
  }

  #[test]
  fn a_zero_object_name_is_the_40_or_64_digit_form_only() {
    assert!(is_zero_oid(&"0".repeat(40)));
    assert!(is_zero_oid(&"0".repeat(64)));
    assert!(!is_zero_oid(&"0".repeat(39)));
    assert!(!is_zero_oid(&format!("{}1", "0".repeat(39))));
  }
}
