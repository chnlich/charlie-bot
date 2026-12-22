//! The source checks a delegation's task spec passes, shared by the CLI's `delegate` and the server's delegate route.
//!
//! A repository task names no local copy of its own repository as a source: the copy's writes would land outside the
//! task's branch. A repo-less implement names no path in a checkout under the workspace dirs: its work would land in a
//! repository, and its review run has none to land on. Each check reads the spec's `## Source Files` section or its
//! whole text, and each refusal names the form the spec should take.

use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use charliebot_core::git::{GIT_DIR_NAME, remote_url_key};
use charliebot_core::paths;
use charliebot_core::ssh::SSH_SCHEME;
use url::Url;

use crate::task_spec_headings::{is_heading, is_next_heading};

/// A check's failure. A refusal names the spec's fault; a failure means a path or repository the check reads cannot be
/// read, so the check cannot decide.
#[derive(Debug, PartialEq, Eq)]
pub enum SourceCheckError {
  Refused(String),
  Failed(String),
}

impl Display for SourceCheckError {
  fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Refused(message) | Self::Failed(message) => f.write_str(message),
    }
  }
}

struct Repository {
  root: PathBuf,
  common_dir: PathBuf,
  origin: Option<String>,
}

fn git(dir: &Path, args: &[&str]) -> Result<Output, SourceCheckError> {
  charliebot_core::git::output(dir, args, &[("LC_ALL", "C")])
    .map_err(|error| SourceCheckError::Failed(format!("run git in {}: {error}", dir.display())))
}

fn output_text(output: &[u8]) -> Result<&str, SourceCheckError> {
  std::str::from_utf8(output)
    .map(|text| text.trim_end_matches('\n'))
    .map_err(|error| SourceCheckError::Failed(format!("decode git output: {error}")))
}

fn repository(dir: &Path) -> Result<Option<Repository>, SourceCheckError> {
  let root = git(dir, &["rev-parse", "--show-toplevel"])?;
  if !root.status.success() {
    let error = output_text(&root.stderr)?;
    if error.starts_with("fatal: not a git repository") {
      return Ok(None);
    }
    return Err(SourceCheckError::Failed(format!(
      "find git worktree for {}: {error}",
      dir.display()
    )));
  }
  let root = PathBuf::from(output_text(&root.stdout)?).canonicalize().map_err(|error| {
    SourceCheckError::Failed(format!("resolve git worktree for {}: {error}", dir.display()))
  })?;
  let common = git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
  if !common.status.success() {
    return Err(SourceCheckError::Failed(format!(
      "find git common directory: {}",
      output_text(&common.stderr)?
    )));
  }
  let common_dir = PathBuf::from(output_text(&common.stdout)?)
    .canonicalize()
    .map_err(|error| SourceCheckError::Failed(format!("resolve git common directory: {error}")))?;
  let origin = git(&root, &["config", "--get", remote_url_key().as_str()])?;
  let origin = match origin.status.code() {
    Some(0) => Some(normalize_origin(output_text(&origin.stdout)?)),
    Some(1) => None,
    _ => {
      return Err(SourceCheckError::Failed(format!(
        "read git origin: {}",
        output_text(&origin.stderr)?
      )));
    }
  };
  Ok(Some(Repository { root, common_dir, origin }))
}

fn normalize_origin(origin: &str) -> String {
  let remote = if let Ok(url) = Url::parse(origin) {
    if matches!(url.scheme(), SSH_SCHEME | "https" | "http") && url.host_str().is_some() {
      let host = url.host_str().expect("host checked above").to_ascii_lowercase();
      let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
      format!("{host}{port}/{}", url.path().trim_start_matches('/'))
    } else {
      origin.to_string()
    }
  } else if let Some((host, path)) = origin.split_once(':') {
    let host = host.rsplit('@').next().expect("split always yields one part").to_ascii_lowercase();
    format!("{host}/{}", path.trim_start_matches('/'))
  } else {
    origin.to_string()
  };
  let remote = remote.trim_end_matches('/');
  remote.strip_suffix(GIT_DIR_NAME).unwrap_or(remote).to_string()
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
  repo: Option<&Path>,
  allowed: &[&Path],
) -> Result<(), SourceCheckError> {
  let lines: Vec<_> = spec.lines().collect();
  let Some(start) = lines.iter().position(|line| is_heading(line, "Source Files")) else {
    return Ok(());
  };
  let mut target = None;
  let source_entries = lines.iter().skip(start + 1).take_while(|line| !is_next_heading(line));
  for line in source_entries {
    let Some(path) = line.trim().strip_prefix("- /") else { continue };
    let path = PathBuf::from(format!("/{}", path.trim()));
    let resolved = path
      .canonicalize()
      .map_err(|error| SourceCheckError::Failed(format!("resolve {}: {error}", path.display())))?;
    if let Some(repo) = repo {
      let directory = if resolved.is_dir() {
        resolved.as_path()
      } else {
        resolved.parent().expect("absolute file path")
      };
      if let Some(source) = repository(directory)? {
        let target = match &target {
          Some(target) => target,
          None => target.insert(repository(repo)?.ok_or_else(|| {
            SourceCheckError::Failed(format!(
              "the repository {} is not a git worktree",
              repo.display()
            ))
          })?),
        };
        if source.common_dir == target.common_dir
          || source.origin.is_some() && source.origin == target.origin
        {
          let relative = resolved.strip_prefix(&source.root).expect("git worktree contains source");
          let relative = if relative.as_os_str().is_empty() { Path::new(".") } else { relative };
          return Err(SourceCheckError::Refused(format!(
            "task spec source {} is in repository copy {}; name {} in the task body relative to the worktree",
            path.display(),
            source.root.display(),
            relative.display()
          )));
        }
      }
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
  let listed = git(root, &["ls-files", "-z"])?;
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
}
