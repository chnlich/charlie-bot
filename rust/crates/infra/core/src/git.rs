//! Git facts the server shares: the reads it makes in the repository root, the plain run whose exit status and
//! streams a caller reads, the bounded run whose timeout kills the command's process group, the command for a run
//! that no inherited environment redirects, the timed runs that an async caller awaits, the ref-name check, the arguments
//! of the object-existence probe, of the merge-base queries, of the tracked-change diff an archive keeps and of the
//! worktree add, remove and prune commands, the
//! list of read-only subcommands, the name of the quarantine directory beside the worktrees, the name of a checkout's
//! git metadata entry, and the name of the remote that a clone fetches from and pushes to, with the spellings built
//! from it, the ref a local branch lives at, the environment variables that point a git call at a repository or turn
//! its optional locks or terminal prompts off, the hook names the commit and push gates read, and the git executable
//! name with the git URL scheme and the global options of a git command line that take a value.

use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
#[cfg(feature = "test-hooks")]
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nix::sys::signal::Signal;
use nix::unistd::Pid;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wait_timeout::ChildExt;

use crate::process_signal;

/// The timeout of a best-effort `git rev-parse --short HEAD` read: the server's startup SHA and the CLI's
/// version-skew hint both accept no SHA past it.
pub const SHA_TIMEOUT: Duration = Duration::from_secs(2);
/// The page version's git timeout.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// The quarantine directory name under `paths.worktree_dir`. The live-worktree list skips it, and
/// `charliebot gc-trash` purges it.
pub const TRASH_DIR_NAME: &str = ".trash";

/// The metadata entry that git writes at a checkout's root: a directory in a repository, a file in a linked worktree.
/// A remote URL's repository name ends with the same spelling.
pub const GIT_DIR_NAME: &str = ".git";

/// The git hook that runs before each commit.
pub const PRE_COMMIT_HOOK: &str = "pre-commit";
/// The git hook that runs on a commit message before the commit is made.
pub const COMMIT_MSG_HOOK: &str = "commit-msg";
/// The git hook that runs before a push is sent.
pub const PRE_PUSH_HOOK: &str = "pre-push";

/// The environment variable that names a repository's git directory. A git call that reads a repository other than
/// the process's own removes it, so the inherited value does not name that repository.
pub const GIT_DIR_ENV: &str = "GIT_DIR";
/// The environment variable that names a repository's work tree. A git call that reads another repository removes it
/// with `GIT_DIR_ENV`.
pub const GIT_WORK_TREE_ENV: &str = "GIT_WORK_TREE";
/// The environment variable that turns git's optional index locks off when it holds `GIT_OPTIONAL_LOCKS_OFF`.
pub const GIT_OPTIONAL_LOCKS_ENV: &str = "GIT_OPTIONAL_LOCKS";
/// The value of `GIT_OPTIONAL_LOCKS_ENV` that turns the optional locks off. A read-only git call in a shared checkout
/// sets it, so the call takes no lock that a concurrent writer in that checkout contends for.
pub const GIT_OPTIONAL_LOCKS_OFF: &str = "0";
/// Git checks this variable before prompting for credentials on the terminal.
pub const GIT_TERMINAL_PROMPT_ENV: &str = "GIT_TERMINAL_PROMPT";
/// Unattended commands use this value to disable terminal prompts.
pub const GIT_TERMINAL_PROMPT_OFF: &str = "0";

/// The remote that git names when it clones, and that every CharlieBot clone keeps. A git call that names the remote
/// and a branch listing that drops the remote's own alias read this const. The spellings built from the name, the
/// remote-tracking ref and the URL's config key, come from `remote_ref`, `strip_remote_ref` and `remote_url_key`.
pub const REMOTE_NAME: &str = "origin";

/// The git subcommands that only read a repository: the inspection commands a verify run may make. A subcommand that is
/// not listed writes, and so does a listed one that takes a write option (`branch`, `tag`, `config`, `remote`).
pub const READ_ONLY_SUBCOMMANDS: &[&str] = &[
  "show",
  "log",
  "status",
  "diff",
  "rev-parse",
  "ls-remote",
  "cat-file",
  "rev-list",
  "merge-base",
  "ls-tree",
  "ls-files",
  "grep",
  "for-each-ref",
  "show-ref",
  "describe",
  "blame",
  "name-rev",
  "diff-tree",
  "shortlog",
  "whatchanged",
  "check-ignore",
  "count-objects",
  "version",
  "help",
];

/// The remote-tracking ref of a branch on the remote: `origin/<branch>`.
pub fn remote_ref(branch: &str) -> String {
  format!("{REMOTE_NAME}/{branch}")
}

/// The prefix of every local branch's ref: `refs/heads/`.
pub const HEADS_REF_PREFIX: &str = "refs/heads/";

/// The ref a local branch lives at: `refs/heads/<branch>`.
pub fn heads_ref(branch: &str) -> String {
  format!("{HEADS_REF_PREFIX}{branch}")
}

/// The branch that a name spells on the remote, when the name carries the remote's prefix: `origin/<branch>` gives
/// `<branch>`, and any other name gives `None`.
pub fn strip_remote_ref(name: &str) -> Option<&str> {
  name.strip_prefix(REMOTE_NAME)?.strip_prefix('/')
}

/// The git config key of the remote's URL: `remote.origin.url`.
pub fn remote_url_key() -> String {
  format!("remote.{REMOTE_NAME}.url")
}

/// The git executable's name. Every spawn of this module runs it unless a test overrides it, and each other crate that
/// spawns git runs this name too.
pub const GIT_PROGRAM: &str = "git";

/// The global option that names a repository's git directory, as in `git --git-dir <path> log`.
pub const GIT_DIR_OPTION: &str = "--git-dir";
/// The global option that names a repository's work tree, as in `git --work-tree <path> status`.
pub const WORK_TREE_OPTION: &str = "--work-tree";
/// The global options that take the next word as their value, so a parser that looks for the subcommand skips both
/// words. A Rust parser that skips options by name takes this list; the command pattern of `features/usage`'s run-log
/// scan skips any option and needs no list. The shell wrapper `runtime/tasks/git_stash_guard/git` parses the options
/// itself, so a new option goes into both.
pub const GLOBAL_VALUE_OPTIONS: &[&str] = &[
  "-C",
  "-c",
  "--attr-source",
  "--config-env",
  GIT_DIR_OPTION,
  "--namespace",
  "--super-prefix",
  WORK_TREE_OPTION,
];

/// The URL scheme of a git remote that names a network location, as in `git://host/path`.
pub const GIT_SCHEME: &str = "git";

// Test hook (`test-hooks` feature, dev-dependency only): the git program override routes every spawn of this module
// through a test's `/bin/sh` script. Production builds spawn plain `git`.
#[cfg(feature = "test-hooks")]
static GIT_PROGRAM_OVERRIDE: Mutex<Option<(String, Vec<String>)>> = Mutex::new(None);

/// The git program this module spawns, with the arguments prepended before its own.
#[cfg(feature = "test-hooks")]
pub fn set_git_program_override(program: &str, prefix_args: &[&str]) {
  let mut override_value =
    GIT_PROGRAM_OVERRIDE.lock().expect("git program override is not poisoned");
  *override_value =
    Some((program.to_string(), prefix_args.iter().map(|argument| argument.to_string()).collect()));
}

/// Restores the plain `git` spawn.
#[cfg(feature = "test-hooks")]
pub fn clear_git_program_override() {
  *GIT_PROGRAM_OVERRIDE.lock().expect("git program override is not poisoned") = None;
}

/// The program and the arguments that come before each spawn's own arguments.
#[cfg(feature = "test-hooks")]
fn git_program() -> (String, Vec<String>) {
  GIT_PROGRAM_OVERRIDE
    .lock()
    .expect("git program override is not poisoned")
    .clone()
    .unwrap_or_else(|| (GIT_PROGRAM.to_string(), Vec::new()))
}

/// The program and the arguments that come before each spawn's own arguments: plain `git`.
#[cfg(not(feature = "test-hooks"))]
fn git_program() -> (String, Vec<String>) {
  (GIT_PROGRAM.to_string(), Vec::new())
}

/// A `git -C <repo>` command without the inherited `GIT_DIR` and `GIT_WORK_TREE`. A git hook runs with them set to
/// the repository whose hook it is, and git would read that repository in place of the one `-C` selects. The caller
/// adds the arguments and runs the command.
pub fn command_in(repo: &Path) -> Command {
  let mut command = Command::new(GIT_PROGRAM);
  command.arg("-C").arg(repo).env_remove(GIT_DIR_ENV).env_remove(GIT_WORK_TREE_ENV);
  command
}

/// `command_in` through this module's git program, for a caller whose tests put a stand-in there.
pub fn program_command_in(repo: &Path) -> Command {
  let (program, prefix_args) = git_program();
  let mut command = Command::new(program);
  command
    .args(prefix_args)
    .arg("-C")
    .arg(repo)
    .env_remove(GIT_DIR_ENV)
    .env_remove(GIT_WORK_TREE_ENV);
  command
}

/// The stripped stdout of `git <args>` run in `repo_root`, or `None` when git is missing, exits
/// non-zero, prints nothing, or outlives `timeout`. Each caller picks its own sentinel for `None`.
pub fn run(repo_root: &Path, args: &[&str], timeout: Duration) -> Option<String> {
  let (program, prefix_args) = git_program();
  let mut child = Command::new(program)
    .args(prefix_args)
    .args(args)
    .current_dir(repo_root)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .ok()?;
  let status = match child.wait_timeout(timeout) {
    Ok(Some(status)) => status,
    Ok(None) | Err(_) => {
      // The git process is abandoned either way; a failed kill leaves nothing to report beyond None.
      let _ = child.kill();
      let _ = child.wait();
      return None;
    }
  };
  if !status.success() {
    return None;
  }
  let mut stdout = String::new();
  Read::read_to_string(&mut child.stdout.take()?, &mut stdout).ok()?;
  let trimmed = stdout.trim();
  if trimmed.is_empty() { None } else { Some(trimmed.to_string()) }
}

/// The exit status and both captured streams of `git <args>` run in `repo_root`, with `env` set and no timeout. A spawn
/// failure is the error. A nonzero exit is not: the caller reads the status and words its own failure. The directory
/// goes in with `-C`, so a missing directory reaches the caller as a failed status that git reports.
pub fn output(repo_root: &Path, args: &[&str], env: &[(&str, &str)]) -> std::io::Result<Output> {
  let (program, prefix_args) = git_program();
  Command::new(program)
    .args(prefix_args)
    .arg("-C")
    .arg(repo_root)
    .args(args)
    .envs(env.iter().copied())
    .output()
}

/// The exit status and both captured streams of `git <args>` run in `repo_root`, like [`output`], but bounded by
/// `timeout`. The command leads a process group of its own, and at the limit the group is killed, so a git that
/// waits on a silent remote ends with the transport helpers it started. `Ok(None)` says `timeout` passed first; a
/// spawn failure is the error, and a nonzero exit is not: the caller reads the status.
pub fn output_bounded(
  repo_root: &Path,
  args: &[&str],
  env: &[(&str, &str)],
  timeout: Duration,
) -> std::io::Result<Option<Output>> {
  let (program, prefix_args) = git_program();
  let mut command = Command::new(program);
  command
    .args(prefix_args)
    .arg("-C")
    .arg(repo_root)
    .args(args)
    .envs(env.iter().copied())
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0);
  let mut child = command.spawn()?;
  let stdout = child.stdout.take().expect("git stdout is piped");
  let stderr = child.stderr.take().expect("git stderr is piped");
  let stdout_reader = thread::spawn(move || read_stream(stdout));
  let stderr_reader = thread::spawn(move || read_stream(stderr));
  let status = match child.wait_timeout(timeout) {
    Ok(Some(status)) => status,
    Ok(None) => {
      end_group(&mut child, stdout_reader, stderr_reader);
      return Ok(None);
    }
    Err(error) => {
      end_group(&mut child, stdout_reader, stderr_reader);
      return Err(error);
    }
  };
  Ok(Some(Output { status, stdout: joined(stdout_reader)?, stderr: joined(stderr_reader)? }))
}

/// `read_to_end` on one of git's pipes, on its own thread so a full pipe never stalls the wait.
fn read_stream(mut pipe: impl Read + Send + 'static) -> std::io::Result<Vec<u8>> {
  let mut bytes = Vec::new();
  pipe.read_to_end(&mut bytes)?;
  Ok(bytes)
}

/// The bytes a git output reader collected.
fn joined(reader: JoinHandle<std::io::Result<Vec<u8>>>) -> std::io::Result<Vec<u8>> {
  reader.join().expect("a git output reader does not panic")
}

/// Kills the process group that a git spawned with `process_group(0)` leads: git and the helpers it started, such as
/// `ssh` and `git-remote-https`. A failed send leaves the caller's timeout as the thing to report.
fn kill_group(leader: u32) {
  if let Ok(pid) = i32::try_from(leader) {
    let _ = process_signal::signal_group(Pid::from_raw(pid), Signal::SIGKILL);
  }
}

/// Ends the process group `child` leads and the child itself, then collects the readers: the group
/// kill reaches the helpers git started, and the direct kill covers a child that has not made its
/// group yet.
fn end_group(
  child: &mut Child,
  stdout_reader: JoinHandle<std::io::Result<Vec<u8>>>,
  stderr_reader: JoinHandle<std::io::Result<Vec<u8>>>,
) {
  kill_group(child.id());
  let _ = child.kill();
  let _ = child.wait();
  let _ = stdout_reader.join();
  let _ = stderr_reader.join();
}

/// The output of `git <args>` run in `repo_root`, with `stdin` piped in when it is `Some` and `env` set on the child.
/// `None` means `timeout` passed first. git stays in the caller's process group, so a stop sent to that group ends a
/// push with its caller; the timeout kills git's process tree, which holds `ssh` or `git-remote-https`. A spawn
/// failure is the error, and a nonzero exit is not: the caller reads the status.
///
/// The input is written while the output is drained, so a git that fills its stdout before it reads all its input
/// cannot block both pipes. A git that exits before it reads its input fails the write with a broken pipe; the exit
/// status carries that failure, so the broken pipe is not an error here.
pub async fn output_within(
  repo_root: &Path,
  args: &[&str],
  stdin: Option<Vec<u8>>,
  env: &[(&str, &str)],
  timeout: Duration,
) -> std::io::Result<Option<Output>> {
  output_of(within_command(repo_root, args, env), stdin, timeout, false).await
}

/// `output_within` with no input, for a git that runs in a process group of its own: a signal sent to the caller's
/// group does not reach it. At the timeout the whole group is killed, so the helpers git started end with it.
pub async fn output_in_own_group_within(
  repo_root: &Path,
  args: &[&str],
  env: &[(&str, &str)],
  timeout: Duration,
) -> std::io::Result<Option<Output>> {
  output_of(within_command(repo_root, args, env), None, timeout, true).await
}

/// Runs a Git command prepared with `command_in` in its own group under the same deadline as
/// `output_in_own_group_within`. The command keeps its environment removals.
pub async fn command_output_in_own_group_within(
  command: Command,
  timeout: Duration,
) -> std::io::Result<Option<Output>> {
  output_of(command.into(), None, timeout, true).await
}

fn within_command(
  repo_root: &Path,
  args: &[&str],
  env: &[(&str, &str)],
) -> tokio::process::Command {
  let (program, prefix_args) = git_program();
  let mut command = tokio::process::Command::new(program);
  command.args(prefix_args).args(args).current_dir(repo_root).envs(env.iter().copied());
  command
}

async fn output_of(
  mut command: tokio::process::Command,
  stdin: Option<Vec<u8>>,
  timeout: Duration,
  leads_group: bool,
) -> std::io::Result<Option<Output>> {
  if leads_group {
    command.process_group(0);
  }
  command
    .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
  let mut child = command.spawn()?;
  let mut stdout = child.stdout.take().expect("git stdout is piped");
  let mut stderr = child.stderr.take().expect("git stderr is piped");
  let child_stdin = child.stdin.take();
  let write = async move {
    let Some(bytes) = stdin else {
      return Ok(());
    };
    let mut child_stdin = child_stdin.expect("git stdin is piped when input is present");
    match child_stdin.write_all(&bytes).await {
      Ok(()) => Ok(()),
      Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
      Err(error) => Err(error),
    }
  };
  // A helper can hold a pipe open after git exits. Drain both pipes before reaping git so
  // its pid cannot be reused while the timeout is still armed.
  let finished = async {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let (written, read_out, read_err) =
      tokio::join!(write, stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
    let status = child.wait().await?;
    written?;
    read_out?;
    read_err?;
    Ok(Some(Output { status, stdout: out, stderr: err }))
  };
  match tokio::time::timeout(timeout, finished).await {
    Ok(result) => result,
    Err(_) => {
      // git is not reaped yet, so the pid still names it.
      if let Some(pid) = child.id() {
        if leads_group {
          kill_group(pid);
        } else {
          process_signal::kill_tree(pid);
        }
      }
      Ok(None)
    }
  }
}

/// The short HEAD sha.
pub fn head_sha(repo_root: &Path, timeout: Duration) -> Option<String> {
  run(repo_root, &short_id_args("HEAD"), timeout)
}

/// Whether git accepts `reference` as a ref name, by `git check-ref-format <reference>`. The name is checked without a
/// repository, so the command runs in the caller's directory. A spawn failure is the error.
pub fn ref_name_is_valid(reference: &str) -> std::io::Result<bool> {
  let (program, prefix_args) = git_program();
  let status =
    Command::new(program).args(prefix_args).args(["check-ref-format", reference]).status()?;
  Ok(status.success())
}

/// The arguments that probe whether the object `spec` names exists: `git cat-file -e <spec>`.
///
/// The probe prints nothing and answers in its exit status: 0 when the object is there, 1 when a well-formed name
/// matches no object, and 128 when git cannot resolve the spec, as for `<revision>:<path>` whose path is absent at
/// that revision. A caller reads that status, so [`run`], which folds a non-zero status and empty stdout into
/// `None`, cannot answer the probe.
pub fn object_exists_args(spec: &str) -> [&str; 3] {
  ["cat-file", "-e", spec]
}

/// The arguments that name the merge base of `base` and `head`: `git merge-base <base> <head>`.
pub fn merge_base_args<'a>(base: &'a str, head: &'a str) -> [&'a str; 3] {
  ["merge-base", base, head]
}

/// The arguments that test whether `ancestor` is reachable from `descendant`: `git merge-base --is-ancestor
/// <ancestor> <descendant>`. The test prints nothing and answers in its exit status: 0 when the ancestor is
/// reachable, 1 when it is not.
pub fn ancestry_args<'a>(ancestor: &'a str, descendant: &'a str) -> [&'a str; 4] {
  ["merge-base", "--is-ancestor", ancestor, descendant]
}

/// The query for the repository's common git directory, which a linked worktree shares with its main checkout. Git
/// prints the path absolute.
pub fn common_dir_args() -> [&'static str; 3] {
  ["rev-parse", "--path-format=absolute", "--git-common-dir"]
}

/// The query for the root of the work tree that holds the directory git runs in. Git fails where no work tree holds
/// that directory, as in a bare repository.
pub fn top_level_args() -> [&'static str; 2] {
  ["rev-parse", "--show-toplevel"]
}

/// Arguments that print the absolute git directory of the checkout.
pub fn git_dir_args() -> [&'static str; 2] {
  ["rev-parse", "--absolute-git-dir"]
}

/// The query for the untracked files of a checkout that no ignore rule matches. Git separates the paths with NUL.
pub fn untracked_files_args() -> [&'static str; 4] {
  ["ls-files", "-z", "--others", "--exclude-standard"]
}

/// The query for the untracked files of a checkout that an ignore rule matches. Git separates the paths with NUL.
pub fn ignored_files_args() -> [&'static str; 5] {
  ["ls-files", "-z", "--others", "--ignored", "--exclude-standard"]
}

/// The query for the tracked files and the untracked files that no ignore rule matches. Git separates the paths with
/// NUL. A caller that limits the listing appends `--` and its paths.
pub fn unignored_files_args() -> [&'static str; 5] {
  ["ls-files", "-z", "--cached", "--others", "--exclude-standard"]
}

/// The query for the index entries, each as `<mode> <object> <stage>\t<path>`. Git separates the entries with NUL.
pub fn index_entries_args() -> [&'static str; 3] {
  ["ls-files", "-z", "--stage"]
}

/// The query for the full name of the branch `HEAD` is on: `git symbolic-ref -q HEAD`. It exits 1
/// and prints nothing on a detached `HEAD`.
pub fn head_ref_args() -> [&'static str; 3] {
  ["symbolic-ref", "-q", "HEAD"]
}

/// The query for the short name of the branch `HEAD` is on. It exits 1 and prints nothing on a
/// detached `HEAD`.
pub fn head_branch_args() -> [&'static str; 4] {
  ["symbolic-ref", "--quiet", "--short", "HEAD"]
}

/// `head_branch_args` without `--quiet`: on a detached `HEAD`, git states that on stderr, for a
/// caller that shows it.
pub fn head_branch_or_error_args() -> [&'static str; 3] {
  ["symbolic-ref", "--short", "HEAD"]
}

/// The arguments that test whether the ref `reference` exists: `git show-ref --verify --quiet
/// <reference>`. `reference` is a full ref name, such as the one `heads_ref` gives. The test
/// prints nothing and answers in its exit status: 0 when the ref exists, 1 when it does not.
pub fn ref_exists_args(reference: &str) -> [&str; 4] {
  ["show-ref", VERIFY_OPTION, "--quiet", reference]
}

/// The arguments that find a commit no remote has: `git rev-list --max-count=1 --all --not
/// --remotes`. Git prints the sha of one commit that a ref reaches and no remote-tracking ref
/// does, and prints nothing when there is none.
pub fn unpushed_commit_args() -> [&'static str; 5] {
  ["rev-list", "--max-count=1", "--all", "--not", "--remotes"]
}

/// The option that makes git verify what it is given: `rev-parse --verify`, `show-ref --verify`,
/// `tag --verify`.
pub const VERIFY_OPTION: &str = "--verify";

/// The arguments that resolve `name` to the object it names: `git rev-parse --verify --quiet
/// <name>`. Git prints the sha and exits 0. A name that resolves to nothing exits 1 and prints
/// nothing.
pub fn resolve_args(name: &str) -> [&str; 4] {
  ["rev-parse", VERIFY_OPTION, "--quiet", name]
}

/// The arguments that print the object id of each of `revisions`, one per line: `git rev-parse
/// <revision>...`. A revision that names nothing exits nonzero with the reason on stderr.
pub fn object_id_args<'a>(revisions: &[&'a str]) -> Vec<&'a str> {
  [&["rev-parse"], revisions].concat()
}

/// The arguments that print the short object id of `revision`: `git rev-parse --short <revision>`.
pub fn short_id_args(revision: &str) -> [&str; 3] {
  ["rev-parse", "--short", revision]
}

/// The query for the short name of the branch `HEAD` is on, as `git rev-parse --abbrev-ref HEAD`.
/// Unlike `head_branch_args`, a detached `HEAD` exits 0 and prints `HEAD`.
pub fn head_abbrev_args() -> [&'static str; 3] {
  ["rev-parse", "--abbrev-ref", "HEAD"]
}

/// The query that prints `true` or `false`: whether the repository's history is cut.
pub fn shallow_repository_args() -> [&'static str; 2] {
  ["rev-parse", "--is-shallow-repository"]
}

/// The arguments that add a worktree at `path` on a new branch `branch` started at `start`:
/// `git worktree add --no-track -b <branch> <path> <start>`. The branch gets no upstream: each one adds a section to the
/// repository's shared config, which every git command there parses.
pub fn worktree_add_new_branch_args<'a>(
  branch: &'a str,
  path: &'a str,
  start: &'a str,
) -> [&'a str; 7] {
  ["worktree", "add", "--no-track", "-b", branch, path, start]
}

/// The arguments that add a worktree at `path` on the existing branch `branch`: `git worktree add <path> <branch>`.
pub fn worktree_add_existing_branch_args<'a>(path: &'a str, branch: &'a str) -> [&'a str; 4] {
  ["worktree", "add", path, branch]
}

/// The arguments that add a detached worktree at `path`, checked out at `commit`: `git worktree add --detach <path>
/// <commit>`. No branch is checked out in it, so it never collides with a branch another worktree holds.
pub fn worktree_add_detached_args<'a>(path: &'a str, commit: &'a str) -> [&'a str; 5] {
  ["worktree", "add", "--detach", path, commit]
}

/// The arguments that remove the worktree at `path` even when it holds local changes: `git worktree remove --force
/// <path>`. Without `--force`, git refuses a worktree with modified tracked files or untracked files.
pub fn worktree_remove_forced_args(path: &str) -> [&str; 4] {
  ["worktree", "remove", "--force", path]
}

/// The arguments that drop the records of worktrees whose directories are gone: `git worktree prune`.
pub fn worktree_prune_args() -> [&'static str; 2] {
  ["worktree", "prune"]
}

/// The arguments of the diff an archive keeps of a checkout's tracked changes: `git diff --binary HEAD`. The diff
/// covers staged and unstaged changes and embeds binary content, so `git apply` restores both.
pub fn tracked_diff_args() -> [&'static str; 3] {
  ["diff", "--binary", "HEAD"]
}

/// The name under which a worktree archive keeps the `tracked_diff_args` diff.
pub const TRACKED_PATCH_NAME: &str = "tracked.patch";

#[cfg(test)]
mod tests {
  use std::fs::Permissions;
  use std::net::TcpListener;
  use std::os::unix::fs::PermissionsExt as _;
  use std::process::Command;

  use tempfile::TempDir;
  use tokio::runtime::Builder;

  use super::*;

  #[test]
  fn the_object_probe_is_cat_file_with_the_existence_flag() {
    assert_eq!(object_exists_args("HEAD^{commit}"), ["cat-file", "-e", "HEAD^{commit}"]);
  }

  #[test]
  fn the_merge_base_args_name_the_two_commits() {
    assert_eq!(merge_base_args("origin/main", "HEAD"), ["merge-base", "origin/main", "HEAD"]);
  }

  #[test]
  fn the_ancestry_args_carry_the_is_ancestor_flag() {
    assert_eq!(
      ancestry_args("origin/main", "HEAD"),
      ["merge-base", "--is-ancestor", "origin/main", "HEAD"]
    );
  }

  #[test]
  fn the_forced_worktree_remove_args_carry_the_force_flag() {
    assert_eq!(worktree_remove_forced_args("/w/a"), ["worktree", "remove", "--force", "/w/a"]);
  }

  /// A repository with one empty commit, made by the git CLI that the server runs.
  fn repo_with_one_commit() -> TempDir {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
      let status = Command::new("git").args(args).current_dir(repo.path()).status().unwrap();
      assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&[
      "-c",
      "user.name=synthetic",
      "-c",
      "user.email=synthetic@example.test",
      "commit",
      "-q",
      "--allow-empty",
      "-m",
      "synthetic",
    ]);
    repo
  }

  #[ignore = "integration"]
  #[test]
  fn run_returns_the_trimmed_stdout_of_a_successful_command() {
    let repo = repo_with_one_commit();
    let timeout = Duration::from_secs(30);
    assert_eq!(
      run(repo.path(), &["rev-parse", "--is-inside-work-tree"], timeout).as_deref(),
      Some("true")
    );
    let short = Command::new("git")
      .args(["rev-parse", "--short", "HEAD"])
      .current_dir(repo.path())
      .output()
      .unwrap();
    let expected = String::from_utf8(short.stdout).unwrap().trim().to_string();
    assert_eq!(head_sha(repo.path(), timeout), Some(expected));
  }

  #[ignore = "integration"]
  #[test]
  fn run_is_none_when_the_command_fails() {
    let not_a_repo = tempfile::tempdir().unwrap();
    assert_eq!(
      run(not_a_repo.path(), &["rev-parse", "--short", "HEAD"], Duration::from_secs(30)),
      None
    );
  }

  /// A git that outlives the timeout answers `None`, not an error: a caller bounds a hung git with it. The alias sleeps
  /// five seconds, far past the 200 ms timeout, so the answer does not depend on how fast git starts. It waits out the
  /// timeout, so it is an integration test and stays out of the unit-test time gate.
  #[ignore = "integration"]
  #[test]
  fn output_within_is_none_when_git_outlives_the_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let outcome = runtime.block_on(output_within(
      dir.path(),
      &["-c", "alias.nap=!sleep 5", "nap"],
      None,
      &[],
      Duration::from_millis(200),
    ));
    assert!(outcome.unwrap().is_none());
  }

  #[ignore = "integration"]
  #[test]
  fn a_timed_out_push_leaves_no_process_of_its_group_alive() {
    assert_a_timed_out_push_leaves_no_helper(true);
  }

  /// The landing's push to main must end with a stopped caller, so `output_within` leaves git in the caller's group.
  /// The push hook reports the group it runs in.
  #[ignore = "integration"]
  #[test]
  fn an_output_within_push_stays_in_the_callers_process_group() {
    let repo = repo_with_one_commit();
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    assert!(
      Command::new("git").args(["init", "-q", "--bare"]).arg(&origin).status().unwrap().success()
    );
    let hook = dir.path().join("pre-push");
    std::fs::write(&hook, "#!/bin/sh\ncut -d' ' -f5 /proc/$$/stat >\"$GROUP_FILE\"\n").unwrap();
    std::fs::set_permissions(&hook, Permissions::from_mode(0o755)).unwrap();
    let group_file = dir.path().join("group");
    let hooks = format!("core.hooksPath={}", dir.path().display());
    let args = ["-c", hooks.as_str(), "push", origin.to_str().unwrap(), "HEAD:refs/heads/main"];
    let env = [("GROUP_FILE", group_file.to_str().unwrap())];
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let output = runtime
      .block_on(output_within(repo.path(), &args, None, &env, Duration::from_secs(30)))
      .unwrap()
      .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let pushed_in = std::fs::read_to_string(group_file).unwrap();
    assert_eq!(pushed_in.trim(), nix::unistd::getpgrp().to_string());
  }

  #[ignore = "integration"]
  #[test]
  fn output_within_ends_the_transport_of_a_timed_out_push() {
    assert_a_timed_out_push_leaves_no_helper(false);
  }

  /// A push to an origin that accepts and never answers leaves `git-remote-http` waiting on the connection. The read
  /// ends only when every process that holds the connection has ended.
  fn assert_a_timed_out_push_leaves_no_helper(own_group: bool) {
    let repo = repo_with_one_commit();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/stalled.git", listener.local_addr().unwrap());
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let args = ["push", url.as_str(), "HEAD:refs/heads/main"];
    let env = [("no_proxy", "127.0.0.1")];
    let limit = Duration::from_secs(2);
    let outcome = runtime.block_on(async {
      if own_group {
        output_in_own_group_within(repo.path(), &args, &env, limit).await
      } else {
        output_within(repo.path(), &args, None, &env, limit).await
      }
    });
    assert!(outcome.unwrap().is_none());
    listener.set_nonblocking(true).unwrap();
    let mut connection = listener.accept().unwrap().0;
    connection.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    connection
      .read_to_end(&mut Vec::new())
      .expect("a helper of the push still holds the connection");
  }
}
