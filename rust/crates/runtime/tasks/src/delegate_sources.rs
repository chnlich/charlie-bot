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
    return Err(SourceCheckError::Failed(format!("find git worktree for {}: {error}", dir.display())));
  }
  let root = PathBuf::from(output_text(&root.stdout)?)
    .canonicalize()
    .map_err(|error| SourceCheckError::Failed(format!("resolve git worktree for {}: {error}", dir.display())))?;
  let common = git(&root, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
  if !common.status.success() {
    return Err(SourceCheckError::Failed(format!("find git common directory: {}", output_text(&common.stderr)?)));
  }
  let common_dir = PathBuf::from(output_text(&common.stdout)?)
    .canonicalize()
    .map_err(|error| SourceCheckError::Failed(format!("resolve git common directory: {error}")))?;
  let origin = git(&root, &["config", "--get", remote_url_key().as_str()])?;
  let origin = match origin.status.code() {
    Some(0) => Some(normalize_origin(output_text(&origin.stdout)?)),
    Some(1) => None,
    _ => return Err(SourceCheckError::Failed(format!("read git origin: {}", output_text(&origin.stderr)?))),
  };
  Ok(Some(Repository { root, common_dir, origin }))
}

fn normalize_origin(origin: &str) -> String {
  let remote = if let Ok(url) = Url::parse(origin) {
    if matches!(url.scheme(), "ssh" | "https" | "http") && url.host_str().is_some() {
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
  path.ancestors().find(|ancestor| ancestor.is_dir()).expect("an absolute path has the root as an existing ancestor")
}

/// Refuse a spec whose `## Source Files` names a file inside a local copy of `repo`: a copy with the same common Git
/// directory, or the same origin. A spec without that section names no source.
pub fn check_source_files(spec: &str, repo: &Path) -> Result<(), SourceCheckError> {
  let lines: Vec<_> = spec.lines().collect();
  let Some(start) = lines.iter().position(|line| is_heading(line, "Source Files")) else {
    return Ok(());
  };
  let mut target = None;
  let source_entries = lines.iter().skip(start + 1).take_while(|line| !is_next_heading(line));
  for line in source_entries {
    let Some(path) = line.trim().strip_prefix("- /") else { continue };
    let path = PathBuf::from(format!("/{}", path.trim()));
    let resolved =
      path.canonicalize().map_err(|error| SourceCheckError::Failed(format!("resolve {}: {error}", path.display())))?;
    let directory = if resolved.is_dir() { resolved.as_path() } else { resolved.parent().expect("absolute file path") };
    let Some(source) = repository(directory)? else { continue };
    let target =
      match &target {
        Some(target) => target,
        None => target.insert(repository(repo)?.ok_or_else(|| {
          SourceCheckError::Failed(format!("the repository {} is not a git worktree", repo.display()))
        })?),
      };
    if source.common_dir == target.common_dir || source.origin.is_some() && source.origin == target.origin {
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
  Ok(())
}

/// Refuse a repo-less implement spec that names a path in a git checkout under `workspace_dirs`. That work lands in a
/// repository, and without a repository its review run has none to land on. A checkout is a direct child of a workspace
/// dir that holds `.git`. The spec names a path as an absolute or `~/` form anywhere in its text, or as a repo-relative
/// `dir/file` token that exists in a checkout. Host files and session artifacts lie in no checkout.
pub fn check_repo_less_implement(spec: &str, workspace_dirs: &[String]) -> Result<(), SourceCheckError> {
  let workspaces: Vec<PathBuf> = workspace_dirs.iter().map(|dir| paths::realpath(Path::new(dir))).collect();
  let checkouts = checkouts(&workspaces)?;
  for token in named_path_tokens(spec) {
    if let Some((root, path)) = holding_checkout(token, &checkouts)? {
      return Err(SourceCheckError::Refused(format!(
        "task spec names {}, a path in repository {} under paths.workspace_dirs; work in a repository takes --repo {} \
         and --base-branch <branch>, and a repo-less implement names only host and session paths",
        path.display(),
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
    let read_error = |error: std::io::Error| SourceCheckError::Failed(format!("read {}: {error}", workspace.display()));
    for entry in fs::read_dir(workspace).map_err(read_error)? {
      let path = entry.map_err(read_error)?.path();
      if path.is_dir() && path.join(GIT_DIR_NAME).exists() {
        roots.push(path.canonicalize().map_err(read_error)?);
      }
    }
  }
  Ok(roots)
}

/// The checkout that holds the path a token names, with that path, or `None` when no checkout holds it.
fn holding_checkout(token: &str, checkouts: &[PathBuf]) -> Result<Option<(PathBuf, PathBuf)>, SourceCheckError> {
  if token.starts_with('/') || token.starts_with("~/") {
    let path = PathBuf::from(paths::expanduser(token));
    if !path.is_absolute() {
      return Err(SourceCheckError::Failed(format!("expand {token}: the home directory is unknown")));
    }
    let location = location_dir(&path)
      .canonicalize()
      .map_err(|error| SourceCheckError::Failed(format!("resolve {}: {error}", path.display())))?;
    return Ok(checkouts.iter().find(|root| location.starts_with(root)).map(|root| (root.clone(), path)));
  }
  Ok(checkouts.iter().find_map(|root| {
    let path = root.join(token);
    path.exists().then(|| (root.clone(), path))
  }))
}

/// The path-like tokens of the spec text: a `/`-bearing run that starts with `/`, `~/`, `.` or a name character.
/// Each `:` splits a token, so a `:line` suffix and a `<branch>:<path>` ref both yield their path. Trailing punctuation
/// is removed. Variables, globs, URLs and `..` are not paths here.
fn named_path_tokens(spec: &str) -> impl Iterator<Item = &str> {
  spec
    .split(|c: char| c.is_whitespace() || "`'\"()[]{}<>,;|=".contains(c))
    .flat_map(|token| token.split(':'))
    .map(|token| token.trim_end_matches(['.', '!', '?']))
    .filter(|token| token.contains('/') && !token.contains(['$', '*', '?', '@']) && !token.contains("//"))
    .filter(|token| !token.contains(".."))
    .filter(|token| {
      token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    })
}
