//! What the source checks and the path normalization share: a check's failure, the `git` call, and the test that a
//! path lies in a local copy of the task's repository.

use std::fmt::{Display, Formatter};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use charliebot_core::git::{
  GIT_DIR_NAME, GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF, common_dir_args, remote_url_key,
};
use charliebot_core::ssh::SSH_SCHEME;
use url::Url;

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

pub(super) struct Repository {
  root: PathBuf,
  common_dir: PathBuf,
  origin: Option<String>,
}

/// The environment every `git` call of the check that reads the repository or its remote carries.
const GIT_ENV: [(&str, &str); 2] =
  [("LC_ALL", "C"), (GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF)];

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<Output, SourceCheckError> {
  charliebot_core::git::output(dir, args, &GIT_ENV)
    .map_err(|error| SourceCheckError::Failed(format!("run git in {}: {error}", dir.display())))
}

/// Partial clones can fetch missing objects while reading trees, blobs or a sparse index.
pub(super) fn git_objects(dir: &Path, args: &[&str]) -> Result<Output, SourceCheckError> {
  git_remote(dir, args, crate::git::subprocess_git_remote_attempt_timeout())
}

/// `git` for a call that reaches the remote, bounded by `limit`: at the limit the call's process
/// group is killed, so a remote that never answers cannot hold the check. A timeout fails the
/// check with the call and the limit named; it is never a refusal of the entry.
pub(super) fn git_remote(
  dir: &Path,
  args: &[&str],
  limit: Duration,
) -> Result<Output, SourceCheckError> {
  match charliebot_core::git::output_bounded(dir, args, &GIT_ENV, limit) {
    Ok(Some(output)) => Ok(output),
    Ok(None) => Err(SourceCheckError::Failed(format!(
      "git {} timed out after {:.1}s",
      args.join(" "),
      limit.as_secs_f64()
    ))),
    Err(error) => Err(SourceCheckError::Failed(format!("run git in {}: {error}", dir.display()))),
  }
}

pub(super) fn output_text(output: &[u8]) -> Result<&str, SourceCheckError> {
  std::str::from_utf8(output)
    .map(|text| text.trim_end_matches('\n'))
    .map_err(|error| SourceCheckError::Failed(format!("decode git output: {error}")))
}

fn repository(dir: &Path) -> Result<Option<Repository>, SourceCheckError> {
  let root = git(dir, &charliebot_core::git::top_level_args())?;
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
  let common = git(&root, &common_dir_args())?;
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

pub(super) fn local_source(
  resolved: &Path,
  repo: &Path,
  target: &mut Option<Repository>,
) -> Result<Option<(PathBuf, PathBuf)>, SourceCheckError> {
  let directory =
    if resolved.is_dir() { resolved } else { resolved.parent().expect("absolute file path") };
  if let Some(source) = repository(directory)? {
    let target = match target.as_ref() {
      Some(target) => target,
      None => target.insert(repository(repo)?.ok_or_else(|| {
        SourceCheckError::Failed(format!("the repository {} is not a git worktree", repo.display()))
      })?),
    };
    if source.common_dir == target.common_dir
      || source.origin.is_some() && source.origin == target.origin
    {
      let relative = resolved.strip_prefix(&source.root).expect("git worktree contains source");
      let relative = if relative.as_os_str().is_empty() { Path::new(".") } else { relative };
      return Ok(Some((relative.to_owned(), source.root)));
    }
  }
  Ok(None)
}
