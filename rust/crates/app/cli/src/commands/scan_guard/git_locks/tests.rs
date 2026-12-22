use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

use super::check;
use crate::commands::scan_guard::checkouts::Roots;

const WORKSPACE: &str = "/synthetic/workspace";
const WORKTREE: &str = "/synthetic/worktrees";
const CWD: &str = "/synthetic/elsewhere";

fn roots() -> Result<Roots, String> {
  Ok(Roots { workspaces: vec![WORKSPACE.to_string()], worktree: WORKTREE.to_string() })
}

/// A process environment that sets exactly the given variables.
fn process(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
  move |name| vars.iter().find(|(set, _)| *set == name).map(|(_, value)| OsString::from(value))
}

/// The verdict for `command` run in `cwd` in a process with `env`.
fn verdict_with(
  command: &str,
  cwd: &str,
  env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<String> {
  check(command, cwd, env, roots).expect("the command is read")
}

/// The verdict for `command` run in `cwd` in a process with no variables of its own.
fn verdict_in(command: &str, cwd: &str) -> Option<String> {
  verdict_with(command, cwd, &|_| None)
}

fn refused(command: &str) {
  let reason = verdict_in(command, CWD).unwrap_or_else(|| panic!("{command} is not refused"));
  assert!(
    reason.contains("--no-optional-locks") && reason.contains("GIT_OPTIONAL_LOCKS=0"),
    "{command}: {reason}"
  );
}

fn allowed(command: &str) {
  assert_eq!(verdict_in(command, CWD), None, "{command}");
}

#[test]
fn a_read_only_git_in_a_workspace_checkout_without_the_opt_out_is_refused() {
  refused("git -C /synthetic/workspace/repo status");
  refused("cd /synthetic/workspace/repo && git diff");
  refused("git --git-dir=/synthetic/workspace/repo/.git log -1");
  refused("git --work-tree=/synthetic/workspace/repo status");
  refused("GIT_DIR=/synthetic/workspace/repo/.git git status");
  refused("bash -c 'git -C /synthetic/workspace/repo show HEAD'");
  refused("env -C /synthetic/workspace/repo git rev-parse HEAD");
}

#[test]
fn a_command_run_inside_a_workspace_checkout_is_refused_from_its_cwd() {
  assert!(verdict_in("git status", "/synthetic/workspace/repo").is_some());
  assert!(verdict_in("git ls-files | head", "/synthetic/workspace/repo/sub").is_some());
}

#[test]
fn the_opt_out_on_the_git_invocation_or_in_the_command_environment_is_allowed() {
  allowed("git -C /synthetic/workspace/repo --no-optional-locks status");
  allowed("GIT_OPTIONAL_LOCKS=0 git -C /synthetic/workspace/repo status");
  allowed("export GIT_OPTIONAL_LOCKS=0; git -C /synthetic/workspace/repo diff");
  allowed("cd /synthetic/workspace/repo && GIT_OPTIONAL_LOCKS=0 git diff");
}

#[test]
fn a_task_worktree_command_and_a_write_are_allowed() {
  allowed("git -C /synthetic/worktrees/task/repo status");
  allowed("cd /synthetic/worktrees/task && git diff");
  allowed("git -C /synthetic/workspace/repo fetch origin");
  allowed("git -C /synthetic/elsewhere/repo status");
  allowed("echo status");
}

#[test]
fn no_workspace_dirs_means_no_refusal() {
  let empty = || Ok(Roots { workspaces: Vec::new(), worktree: WORKTREE.to_string() });
  assert_eq!(check("git -C /synthetic/workspace/repo status", CWD, &|_| None, empty), Ok(None));
}

#[test]
fn the_process_optional_locks_setting_applies_only_when_the_command_sets_no_value() {
  let locks_off = process(&[("GIT_OPTIONAL_LOCKS", "0")]);
  assert_eq!(verdict_with("git -C /synthetic/workspace/repo status", CWD, &locks_off), None);
  assert!(
    verdict_with("GIT_OPTIONAL_LOCKS=1 git -C /synthetic/workspace/repo status", CWD, &locks_off)
      .is_some()
  );
}

#[test]
fn an_inherited_git_dir_or_work_tree_inside_a_workspace_checkout_is_refused() {
  let git_dir = process(&[("GIT_DIR", "/synthetic/workspace/repo/.git")]);
  assert!(verdict_with("git status", CWD, &git_dir).is_some());
  assert!(verdict_with("git -C /synthetic/elsewhere log -1", CWD, &git_dir).is_some());
  let work_tree = process(&[("GIT_WORK_TREE", "/synthetic/workspace/repo")]);
  assert!(verdict_with("git diff", CWD, &work_tree).is_some());
  assert!(verdict_with("git --no-optional-locks status", CWD, &git_dir).is_none());
  assert_eq!(
    verdict_with("git status", CWD, &process(&[("GIT_DIR", "/synthetic/elsewhere/.git")])),
    None
  );
}

#[test]
fn a_git_dir_option_overrides_the_inherited_repository_variables() {
  let git_dir = process(&[("GIT_DIR", "/synthetic/workspace/repo/.git")]);
  assert_eq!(verdict_with("git --git-dir=/synthetic/elsewhere/.git status", CWD, &git_dir), None);
}

#[test]
fn a_work_tree_option_does_not_mask_an_inherited_git_dir() {
  let git_dir = process(&[("GIT_DIR", "/synthetic/workspace/repo/.git")]);
  assert!(verdict_with("git --work-tree=/synthetic/elsewhere status", CWD, &git_dir).is_some());
}

#[test]
fn a_git_dir_option_does_not_mask_an_inherited_work_tree() {
  let work_tree = process(&[("GIT_WORK_TREE", "/synthetic/workspace/repo")]);
  assert!(
    verdict_with("git --git-dir=/synthetic/elsewhere/.git status", CWD, &work_tree).is_some()
  );
}

#[test]
fn a_work_tree_option_overrides_an_inherited_work_tree() {
  let work_tree = process(&[("GIT_WORK_TREE", "/synthetic/workspace/repo")]);
  assert_eq!(verdict_with("git --work-tree=/synthetic/elsewhere status", CWD, &work_tree), None);
}

#[test]
fn a_relative_inherited_git_dir_resolves_from_cwd_with_a_work_tree_option() {
  let git_dir = process(&[("GIT_DIR", "repo/.git")]);
  let reason = verdict_with("git --work-tree=/elsewhere status", WORKSPACE, &git_dir)
    .expect("the relative inherited GIT_DIR names a workspace checkout");
  assert!(reason.contains("/synthetic/workspace/repo/.git"), "{reason}");
}

#[test]
fn a_relative_inherited_work_tree_resolves_from_cwd_with_a_git_dir_option() {
  let work_tree = process(&[("GIT_WORK_TREE", "repo")]);
  let reason = verdict_with("git --git-dir=/elsewhere/.git status", WORKSPACE, &work_tree)
    .expect("the relative inherited GIT_WORK_TREE names a workspace checkout");
  assert!(reason.contains("/synthetic/workspace/repo"), "{reason}");
}

#[test]
fn a_relative_inherited_git_dir_resolves_from_the_directory_after_git_c() {
  let git_dir = process(&[("GIT_DIR", "repo/.git")]);
  let reason = verdict_with("git -C /synthetic/workspace --work-tree=/other status", CWD, &git_dir)
    .expect("the relative inherited GIT_DIR names a workspace checkout after -C");
  assert!(reason.contains("/synthetic/workspace/repo/.git"), "{reason}");
}

#[test]
fn a_relative_inherited_git_dir_resolves_from_cwd_outside_the_workspace() {
  let git_dir = process(&[("GIT_DIR", "repo/.git")]);
  assert_eq!(verdict_with("git --work-tree=/other status", CWD, &git_dir), None);
}

#[test]
fn relative_explicit_repository_paths_resolve_from_cwd() {
  for command in ["git --git-dir=repo/.git status", "git --work-tree=repo status"] {
    let reason = verdict_with(command, WORKSPACE, &|_| None)
      .expect("the explicit path names a workspace checkout");
    assert!(reason.contains("/synthetic/workspace/repo"), "{reason}");
  }
}

#[cfg(unix)]
#[test]
fn an_inherited_git_dir_or_work_tree_is_read_as_a_path_without_utf8_loss() {
  let raw = OsString::from_vec(b"/synthetic/workspace/repo/\xff.git".to_vec());
  let git_dir = move |name: &str| (name == "GIT_DIR").then(|| raw.clone());
  assert!(verdict_with("git status", CWD, &git_dir).is_some());
}

#[cfg(unix)]
#[test]
fn a_shell_variable_with_a_value_that_is_not_utf8_fails_the_check() {
  let raw = OsString::from_vec(b"/synthetic/workspace/repo/\xff".to_vec());
  let repo = move |name: &str| (name == "REPO").then(|| raw.clone());
  assert!(check("git -C \"$REPO\" status", CWD, &repo, roots).is_err());
}

#[test]
fn a_shell_variable_that_names_a_workspace_checkout_is_refused() {
  refused("REPO=/synthetic/workspace/repo && git -C \"$REPO\" status");
  refused("REPO=/synthetic/workspace/repo; cd \"${REPO}\" && git diff");
  refused("export REPO=/synthetic/workspace/repo && git -C $REPO log -1");
  refused("HOME_REPO=/synthetic/workspace/repo; git --git-dir=\"$HOME_REPO/.git\" show HEAD");
}

#[test]
fn a_process_variable_that_names_a_workspace_checkout_is_refused() {
  let repo = process(&[("REPO", "/synthetic/workspace/repo")]);
  assert!(verdict_with("git -C \"$REPO\" status", CWD, &repo).is_some());
  assert!(verdict_with("cd \"$REPO\" && git status", CWD, &repo).is_some());
}

#[test]
fn a_variable_with_no_known_value_or_outside_the_workspace_is_allowed() {
  allowed("git -C \"$UNKNOWN_REPO\" status");
  allowed("REPO=/synthetic/elsewhere/repo && git -C \"$REPO\" status");
  allowed("REPO=/synthetic/workspace/repo; git -C \"$REPO\" --no-optional-locks status");
}

#[test]
fn git_version_and_git_help_are_never_refused_in_a_workspace_checkout() {
  allowed("git -C /synthetic/workspace/repo version");
  allowed("git -C /synthetic/workspace/repo help");
  allowed("git -C /synthetic/workspace/repo --version");
  allowed("git -C /synthetic/workspace/repo --help");
  allowed("git --help -C /synthetic/workspace/repo");
  let git_dir = process(&[("GIT_DIR", "/synthetic/workspace/repo/.git")]);
  assert_eq!(verdict_with("git version", CWD, &git_dir), None);
  assert_eq!(verdict_with("git help status", CWD, &git_dir), None);
}
