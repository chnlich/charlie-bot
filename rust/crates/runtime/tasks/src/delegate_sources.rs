//! The source checks a delegation's task spec passes, shared by the CLI's `delegate` and the server's delegate route.
//!
//! A repository task names no local copy of its own repository as a source: the copy's writes would land outside the
//! task's branch. A repo-less implement names no path in a checkout under the workspace dirs: its work would land in a
//! repository, and its review run has none to land on. Each check reads the spec's `## Source Files` section or its
//! whole text, and each refusal names the form the spec should take. The server's route runs the same checks off its
//! async workers through [`check_off_runtime`].

mod content;
mod local_copy;
mod normalize;
pub use local_copy::SourceCheckError;
use local_copy::{git_objects, local_source, output_text};
use normalize::Refs;

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::paths;

use crate::task_spec_headings::{SOURCE_FILES, is_heading, is_next_heading};

/// Normalize and check the resulting source list with one fetch per branch.
pub fn normalize(
  spec: &str,
  repo: Option<(&Path, &str)>,
  allowed: &[&Path],
) -> Result<String, SourceCheckError> {
  let mut cache = Refs::default();
  let text = normalize::rewrite(spec, repo, allowed, &mut cache)?;
  check_with_refs(&text, repo, allowed, &mut cache)?;
  Ok(text)
}

/// The directory that locates a path: the path itself when it is a directory, else its nearest existing ancestor. An
/// output the worker creates lies where its nearest existing directory lies.
fn location_dir(path: &Path) -> &Path {
  path
    .ancestors()
    .find(|ancestor| ancestor.is_dir())
    .expect("an absolute path has the root as an existing ancestor")
}

/// Refuse tmpfs source files outside `allowed`, and, when `repo` is present, a source inside a local copy of that
/// repository. A spec without that section names no source.
pub fn check_source_files(
  spec: &str,
  repo: Option<(&Path, &str)>,
  allowed: &[&Path],
) -> Result<(), SourceCheckError> {
  check_with_refs(spec, repo, allowed, &mut Refs::default())
}

fn check_with_refs(
  spec: &str,
  repo: Option<(&Path, &str)>,
  allowed: &[&Path],
  cache: &mut Refs,
) -> Result<(), SourceCheckError> {
  let lines: Vec<_> = spec.lines().collect();
  let Some(start) = lines.iter().position(|line| is_heading(line, SOURCE_FILES)) else {
    return Ok(());
  };
  let mut target = None;
  let source_entries = lines.iter().skip(start + 1).take_while(|line| !is_next_heading(line));
  for line in source_entries {
    let Some(entry) = line.trim().strip_prefix("- ") else { continue };
    if entry == "(none)" {
      continue;
    }
    if !Path::new(entry).is_absolute() {
      normalize::check_relative(cache, entry, repo, allowed)?;
      continue;
    }
    let path = PathBuf::from(entry);
    let resolved = path
      .canonicalize()
      .map_err(|error| SourceCheckError::Failed(format!("resolve {}: {error}", path.display())))?;
    if let Some((repo, _)) = repo
      && let Some((relative, root)) = local_source(&resolved, repo, &mut target)?
    {
      return Err(SourceCheckError::Refused(format!(
        "task spec source {} is in repository copy {}; name {} in the task body relative to the worktree",
        path.display(),
        root.display(),
        relative.display()
      )));
    }
    if paths::tmpfs_outside(&path, allowed) {
      return Err(SourceCheckError::Refused(format!(
        "task spec source {} is under a tmpfs root outside the allowed directories; name a durable path",
        path.display()
      )));
    }
  }
  Ok(())
}

/// The delegate route's two source checks on owned inputs, moved off the async workers: both block
/// on git and filesystem reads, the remote calls among them bounded by the remote limit.
/// `repo_less_implement` runs [`check_repo_less_implement`] after [`check_source_files`], as the
/// route does for a repo-less implement. A panic of the blocking task is a failure of the check.
/// A passed check returns origin's tip of the task base branch when it read one, so the base check
/// after it does not ask origin again.
pub async fn check_off_runtime(
  spec: String,
  repo: Option<(PathBuf, String)>,
  allowed: Vec<PathBuf>,
  workspace_dirs: Vec<String>,
  repo_less_implement: bool,
) -> Result<Option<String>, SourceCheckError> {
  tokio::task::spawn_blocking(move || {
    let repo = repo.as_ref().map(|(path, base)| (path.as_path(), base.as_str()));
    let allowed: Vec<&Path> = allowed.iter().map(PathBuf::as_path).collect();
    let mut refs = Refs::default();
    check_with_refs(&spec, repo, &allowed, &mut refs)?;
    if repo_less_implement {
      check_repo_less_implement(&spec, &workspace_dirs)?;
    }
    Ok(refs.base_tip)
  })
  .await
  .unwrap_or_else(|error| Err(SourceCheckError::Failed(format!("source check failed: {error}"))))
}

/// Refuse a repo-less implement spec that names a path in a git checkout under `workspace_dirs`. That work lands in a
/// repository, and without a repository its review run has none to land on. A checkout is a direct child of a workspace
/// dir that holds `.git`. The spec names a path as an absolute or `~/` form anywhere in its text, or as a repo-relative
/// token that names a path of a checkout: from the checkout's root (`dir/file`, `./dir/file`, `<ref>:dir/file`), or as
/// whole path components of a tracked path (`dir/file` for `rust/dir/file`). Host files and session artifacts lie in no
/// checkout. The tracked paths are listed only when the spec names a partial path, so a spec without one runs no `git`.
/// A spec that names no path at all is refused too: a repo-less implement lands on the host paths it names, so without
/// one there is nothing to land and nothing for its review to read.
pub fn check_repo_less_implement(
  spec: &str,
  workspace_dirs: &[String],
) -> Result<(), SourceCheckError> {
  if !names_a_path(spec) {
    return Err(SourceCheckError::Refused(
      "the repo-less implement names no path, so it has no host file to land on. A repo-less implement lands on the \
       host paths its spec names. For work in a repository pass --repo <checkout> --base-branch <branch>; for a command \
       run that edits no file pass --task-type script-run"
        .to_string(),
    ));
  }
  let workspaces: Vec<PathBuf> =
    workspace_dirs.iter().map(|dir| paths::realpath(Path::new(dir))).collect();
  let checkouts = checkouts(&workspaces)?;
  let tokens: Vec<&str> = named_path_tokens(spec).collect();
  let tracked = if tokens.iter().any(|token| is_partial_path(token)) {
    tracked_files(&checkouts)?
  } else {
    Vec::new()
  };
  for token in tokens {
    if let Some(root) = holding_checkout(token, &checkouts, &tracked)? {
      return Err(SourceCheckError::Refused(format!(
        "task spec names {token}, a path in repository {} under paths.workspace_dirs: a repo-less implement names only \
         host and session paths. For work in that repository pass --repo {} and --base-branch <branch>; to cite the \
         file as reference only, drop the path from the spec",
        root.display(),
        root.display()
      )));
    }
  }
  Ok(())
}

/// The git checkouts under the workspace dirs: each direct child of a workspace dir that holds `.git`. A configured dir
/// that does not exist holds no checkout.
fn checkouts(workspaces: &[PathBuf]) -> Result<Vec<PathBuf>, SourceCheckError> {
  let mut roots = Vec::new();
  for workspace in workspaces.iter().filter(|dir| dir.is_dir()) {
    let read_error = |error: std::io::Error| {
      SourceCheckError::Failed(format!("read {}: {error}", workspace.display()))
    };
    for entry in fs::read_dir(workspace).map_err(read_error)? {
      let path = entry.map_err(read_error)?.path();
      if path.is_dir() && path.join(GIT_DIR_NAME).exists() {
        roots.push(path.canonicalize().map_err(read_error)?);
      }
    }
  }
  Ok(roots)
}

/// The tracked paths of each checkout, each framed in slashes (`/dir/file/`) so that a token matches whole components.
/// The listings run in parallel, one `git ls-files` per checkout.
fn tracked_files(checkouts: &[PathBuf]) -> Result<Vec<Vec<String>>, SourceCheckError> {
  std::thread::scope(|scope| {
    let listings: Vec<_> =
      checkouts.iter().map(|root| scope.spawn(move || list_tracked(root))).collect();
    listings
      .into_iter()
      .map(|listing| listing.join().expect("a tracked-file listing does not panic"))
      .collect()
  })
}

fn list_tracked(root: &Path) -> Result<Vec<String>, SourceCheckError> {
  let listed = git_objects(root, &["ls-files", "-z"])?;
  if !listed.status.success() {
    let error = output_text(&listed.stderr)?;
    return Err(SourceCheckError::Failed(format!(
      "list tracked files of {}: {error}",
      root.display()
    )));
  }
  listed
    .stdout
    .split(|byte| *byte == 0)
    .filter(|path| !path.is_empty())
    .map(|path| {
      let path = std::str::from_utf8(path).map_err(|error| {
        SourceCheckError::Failed(format!("decode a tracked path of {}: {error}", root.display()))
      })?;
      Ok(format!("/{path}/"))
    })
    .collect()
}

/// The root of the checkout that holds the path a token names, or `None` when no checkout holds it. An absolute or `~/`
/// token is held by the checkout that holds its nearest existing directory. A relative token is held by a checkout that
/// has it at its root, or, when it is a partial path, by a checkout that tracks a path in which the token's components
/// appear whole. A token of one component (`src/`) is held only at a root. `tracked` holds one listing per checkout
/// whenever the spec names a partial path.
fn holding_checkout(
  token: &str,
  checkouts: &[PathBuf],
  tracked: &[Vec<String>],
) -> Result<Option<PathBuf>, SourceCheckError> {
  if token.starts_with('/') || token.starts_with("~/") {
    let path = PathBuf::from(paths::expanduser(token));
    if !path.is_absolute() {
      return Err(SourceCheckError::Failed(format!(
        "expand {token}: the home directory is unknown"
      )));
    }
    let location = location_dir(&path)
      .canonicalize()
      .map_err(|error| SourceCheckError::Failed(format!("resolve {}: {error}", path.display())))?;
    return Ok(checkouts.iter().find(|root| location.starts_with(root)).cloned());
  }
  let components = format!("/{}/", relative_body(token));
  let partial = is_partial_path(token);
  Ok(checkouts.iter().enumerate().find_map(|(index, root)| {
    let at_root = root.join(token).exists();
    let within = partial && tracked[index].iter().any(|file| file.contains(&components));
    (at_root || within).then(|| root.clone())
  }))
}

/// A relative token's path without a leading `./` or a trailing `/`.
fn relative_body(token: &str) -> &str {
  token.trim_start_matches("./").trim_end_matches('/')
}

/// A relative token whose path has a `/` in it: a partial path, which names a tracked file by the tail of its path.
fn is_partial_path(token: &str) -> bool {
  !token.starts_with('/') && !token.starts_with("~/") && relative_body(token).contains('/')
}

/// The characters that end a word of the spec text: whitespace and the punctuation that wraps a path.
fn is_word_break(c: char) -> bool {
  c.is_whitespace() || "`'\"()[]{}<>,;|=".contains(c)
}

/// Whether the spec names a path: a word holds a `/` and is not a URL. A variable path (`$CHARLIEBOT_HOME/LESSONS.md`)
/// counts here, which `named_path_tokens` leaves out.
fn names_a_path(spec: &str) -> bool {
  spec.split(is_word_break).any(|word| word.contains('/') && !word.contains("://"))
}

/// The path-like tokens of the spec text: a `/`-bearing run that starts with `/`, `~/`, `.` or a name character.
/// Each `:` splits a token, so a `:line` suffix and a `<branch>:<path>` ref both yield their path. Trailing punctuation
/// is removed. Variables, globs, URLs and `..` are not paths here.
fn named_path_tokens(spec: &str) -> impl Iterator<Item = &str> {
  spec
    .split(is_word_break)
    .flat_map(|token| token.split(':'))
    .map(|token| token.trim_end_matches(['.', '!', '?']))
    .filter(|token| {
      token.contains('/') && !token.contains(['$', '*', '?', '@']) && !token.contains("//")
    })
    .filter(|token| !token.contains(".."))
    .filter(|token| {
      token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn run_git(dir: &Path, args: &[&str]) {
    let status =
      std::process::Command::new("git").args(args).current_dir(dir).status().expect("run git");
    assert!(status.success(), "git {args:?} in {} failed", dir.display());
  }

  /// A temporary home whose workspace dir `workspace` holds the checkout `project`. The checkout tracks
  /// `rust/tasks/src/land_queue/owner.rs` and nothing else.
  fn home_with_checkout() -> (tempfile::TempDir, String) {
    let home = tempfile::tempdir().expect("a temporary home");
    let checkout = home.path().join("workspace/project");
    let tracked = checkout.join("rust/tasks/src/land_queue/owner.rs");
    std::fs::create_dir_all(tracked.parent().expect("a file has a parent"))
      .expect("create the checkout");
    std::fs::write(&tracked, "owner\n").expect("write the tracked file");
    run_git(&checkout, &["init", "-q"]);
    run_git(&checkout, &["add", "rust"]);
    let workspace = home.path().join("workspace").display().to_string();
    (home, workspace)
  }

  /// The spec form of task 6606a4ad, which names `land_queue/owner.rs`: a partial path of the tracked file.
  #[test]
  fn a_partial_path_of_a_tracked_file_is_refused_and_names_its_repository() {
    let (home, workspace) = home_with_checkout();
    let checkout =
      home.path().join("workspace/project").canonicalize().expect("the checkout exists");
    let spec = "## Goal\n\nLand through `charliebot land`.\n\n## Files\n- `land_queue.rs:788-789`\n\
      - `land_queue/owner.rs:64-67`\n";

    let error = check_repo_less_implement(spec, &[workspace])
      .expect_err("a partial repository path is refused");

    let SourceCheckError::Refused(message) = &error else {
      panic!("expected a refusal, got {error}")
    };
    assert!(message.contains(&format!("--repo {}", checkout.display())), "{message}");
  }

  /// A host-file spec stays accepted: its absolute path lies outside every checkout, and its relative token names no
  /// tracked path.
  #[test]
  fn a_host_file_spec_with_no_repository_path_is_accepted() {
    let (home, workspace) = home_with_checkout();
    let host_file = home.path().join("LESSONS.md");
    let spec = format!("## Goal\n\nRead {} and write notes/today.md.\n", host_file.display());

    check_repo_less_implement(&spec, &[workspace]).expect("a host-file spec passes");
  }

  /// A repo-less implement that names no path has no host file to land on, so it is refused. The refusal names both
  /// forms that give the work a landing: a repository with `--repo`, and a command run with `--task-type script-run`.
  /// A URL is no path.
  #[test]
  fn a_repo_less_implement_that_names_no_path_is_refused_and_names_both_forms() {
    let spec = "## Goal\n\nSummarize the suite's status, see \
      https://example.test/status.\n";

    let error = check_repo_less_implement(spec, &[]).expect_err("a spec with no path is refused");

    let SourceCheckError::Refused(message) = &error else {
      panic!("expected a refusal, got {error}")
    };
    assert!(message.contains("--repo"), "{message}");
    assert!(message.contains("--task-type script-run"), "{message}");
  }

  /// A host file named through a variable is a host path, which lies in no checkout, so the spec stays accepted.
  #[test]
  fn a_host_file_spec_that_names_its_path_through_a_variable_is_accepted() {
    let (_home, workspace) = home_with_checkout();
    let spec = "## Goal\n\nAppend the note to $CHARLIEBOT_HOME/LESSONS.md.\n";

    check_repo_less_implement(spec, &[workspace]).expect("a variable host path passes");
  }

  #[test]
  fn source_files_outside_the_allowed_home_are_refused_even_without_a_repository() {
    use std::os::unix::fs::symlink;

    let home = tempfile::Builder::new().prefix("source-home-").tempdir().expect("a temporary home");
    let outside = tempfile::Builder::new()
      .prefix("source-outside-")
      .tempdir()
      .expect("a separate temporary directory");
    let allowed = home.path().join("source.md");
    let external = outside.path().join("source.md");
    let linked = home.path().join("linked.md");
    let alias = outside.path().join("home-link");
    let aliased = alias.join("source.md");
    std::fs::write(&allowed, "allowed").unwrap();
    std::fs::write(&external, "external").unwrap();
    symlink(&external, &linked).unwrap();
    symlink(home.path(), &alias).unwrap();

    let spec = |path: &Path| {
      format!("## Source Files\n- {}\n## Expected Outputs\n- (none)\n", path.display())
    };
    check_source_files(&spec(&allowed), None, &[home.path()])
      .expect("a source under the allowed home passes");

    for path in [&external, &linked, &aliased] {
      let error = check_source_files(&spec(path), None, &[home.path()])
        .expect_err("a source outside the home is refused");
      let SourceCheckError::Refused(message) = error else {
        panic!("expected a refusal, got {error}");
      };
      assert!(message.contains("tmpfs root outside the allowed directories"), "{message}");
    }
  }

  /// Serializes the tests that hang a remote: the git program override is process-global.
  static REMOTE_HANG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

  /// The limit of a remote call a test hangs on purpose.
  const HUNG_REMOTE_LIMIT: std::time::Duration = std::time::Duration::from_millis(300);

  /// Takes the process-global remote-hang lock, ignoring a poison a failed earlier test left.
  fn remote_hang_lock() -> std::sync::MutexGuard<'static, ()> {
    REMOTE_HANG_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
  }

  /// A repository whose `origin` is a local bare repository, plus a fake `git` that hangs the
  /// remote verb the `hang` file names and records the hung process's pid. Every other call
  /// delegates to the real git. A test holds [`REMOTE_HANG_LOCK`] for the fixture's whole life.
  struct HangingRemote {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    hang_file: PathBuf,
    pid_file: PathBuf,
  }

  impl HangingRemote {
    fn new() -> Self {
      let dir = tempfile::tempdir().expect("a temporary directory");
      let tmp = dir.path();
      run_git(tmp, &["init", "-q", "-b", "main", "repo"]);
      let repo = tmp.join("repo");
      run_git(&repo, &["config", "user.name", "Test"]);
      run_git(&repo, &["config", "user.email", "test@example.test"]);
      std::fs::create_dir(repo.join("src")).expect("create src");
      std::fs::write(repo.join("src/code.rs"), "code").expect("write the tracked file");
      run_git(&repo, &["add", "."]);
      run_git(&repo, &["commit", "-qm", "initial"]);
      run_git(tmp, &["clone", "--bare", "-q", "repo", "origin.git"]);
      run_git(&repo, &["remote", "add", "origin", tmp.join("origin.git").to_str().unwrap()]);
      let hang_file = tmp.join("hang-verb");
      let pid_file = tmp.join("hung-pid");
      let script = format!(
        r#"#!/bin/sh
# charliebot-tasks test double for git: hangs the remote verb the hang file names in the test
# repository, delegates every other call to the real git.
if [ "$1" = "-C" ] && [ "$2" = '{repo}' ]; then
  case "$3" in
    ls-remote|fetch|cat-file)
      hang=$(cat '{hang}' 2>/dev/null)
      if [ "$hang" = "$3" ]; then
        echo $$ > '{pid}'
        exec sleep 30
      fi
      ;;
  esac
fi
exec /usr/bin/git "$@"
"#,
        repo = repo.display(),
        hang = hang_file.display(),
        pid = pid_file.display(),
      );
      let script_path = tmp.join("hang-git.sh");
      std::fs::write(&script_path, script).expect("write the git double");
      charliebot_core::git::set_git_program_override(
        "/bin/sh",
        &[&script_path.display().to_string()],
      );
      Self { _dir: dir, repo, hang_file, pid_file }
    }

    /// Name the remote verb the double hangs: `ls-remote` or `fetch`.
    fn hang(&self, verb: &str) {
      std::fs::write(&self.hang_file, verb).expect("name the hung verb");
    }

    /// The process the hung call recorded is gone: the check's bound killed its whole group.
    fn assert_hung_process_gone(&self) {
      let pid: i32 = std::fs::read_to_string(&self.pid_file)
        .expect("the hung call recorded its pid")
        .trim()
        .parse()
        .expect("the recorded pid is a number");
      for _ in 0..250 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
          return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
      }
      panic!("pid {pid} outlived the check");
    }
  }

  impl Drop for HangingRemote {
    fn drop(&mut self) {
      charliebot_core::git::clear_git_program_override();
    }
  }

  /// `fetch_branch` runs again only while another process holds the tracking ref, against a `git` stand-in whose
  /// fetches fail with a given stderr for the first calls.
  #[test]
  fn only_a_contended_tracking_ref_is_fetched_again() {
    let _guard = remote_hang_lock();
    let contended = "error: cannot lock ref 'refs/remotes/origin/main': is at 3516fd598055b8dc8cb082c9afb443ad04e8dd75 \
                     but expected 1be3017e7339a9a684c43ebafa397a0cd390fa62";
    let refused = "git@host: Permission denied (publickey).";
    let tip = "1".repeat(40);
    for (stderr, failures, succeeds, fetches) in
      [(contended, 1, true, 2), (contended, 9, false, 3), (refused, 9, false, 1)]
    {
      let dir = tempfile::tempdir().expect("a temporary directory");
      let root = dir.path();
      let script = format!(
        r#"[ "$2" = '{root}' ] || exec /usr/bin/git "$@"
case "$3" in
  config) echo origin-url ;;
  ls-remote) printf '{tip}\trefs/heads/main\n' ;;
  rev-parse) exit 1 ;;
  fetch)
    echo >> '{root}/fetches'
    [ "$(wc -l < '{root}/fetches')" -gt {failures} ] && exit 0
    cat '{root}/stderr' >&2
    exit 1 ;;
esac
"#,
        root = root.display(),
      );
      std::fs::write(root.join("stderr"), stderr).expect("write the fetch's stderr");
      // The script goes in with `-c`: a parallel test's git call may still run it after this directory is gone.
      charliebot_core::git::set_git_program_override("/bin/sh", &["-c", &script, "git"]);
      let fetched = normalize::fetch_branch(
        root,
        "main",
        std::time::Duration::from_secs(10),
        std::time::Duration::ZERO,
      );
      charliebot_core::git::clear_git_program_override();
      match fetched {
        Ok(found) => assert!(succeeds && found.as_deref() == Some(tip.as_str()), "{found:?}"),
        Err(error) => assert!(!succeeds && error.to_string().contains(stderr), "{error}"),
      }
      let log = std::fs::read_to_string(root.join("fetches")).expect("the fetch log");
      assert_eq!(log.lines().count(), fetches, "{stderr}");
    }
  }

  /// A remote that never answers fails the check's remote call at its limit, naming the call and
  /// the bound, and the killed call leaves no process behind.
  #[test]
  #[ignore = "integration"]
  fn a_silent_remote_fails_the_check_at_its_limit() {
    let _guard = remote_hang_lock();
    let remote = HangingRemote::new();
    for verb in ["ls-remote", "fetch"] {
      remote.hang(verb);
      let error =
        normalize::fetch_branch(&remote.repo, "main", HUNG_REMOTE_LIMIT, std::time::Duration::ZERO)
          .expect_err("a silent remote fails the check");
      let SourceCheckError::Failed(message) = &error else {
        panic!("expected a failure, got {error}")
      };
      assert!(message.contains(verb), "{message}");
      assert!(message.contains("0.3s"), "{message}");
      remote.assert_hung_process_gone();
    }
  }

  #[test]
  #[ignore = "integration"]
  fn a_lazy_object_read_has_the_remote_limit() {
    let _guard = remote_hang_lock();
    let remote = HangingRemote::new();
    remote.hang("cat-file");
    let _limit = crate::git::override_git_remote_attempt_timeouts(&[HUNG_REMOTE_LIMIT]);
    let result =
      check_source_files("## Source Files\n- src/code.rs\n", Some((&remote.repo, "main")), &[]);
    let Err(SourceCheckError::Failed(message)) = result else {
      panic!("expected a timeout, got {result:?}")
    };
    assert!(message.contains("cat-file") && message.contains("0.3s"), "{message}");
    remote.assert_hung_process_gone();
  }

  /// On a single-threaded runtime another async task keeps making progress while the route's
  /// source check waits on a silent remote: the check runs off the async workers.
  #[test]
  #[ignore = "integration"]
  fn the_source_check_of_a_delegate_leaves_the_async_worker_free() {
    let _guard = remote_hang_lock();
    let remote = HangingRemote::new();
    remote.hang("ls-remote");
    let _limit = crate::git::override_git_remote_attempt_timeouts(&[HUNG_REMOTE_LIMIT]);
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .expect("a current-thread runtime");
    runtime.block_on(async {
      let check = check_off_runtime(
        "## Source Files\n- src/code.rs\n".to_string(),
        Some((remote.repo.clone(), "main".to_string())),
        vec![],
        vec![],
        false,
      );
      let mut check = std::pin::pin!(check);
      let mut ticks = 0usize;
      let result = loop {
        tokio::select! {
          result = check.as_mut() => break result,
          _ = tokio::task::yield_now() => ticks += 1,
        }
      };
      assert!(ticks > 0, "no async task made progress during the check's wait");
      let Err(SourceCheckError::Failed(message)) = result else {
        panic!("expected a failed source check, got {result:?}")
      };
      assert!(message.contains("timed out"), "{message}");
    });
    remote.assert_hung_process_gone();
  }
}
