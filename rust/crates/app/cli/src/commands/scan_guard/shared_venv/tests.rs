use super::check;
use crate::commands::scan_guard::checkouts::Roots;

const WORKSPACE: &str = "/synthetic/workspace";
const WORKTREE: &str = "/synthetic/worktrees";
const CWD: &str = "/synthetic/elsewhere";

fn roots() -> Result<Roots, String> {
  Ok(Roots { workspaces: vec![WORKSPACE.to_string()], worktree: WORKTREE.to_string() })
}

fn refused(command: &str) {
  let reason = check(command, CWD, &|_| None, roots).expect("the command is read");
  assert!(
    reason.unwrap_or_else(|| panic!("{command} is not refused")).contains("shared checkout"),
    "{command}"
  );
}

fn allowed(command: &str) {
  assert_eq!(check(command, CWD, &|_| None, roots), Ok(None), "{command}");
}

#[test]
fn a_venv_pointed_into_a_shared_checkout_is_refused() {
  refused("UV_PROJECT_ENVIRONMENT=/synthetic/workspace/repo/.venv uv run pytest");
  refused("export UV_PROJECT_ENVIRONMENT=/synthetic/workspace/repo/.venv && uv run pytest");
  refused("uv venv /synthetic/workspace/repo/.venv");
  refused("uv venv --python 3.12 /synthetic/workspace/repo/.venv");
  refused("cd /synthetic/workspace/repo && uv venv");
  refused("python3 -m venv /synthetic/workspace/repo/.venv");
  refused("virtualenv /synthetic/workspace/repo/env");
  refused("VIRTUAL_ENV=/synthetic/workspace/repo/.venv uv pip install requests");
  refused("bash -c 'uv venv /synthetic/workspace/repo/.venv'");
}

#[test]
fn an_implicit_uv_project_venv_in_a_shared_checkout_is_refused() {
  refused("cd /synthetic/workspace/repo && uv run pytest");
  refused("cd /synthetic/workspace/repo && uv sync");
  refused("uv run --directory /synthetic/workspace/repo pytest");
  refused("uv run --project=/synthetic/workspace/repo pytest");
  refused("cd /synthetic/workspace && uv run --project repo pytest");
  refused("cd /synthetic/workspace/repo && uv run --active pytest");
  // An option after the command belongs to the command, so uv still uses the checkout's venv.
  refused("cd /synthetic/workspace/repo && uv run pytest --project /synthetic/elsewhere");
  refused(
    "cd /synthetic/elsewhere && VIRTUAL_ENV=/synthetic/workspace/repo/.venv uv run --active pytest",
  );
  refused(
    "cd /synthetic/workspace/repo && export UV_PROJECT_ENVIRONMENT=/synthetic/workspace/repo/env; uv run pytest",
  );
}

#[test]
fn a_uv_run_or_sync_whose_venv_is_isolated_or_absent_is_allowed() {
  allowed("cd /synthetic/workspace/repo && UV_PROJECT_ENVIRONMENT=/isolated/venv uv run pytest");
  allowed("cd /synthetic/workspace/repo && uv run --no-project pytest");
  allowed("cd /synthetic/workspace/repo && uv sync --no-project");
  allowed("cd /synthetic/workspace/repo && VIRTUAL_ENV=/isolated/venv uv run --active pytest");
  allowed("uv run --project /synthetic/elsewhere pytest");
}

#[test]
fn a_venv_in_a_task_worktree_or_a_session_scratch_path_is_allowed() {
  allowed("UV_PROJECT_ENVIRONMENT=/synthetic/worktrees/task/.venv uv run pytest");
  allowed("uv venv /synthetic/scratch/20261219_eval/.venv");
  allowed("cd /synthetic/worktrees/task && uv venv");
  allowed("cd /synthetic/worktrees/task && uv run pytest");
  allowed("python3 -m venv /synthetic/scratch/20261219_eval/env");
  allowed("VIRTUAL_ENV=/synthetic/scratch/20261219_eval/.venv uv pip install requests");
}

#[test]
fn a_venv_path_with_a_shell_variable_is_read_through_the_command() {
  refused("REPO=/synthetic/workspace/repo; uv venv \"$REPO/.venv\"");
  refused("REPO=/synthetic/workspace/repo; cd \"$REPO\" && uv run pytest");
  allowed("REPO=/synthetic/scratch; uv venv \"$REPO/.venv\"");
}

#[test]
fn no_workspace_dirs_means_no_refusal() {
  let empty = || Ok(Roots { workspaces: Vec::new(), worktree: WORKTREE.to_string() });
  assert_eq!(check("uv venv /synthetic/workspace/repo/.venv", CWD, &|_| None, empty), Ok(None));
  assert_eq!(
    check("cd /synthetic/workspace/repo && uv run pytest", CWD, &|_| None, empty),
    Ok(None)
  );
}
