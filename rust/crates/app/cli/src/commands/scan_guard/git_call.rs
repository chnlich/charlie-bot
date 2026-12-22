//! One `git` invocation's working directory, explicit repository paths, lock option, and subcommand. The rules that
//! read git calls share it.

use charliebot_core::git::GIT_PROGRAM;

use super::command::base_name;
use super::tmp_env;

/// The global options of `git` that take the next word as a value and do not name a location.
const VALUE_OPTIONS: &[&str] = &["-c", "--config-env", "--namespace", "--super-prefix"];

/// The global options of `git` that take the next word as the repository's location.
const LOCATION_OPTIONS: &[&str] = &["-C", "--git-dir", "--work-tree"];

/// The `--no-optional-locks` flag: a read-only git command given it takes no optional index lock.
const NO_OPTIONAL_LOCKS: &str = "--no-optional-locks";

/// One `git` invocation: its working directory after `-C`, explicit repository paths, whether it takes no optional
/// locks, and its subcommand with the words after it.
pub(super) struct GitCall {
  pub dir: String,
  pub git_dir: Option<String>,
  pub work_tree: Option<String>,
  pub no_optional_locks: bool,
  pub subcommand: String,
  pub args: Vec<String>,
}

/// The git call that `argv` makes when it runs in `dir`, or `None` when `argv` is not a git subcommand.
pub(super) fn git_call(argv: &[String], dir: &str) -> Option<GitCall> {
  if base_name(argv.first()?) != GIT_PROGRAM {
    return None;
  }
  let mut dir = dir.to_string();
  let mut git_dir = None;
  let mut work_tree = None;
  let mut no_optional_locks = false;
  let mut index = 1;
  while let Some(word) = argv.get(index) {
    if LOCATION_OPTIONS.contains(&word.as_str()) {
      let value = argv.get(index + 1)?;
      match word.as_str() {
        "-C" => dir = tmp_env::cd_target(Some(value), &dir),
        "--git-dir" => git_dir = Some(value.clone()),
        "--work-tree" => work_tree = Some(value.clone()),
        _ => unreachable!(),
      }
      index += 2;
    } else if let Some((option, value)) = LOCATION_OPTIONS
      .iter()
      .find_map(|option| word.strip_prefix(&format!("{option}=")).map(|value| (*option, value)))
    {
      match option {
        "-C" => dir = tmp_env::cd_target(Some(value), &dir),
        "--git-dir" => git_dir = Some(value.to_string()),
        "--work-tree" => work_tree = Some(value.to_string()),
        _ => unreachable!(),
      }
      index += 1;
    } else if VALUE_OPTIONS.contains(&word.as_str()) {
      index += 2;
    } else if word.starts_with('-') {
      no_optional_locks |= word == NO_OPTIONAL_LOCKS;
      index += 1;
    } else {
      break;
    }
  }
  let subcommand = argv.get(index)?;
  Some(GitCall {
    dir,
    git_dir,
    work_tree,
    no_optional_locks,
    subcommand: subcommand.clone(),
    args: argv[index + 1..].to_vec(),
  })
}
