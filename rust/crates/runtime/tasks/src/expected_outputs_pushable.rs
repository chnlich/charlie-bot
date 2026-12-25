//! The dispatch check that each branch the spec has the worker publish on origin is one it can publish: the `ref:`
//! expected outputs, and the destinations of the literal push commands in the spec text (`spec_push_targets`).
//!
//! The close requires every declared branch to exist on origin, and the push guard lets a work run push only its own
//! task branch and a granted branch. A declared branch is therefore reachable only when origin already holds it, the
//! task's force-push grant names it, or it is the base an implement task's review lands on. Any other declaration
//! would block the close after the work is done, so dispatch refuses it.
//!
//! A push command in the text is a push the worker itself runs, so origin holding the branch does not admit it: only the
//! grant and the landing target do.

use std::path::Path;
use std::process::Stdio;

use charliebot_core::git::{
  GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF, REMOTE_NAME, command_in, heads_ref,
  strip_remote_ref,
};
use charliebot_store::Store;
use charliebot_store::metadata::{TaskSpec, TaskType};
use tokio::process::Command;
use tokio::runtime::Builder;

use crate::delivery_mode::{self, Delivery};
use crate::push_guard::task_type_allows_branch_push;
use crate::work_branch::{self, TASK_BRANCH_PREFIX};
use crate::{expected_outputs, git, spec_push_targets};

/// Why dispatch does not admit a spec's branches.
#[derive(Debug)]
pub enum Unpushable {
  /// The task cannot publish a declared branch. The text is the delegator's correction.
  Refused(String),
  /// The check could not read the spec's branches, so it gives no verdict.
  Failed(String),
}

/// The base an implement task's review lands on.
enum Target {
  /// No review lands, or the base is not recorded.
  None,
  Branch(String),
  /// The base is a task branch and the caller holds no store to find its owner's base.
  Unresolved,
}

/// Check the `ref:` outputs and the push commands of `spec`. `server` is the store and the dispatching session, which
/// resolve the landing base of a task-branch `base_branch`. A caller without them admits an absent branch or a push of
/// such an implement task, and the server judges it. Origin is queried only for a `ref:` output that the grant and the
/// landing target do not allow.
pub async fn check(spec: &TaskSpec, server: Option<(&Store, &str)>) -> Result<(), Unpushable> {
  let Some(repo) = spec.repo_path.as_deref() else {
    return Ok(());
  };
  let entries = expected_outputs::parse(&spec.goal)
    .map_err(|error| Unpushable::Refused(error.to_string()))?
    .unwrap_or_default();
  let granted = spec
    .force_push_branch
    .as_deref()
    .filter(|_| task_type_allows_branch_push(spec.task_type))
    .map(heads_ref);
  let references: Vec<&str> = entries
    .iter()
    .filter_map(|entry| entry.strip_prefix("ref:"))
    .filter(|reference| granted.as_deref() != Some(*reference))
    .collect();
  let mut pushes = spec_push_targets::branches(&spec.goal);
  pushes.retain(|branch| granted != Some(heads_ref(branch)));
  if references.is_empty() && pushes.is_empty() {
    return Ok(());
  }
  let repo = Path::new(repo);
  let target = landing_target(spec, repo, server).await?;
  for reference in references {
    if matches!(&target, Target::Branch(branch) if heads_ref(branch) == reference) {
      continue;
    }
    if !on_origin(repo, reference).await? && !matches!(target, Target::Unresolved) {
      return Err(Unpushable::Refused(refusal(spec.task_type, reference)));
    }
  }
  // An unresolved landing target may be any of the pushed branches, so the server judges them.
  if !matches!(target, Target::Unresolved)
    && let Some(branch) =
      pushes.iter().find(|branch| !matches!(&target, Target::Branch(landing) if landing == *branch))
  {
    return Err(Unpushable::Refused(push_refusal(spec.task_type, branch)));
  }
  Ok(())
}

/// [`check`] without a server, for a synchronous caller.
pub fn check_blocking(spec: &TaskSpec) -> Result<(), Unpushable> {
  Builder::new_current_thread()
    .enable_all()
    .build()
    .map_err(|error| Unpushable::Failed(error.to_string()))?
    .block_on(check(spec, None))
}

async fn landing_target(
  spec: &TaskSpec,
  repo: &Path,
  server: Option<(&Store, &str)>,
) -> Result<Target, Unpushable> {
  if !delivery_mode::lands(spec.task_type)
    || delivery_mode::declared(&spec.goal).map_err(Unpushable::Refused)? == Some(Delivery::Branch)
  {
    return Ok(Target::None);
  }
  let Some(base) = spec.base_branch.as_deref() else {
    return Ok(Target::None);
  };
  let bare = |name: &str| strip_remote_ref(name).unwrap_or(name).to_string();
  if !bare(base).starts_with(TASK_BRANCH_PREFIX) {
    return Ok(Target::Branch(bare(base)));
  }
  let Some((store, dispatcher)) = server else {
    return Ok(Target::Unresolved);
  };
  // An owner that cannot be found leaves no landing target; the work run's start reports the missing base.
  Ok(match work_branch::landing_base(store, repo, Some(dispatcher), base).await {
    Ok(landing) => Target::Branch(bare(&landing)),
    Err(_) => Target::None,
  })
}

/// Whether origin holds the branch `reference`.
async fn on_origin(repo: &Path, reference: &str) -> Result<bool, Unpushable> {
  let failed = |detail: String| {
    Unpushable::Failed(format!(
      "cannot check whether {REMOTE_NAME} holds {reference} (repository {}): {detail}",
      repo.display()
    ))
  };
  let mut command = Command::from(command_in(repo));
  command
    .args(["ls-remote", "--exit-code", "--refs", REMOTE_NAME, reference])
    .env(GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF)
    .stdin(Stdio::null())
    .kill_on_drop(true);
  let output = tokio::time::timeout(git::subprocess_git_remote_attempt_timeout(), command.output())
    .await
    .map_err(|_| failed("git ls-remote timed out".to_string()))?
    .map_err(|error| failed(error.to_string()))?;
  match output.status.code() {
    // The pattern matches a ref's tail, so the listed name must be the reference itself.
    Some(0) => Ok(
      String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.split_once('\t').is_some_and(|(_, name)| name == reference)),
    ),
    Some(2) => Ok(false),
    _ => Err(failed(git::trimmed(&output.stderr))),
  }
}

fn refusal(task_type: Option<TaskType>, reference: &str) -> String {
  let branch = reference.strip_prefix(charliebot_core::git::HEADS_REF_PREFIX).unwrap_or(reference);
  let (why, grant) = if task_type_allows_branch_push(task_type) {
    (
      "a work run may push only its own task branch unless --force-push-branch grants another"
        .to_string(),
      format!(
        " pass --force-push-branch {branch} when a work run is authorized to publish that branch,"
      ),
    )
  } else {
    let name = task_type.map_or("", |task_type| task_type.as_str());
    (format!("a {name} task has no push step"), String::new())
  };
  format!(
    "expected output 'ref:{reference}' is refused: {REMOTE_NAME} has no branch {branch}, and the worker cannot publish \
     it: {why}. Declare `- (none)` (or a file path) when the work delivers on its task branch,{grant} or let the \
     manager create the branch outside a work run."
  )
}

fn push_refusal(task_type: Option<TaskType>, branch: &str) -> String {
  let (why, grant) = if task_type_allows_branch_push(task_type) {
    (
      "a work run may push only its own task branch unless --force-push-branch grants another"
        .to_string(),
      format!("Pass --force-push-branch {branch} when the worker is authorized to publish it."),
    )
  } else {
    let name = task_type.map_or("", |task_type| task_type.as_str());
    (
      format!("a {name} task has no push step"),
      format!(
        "When the worker is authorized to publish it, dispatch a quick-edit task, the type that can push, with \
         --force-push-branch {branch}."
      ),
    )
  };
  format!(
    "the task spec has the worker push to {REMOTE_NAME} branch {branch}, and that push would be refused: {why}. \
     {grant} When the text only mentions a push that the worker must not run, move it to `## Out of Scope`."
  )
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;

  fn git(dir: &Path, args: &[&str]) {
    let output = charliebot_core::git::output(dir, args, &[]).expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", git::trimmed(&output.stderr));
  }

  /// A clone whose bare origin holds `main` and `published`.
  fn repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    git(dir.path(), &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(dir.path(), &["clone", "-q", "origin.git", "repo"]);
    let repo = dir.path().join("repo");
    git(
      &repo,
      &[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.com",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "seed",
      ],
    );
    git(&repo, &["push", "-q", REMOTE_NAME, "HEAD:refs/heads/main", "HEAD:refs/heads/published"]);
    (dir, repo)
  }

  fn spec(repo: &Path, task_type: TaskType, base: &str, branches: &[&str]) -> TaskSpec {
    let outputs: String =
      branches.iter().map(|name| format!("- ref:refs/heads/{name}\n")).collect();
    TaskSpec {
      goal: format!("## Goal\nShip.\n\n## Expected Outputs\n{outputs}"),
      repo_path: Some(repo.display().to_string()),
      base_branch: Some(base.to_string()),
      task_type: Some(task_type),
      ..TaskSpec::default()
    }
  }

  async fn refused(spec: &TaskSpec) -> String {
    match check(spec, None).await {
      Err(Unpushable::Refused(message)) => message,
      other => panic!("expected a refusal, got {other:?}"),
    }
  }

  #[tokio::test]
  async fn an_absent_branch_is_refused_with_the_correction() {
    let (_dir, repo) = repo();
    for task_type in [TaskType::Implement, TaskType::QuickEdit] {
      let message = refused(&spec(&repo, task_type, "origin/main", &["ci-check"])).await;
      assert!(message.contains("ref:refs/heads/ci-check"), "{message}");
      assert!(message.contains("`- (none)`"), "{message}");
      assert!(message.contains("--force-push-branch ci-check"), "{message}");
    }
    let message = refused(&spec(&repo, TaskType::ScriptRun, "main", &["ci-check"])).await;
    assert!(message.contains("no push step"), "{message}");
    assert!(!message.contains("--force-push-branch"), "{message}");
    let mixed = spec(&repo, TaskType::Implement, "main", &["published", "ci-check"]);
    assert!(refused(&mixed).await.contains("ref:refs/heads/ci-check"));
  }

  #[tokio::test]
  async fn a_branch_that_origin_holds_is_admitted() {
    let (_dir, repo) = repo();
    for task_type in [TaskType::Implement, TaskType::QuickEdit, TaskType::ScriptRun] {
      let held = spec(&repo, task_type, "main", &["published"]);
      assert!(check(&held, None).await.is_ok(), "{task_type:?}");
    }
  }

  #[tokio::test]
  async fn a_branch_delivery_has_no_landing_target() {
    let (_dir, repo) = repo();
    let mut branch = spec(&repo, TaskType::Implement, "new-base", &["new-base"]);
    branch.goal.push_str("\n## Delivery\n- branch\n");
    assert!(refused(&branch).await.contains("new-base"));
    git(&repo, &["push", "-q", REMOTE_NAME, "HEAD:refs/heads/new-base"]);
    assert!(check(&branch, None).await.is_ok());
  }

  #[tokio::test]
  async fn the_landing_target_and_the_grant_need_no_origin() {
    // The repository does not exist, so any git query fails.
    let absent = Path::new("/synthetic/repo");
    for base in ["main", "origin/main"] {
      let landing = spec(absent, TaskType::Implement, base, &["main"]);
      assert!(check(&landing, None).await.is_ok(), "{base}");
    }
    for task_type in [TaskType::Implement, TaskType::QuickEdit] {
      let mut granted = spec(absent, task_type, "main", &["new"]);
      granted.force_push_branch = Some("new".to_string());
      assert!(check(&granted, None).await.is_ok(), "{task_type:?}");
    }
    let unreadable = spec(absent, TaskType::QuickEdit, "main", &["new"]);
    assert!(matches!(check(&unreadable, None).await, Err(Unpushable::Failed(_))));
  }

  fn pushing(repo: &Path, task_type: TaskType, base: &str, branch: &str) -> TaskSpec {
    let mut spec = spec(repo, task_type, base, &[]);
    spec.goal = format!("## Goal\nRun `git push origin HEAD:{branch}`.\n");
    spec
  }

  #[tokio::test]
  async fn a_push_command_to_another_branch_is_refused_even_when_origin_holds_it() {
    let (_dir, repo) = repo();
    for task_type in [TaskType::Implement, TaskType::QuickEdit] {
      let message = refused(&pushing(&repo, task_type, "origin/dev", "published")).await;
      assert!(message.contains("branch published"), "{message}");
      assert!(message.contains("--force-push-branch published"), "{message}");
      assert!(message.contains("`## Out of Scope`"), "{message}");
    }
    let message = refused(&pushing(&repo, TaskType::ScriptRun, "main", "published")).await;
    assert!(message.contains("no push step"), "{message}");
    assert!(message.contains("quick-edit task"), "{message}");
    assert!(message.contains("--force-push-branch published"), "{message}");
    let mut second = pushing(&repo, TaskType::QuickEdit, "main", "granted");
    second.goal.push_str("Then `git push origin HEAD:other`.\n");
    second.force_push_branch = Some("granted".to_string());
    assert!(refused(&second).await.contains("branch other"));
  }

  #[tokio::test]
  async fn a_push_command_to_the_grant_or_the_landing_target_is_admitted() {
    let absent = Path::new("/synthetic/repo");
    let landing = pushing(absent, TaskType::Implement, "origin/main", "main");
    assert!(check(&landing, None).await.is_ok());
    let mut granted = pushing(absent, TaskType::QuickEdit, "main", "refs/heads/topic");
    granted.force_push_branch = Some("topic".to_string());
    assert!(check(&granted, None).await.is_ok());
    let continuation =
      pushing(absent, TaskType::Implement, "charliebot/task-1796000000-abcdef12", "release");
    assert!(check(&continuation, None).await.is_ok());
    let mut repo_less = pushing(absent, TaskType::QuickEdit, "main", "topic");
    repo_less.repo_path = None;
    assert!(check(&repo_less, None).await.is_ok());
  }

  #[tokio::test]
  async fn a_task_branch_base_without_a_store_is_left_to_the_server() {
    let (_dir, repo) = repo();
    let continuation =
      spec(&repo, TaskType::Implement, "charliebot/task-1796000000-abcdef12", &["release"]);
    assert!(check(&continuation, None).await.is_ok());
  }
}
