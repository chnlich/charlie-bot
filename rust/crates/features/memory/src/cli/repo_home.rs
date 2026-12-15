//! The repository-home gate of `charliebot memory proposal commit`. A git repository under a workspace directory keeps
//! its own docs and skills, so an entry whose topic names that repository states why the repository cannot hold it.

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::git::GIT_DIR_NAME;

/// The workspace directories (`paths.workspace_dirs`), read by a verb only when it needs them.
pub type WorkspaceDirs<'a> = &'a dyn Fn() -> Result<Vec<PathBuf>, CliExit>;

/// The commit-message header that states why the owning repository cannot hold an entry.
const WHY_NOT_REPO_HEADER: &str = "Why-not-repo:";
/// Words that state no reason. A reason counts only the words that are not in this list.
const PLACEHOLDER_WORDS: &[&str] =
  &["-", "--", "n/a", "na", "none", "nothing", "no", "todo", "tbd"];
/// The fewest words a reason needs after its placeholder words are dropped.
const MIN_REASON_WORDS: usize = 3;

/// The git repository directly under a workspace directory whose name matches `topic` case-insensitively, or `None`.
/// A workspace directory that does not exist holds no repository.
pub(super) fn repository_for_topic(
  topic: &str,
  workspace_dirs: &[PathBuf],
) -> Result<Option<PathBuf>, CliExit> {
  let topic = topic.to_lowercase();
  for workspace in workspace_dirs.iter().filter(|dir| dir.is_dir()) {
    if let Some(repository) = repository_under(workspace, &topic)? {
      return Ok(Some(repository));
    }
  }
  Ok(None)
}

/// The git repository directly under `workspace` whose lowercase name is `topic`, or `None`.
fn repository_under(workspace: &Path, topic: &str) -> Result<Option<PathBuf>, CliExit> {
  let read_error =
    |error: std::io::Error| CliExit::error(format!("read {}: {error}", workspace.display()));
  for entry in fs::read_dir(workspace).map_err(read_error)? {
    let path = entry.map_err(read_error)?.path();
    let named = path.file_name().is_some_and(|name| name.to_string_lossy().to_lowercase() == topic);
    if named && path.join(GIT_DIR_NAME).exists() {
      return Ok(Some(path));
    }
  }
  Ok(None)
}

/// Whether the commit message has a `Why-not-repo:` line whose reason is substantive: at least `MIN_REASON_WORDS`
/// words that are not placeholders. The header matches case-insensitively.
pub(super) fn has_substantive_reason(message: &str) -> bool {
  message.lines().filter_map(|line| reason_of(line.trim())).any(|reason| {
    reason.split_whitespace().filter(|word| !is_placeholder(word)).count() >= MIN_REASON_WORDS
  })
}

/// The text after a `Why-not-repo:` header, or `None` when the line does not start with that header.
fn reason_of(line: &str) -> Option<&str> {
  let header = line.get(..WHY_NOT_REPO_HEADER.len())?;
  header.eq_ignore_ascii_case(WHY_NOT_REPO_HEADER).then(|| &line[WHY_NOT_REPO_HEADER.len()..])
}

fn is_placeholder(word: &str) -> bool {
  PLACEHOLDER_WORDS.iter().any(|placeholder| word.eq_ignore_ascii_case(placeholder))
}
