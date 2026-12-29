//! The cron prompt gate of the release switch. The cron loader reads each task's `prompt_file` when it loads the file.
//! A relative pointer resolves in the served tree (`RepoRoot::served_path`): a release that holds the directory the file
//! lies under serves it, and the runtime clone serves it otherwise, as a release an older release script installed
//! does. A file whose prompt the target commit lacks therefore fails to load once the switch moves the clone (LESSONS
//! 2026-07-29 and 2026-09-03). The preflight runs this gate before the old server stops.
//!
//! `cron-prompts CRON_DIR CLONE COMMIT` prints one line per missing file, as `<task file>: prompt_file <path> is not in
//! <commit>`, and exits 1 when it prints any. A pointer outside CLONE is read from disk by the loader, not from a
//! commit, so it is not checked. A CRON_DIR that does not exist holds no task.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};
use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use charliebot_cli_common::exit::CliExit;
use charliebot_core::git::{GIT_PROGRAM, object_exists_args};
use charliebot_core::paths;
use regex::Regex;

use super::common::{exact, failed};

/// `cron-prompts CRON_DIR CLONE COMMIT`: the gate. See the module comment for its output and exit code.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let [dir, clone, commit] = exact::<3>(args)?;
  let missing =
    missing_prompt_files(Path::new(&dir), Path::new(&clone), &commit).map_err(failed)?;
  if missing.is_empty() {
    return Ok(());
  }
  for line in &missing {
    println!("{line}");
  }
  exit(1);
}

/// The missing prompt files, one message each, for every `*.yaml` task file in `dir` in name order.
fn missing_prompt_files(dir: &Path, clone: &Path, commit: &str) -> Result<Vec<String>> {
  if !dir.is_dir() {
    return Ok(Vec::new());
  }
  let mut files: Vec<PathBuf> = Vec::new();
  for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
    let path = entry?.path();
    if path.extension().is_some_and(|extension| extension == "yaml") && path.is_file() {
      files.push(path);
    }
  }
  files.sort();
  let mut missing = Vec::new();
  for file in files {
    let text = fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let name = file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    for pointer in prompt_file_pointers(&text) {
      let Some(path) = repo_path_of_pointer(&pointer, clone)? else { continue };
      if !commit_has_path(clone, commit, &path)? {
        missing.push(format!("{name}: prompt_file {path} is not in {commit}"));
      }
    }
  }
  Ok(missing)
}

/// Whether `commit` holds `path`, as git spells it, in the clone.
fn commit_has_path(clone: &Path, commit: &str, path: &str) -> Result<bool> {
  let status = Command::new(GIT_PROGRAM)
    .arg("-C")
    .arg(clone)
    .args(object_exists_args(&format!("{commit}:{path}")))
    .stderr(Stdio::null())
    .status()
    .context("run git cat-file")?;
  Ok(status.success())
}

/// The value of each `prompt_file:` key in `text`, the task's own and a step's (a `- ` item or an indented key), with
/// quotes removed and a trailing comment cut. A key with no value is skipped.
fn prompt_file_pointers(text: &str) -> Vec<String> {
  static KEY: OnceLock<Regex> = OnceLock::new();
  static COMMENT: OnceLock<Regex> = OnceLock::new();
  let key = KEY.get_or_init(|| {
    Regex::new(r"^[[:space:]]*(?:-[[:space:]]+)?prompt_file:[[:space:]]*(.*)$")
      .expect("the key pattern")
  });
  let comment = COMMENT.get_or_init(|| Regex::new(r"[[:space:]]+#.*$").expect("comment"));
  text
    .lines()
    .filter_map(|line| {
      let value = key.captures(line)?.get(1)?.as_str();
      let unquoted: String =
        value.chars().filter(|character| *character != '\'' && *character != '"').collect();
      let value = comment.replace(&unquoted, "");
      let value = value.trim_end_matches(|character: char| character.is_ascii_whitespace());
      (!value.is_empty()).then(|| value.to_string())
    })
    .collect()
}

/// The path inside `clone` that `pointer` names, as git spells it. A `~/` pointer expands to `HOME`, as the loader
/// expands it. `None` when the pointer resolves outside `clone`.
fn repo_path_of_pointer(pointer: &str, clone: &Path) -> Result<Option<String>> {
  let mut pointer = pointer.to_string();
  if let Some(rest) = pointer.strip_prefix("~/") {
    let home = paths::process_home().context("HOME is unset")?;
    pointer = format!("{}/{rest}", home.to_string_lossy());
  }
  if pointer.starts_with('/') {
    let prefix = format!("{}/", clone.to_string_lossy());
    match pointer.strip_prefix(&prefix) {
      Some(rest) => pointer = rest.to_string(),
      None => return Ok(None),
    }
  }
  Ok(Some(pointer.strip_prefix("./").unwrap_or(&pointer).to_string()))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_prompt_pointer_is_read_from_the_task_and_each_step_without_quotes_or_comments() {
    let text = concat!(
      "name: x\nprompt_file: 'prompts/cron/a.md'  # the task's own\nsteps:\n  - name: s\n",
      "    prompt_file: \"prompts/cron/b.md\"\n    nothing: here\n  - prompt_file:   \n",
    );
    assert_eq!(
      prompt_file_pointers(text),
      vec!["prompts/cron/a.md".to_string(), "prompts/cron/b.md".to_string()]
    );
  }

  #[test]
  fn a_pointer_resolves_into_the_clone_or_is_outside_it() {
    let clone = Path::new("/srv/clone");
    assert_eq!(
      repo_path_of_pointer("/srv/clone/prompts/a.md", clone).unwrap(),
      Some("prompts/a.md".to_string())
    );
    assert_eq!(
      repo_path_of_pointer("./prompts/a.md", clone).unwrap(),
      Some("prompts/a.md".to_string())
    );
    assert_eq!(repo_path_of_pointer("/elsewhere/a.md", clone).unwrap(), None);
  }
}
