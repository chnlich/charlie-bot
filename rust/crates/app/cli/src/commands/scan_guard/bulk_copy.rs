//! The bulk-copy rule: refuses a recursive `cp`, an `rsync` or a `tar` that creates an archive when a source is the
//! session store, a parent of it, or a whole session folder. Such a copy takes tens of GB of run logs. Named files and
//! subdirectories of a session pass, as do `rsync --max-size`, a dry run, a copy that only makes links, and a copy over
//! ssh. What the rule cannot decide passes.

use std::cmp::Ordering;

use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::home::{DEFAULT_HOME_DIR_NAME, charliebot_home_dir};
use charliebot_core::paths;

use super::command::base_name;
use super::started::{self, Homes, absolute};
use super::wildcard::wildcard_matches;

#[cfg(test)]
mod tests;

/// The options of `cp` that take the next word as their value.
const CP_VALUE_OPTIONS: &[&str] = &["-S", "--suffix", "-t", "--target-directory"];

/// The options of `rsync` that take the next word as their value.
const RSYNC_VALUE_OPTIONS: &[&str] = &[
  "-e",
  "-f",
  "-B",
  "-T",
  "-M",
  "--rsh",
  "--filter",
  "--exclude",
  "--include",
  "--exclude-from",
  "--include-from",
  "--temp-dir",
  "--link-dest",
  "--copy-dest",
  "--compare-dest",
  "--chmod",
  "--chown",
  "--log-file",
  "--backup-dir",
  "--suffix",
  "--bwlimit",
  "--timeout",
  "--min-size",
  "--block-size",
  "--rsync-path",
  "--partial-dir",
];

/// The short options of `tar` that take a value, and the long ones written without `=`.
const TAR_VALUE_LETTERS: &str = "fCbTXIgHKLNV";
const TAR_VALUE_OPTIONS: &[&str] = &[
  "--file",
  "--directory",
  "--exclude",
  "--exclude-from",
  "--files-from",
  "--use-compress-program",
  "--transform",
];

/// The refusal for a Bash command that copies session data without a bound, or `None` when it runs.
pub(super) fn refusal(command: &str, cwd: &str) -> Option<String> {
  if !["cp", "rsync", "tar"].iter().any(|word| command.contains(word)) {
    return None;
  }
  let homes = Homes {
    user: paths::expanduser("~"),
    profile: charliebot_home_dir().ok()?.to_string_lossy().into_owned(),
  };
  refusal_in(command, cwd, &homes)
}

fn refusal_in(command: &str, cwd: &str, homes: &Homes) -> Option<String> {
  let default = format!("{}/{DEFAULT_HOME_DIR_NAME}", homes.user);
  let stores = [&homes.profile, &default].map(|home| format!("{home}/{SESSIONS_DIR_NAME}"));
  started::find_map(command, cwd, homes, |run| {
    let (first, args) = run.argv.split_first()?;
    let name = base_name(first);
    let sources = match name {
      "cp" => cp_sources(args),
      "rsync" => rsync_sources(args),
      "tar" => tar_sources(args),
      _ => return None,
    };
    sources.iter().find_map(|(word, base)| {
      let dir = match base {
        Some(base) => Some(absolute(base, run.dir, &homes.user)?),
        None => run.dir.map(str::to_string),
      };
      let path = absolute(word, dir.as_deref(), &homes.user)?;
      let what = stores.iter().find_map(|store| reaches(&path, store))?;
      Some(refusal_text(name, &path, what))
    })
  })
}

/// A source word, and the directory that `tar -C` puts it under.
type Source = (String, Option<String>);

/// Whether `arg` is a cluster of short options that holds one of `letters`.
fn has_letter(arg: &str, letters: &str) -> bool {
  arg.starts_with('-') && !arg.starts_with("--") && arg.chars().skip(1).any(|c| letters.contains(c))
}

/// The operands of `args` and the options, with each option's separate value left out.
fn split_operands<'a>(args: &'a [String], value_options: &[&str]) -> (Vec<&'a str>, Vec<&'a str>) {
  let mut operands = Vec::new();
  let mut options = Vec::new();
  let mut words = args.iter();
  while let Some(word) = words.next() {
    if word == "--" {
      operands.extend(words.by_ref().map(String::as_str));
    } else if word.starts_with('-') && word != "-" {
      options.push(word.as_str());
      if value_options.contains(&word.as_str()) {
        words.next();
      }
    } else {
      operands.push(word.as_str());
    }
  }
  (operands, options)
}

fn cp_sources(args: &[String]) -> Vec<Source> {
  let (mut operands, options) = split_operands(args, CP_VALUE_OPTIONS);
  let recursive =
    options.iter().any(|arg| matches!(*arg, "--recursive" | "--archive") || has_letter(arg, "rRa"));
  let links_only =
    options.iter().any(|arg| matches!(*arg, "--link" | "--symbolic-link") || has_letter(arg, "ls"));
  if !recursive || links_only {
    return Vec::new();
  }
  let has_target_option =
    options.iter().any(|arg| arg.starts_with("--target-directory") || has_letter(arg, "t"));
  if !has_target_option {
    operands.pop();
  }
  operands.into_iter().map(|word| (word.to_string(), None)).collect()
}

fn rsync_sources(args: &[String]) -> Vec<Source> {
  let (mut operands, options) = split_operands(args, RSYNC_VALUE_OPTIONS);
  let recursive =
    options.iter().any(|arg| matches!(*arg, "--recursive" | "--archive") || has_letter(arg, "ra"));
  let bounded = options.iter().any(|arg| {
    arg.starts_with("--max-size")
      || arg.starts_with("--files-from")
      || matches!(*arg, "--dry-run" | "--list-only")
      || has_letter(arg, "n")
  });
  // `host:path` and `rsync://` name a place across ssh or a daemon.
  let remote =
    operands.iter().any(|word| word.split('/').next().is_some_and(|part| part.contains(':')));
  if !recursive || bounded || remote || operands.len() < 2 {
    return Vec::new();
  }
  operands.pop();
  operands.into_iter().map(|word| (word.to_string(), None)).collect()
}

/// The members of a `tar` that creates an archive. The first word may be a cluster of letters without a dash.
fn tar_sources(args: &[String]) -> Vec<Source> {
  let mut creates = false;
  let mut base: Option<String> = None;
  let mut members = Vec::new();
  let mut words = args.iter().enumerate();
  while let Some((index, word)) = words.next() {
    let bare_cluster = index == 0 && !word.starts_with('-');
    if let Some(long) = word.strip_prefix("--") {
      creates |= long == "create";
      if let Some(value) = long.strip_prefix("directory=") {
        base = Some(value.to_string());
      } else if TAR_VALUE_OPTIONS.contains(&word.as_str()) {
        let value = words.next();
        if long == "directory" {
          base = value.map(|(_, value)| value.clone());
        }
      }
    } else if bare_cluster || (word.starts_with('-') && word.len() > 1) {
      let letters = word.trim_start_matches('-');
      for (at, letter) in letters.char_indices() {
        creates |= letter == 'c';
        if !TAR_VALUE_LETTERS.contains(letter) {
          continue;
        }
        let attached = &letters[at + 1..];
        let value = if bare_cluster || attached.is_empty() {
          words.next().map(|(_, value)| value.clone())
        } else {
          Some(attached.to_string())
        };
        if letter == 'C' {
          base = value;
        }
        // With a dash, the rest of the cluster is this option's value.
        if !bare_cluster {
          break;
        }
      }
    } else {
      members.push((word.clone(), base.clone()));
    }
  }
  if creates { members } else { Vec::new() }
}

/// What the absolute `path` holds of the session store at `store`: the store, a parent of it, or a whole session folder.
/// A trailing `*` below a session folder takes the folder.
fn reaches(path: &str, store: &str) -> Option<&'static str> {
  let split = |text: &str| -> Vec<String> {
    text.split('/').filter(|part| !part.is_empty()).map(str::to_string).collect()
  };
  let mut parts = split(path);
  let store = split(store);
  while parts.len() > store.len() + 1
    && matches!(parts.last().map(String::as_str), Some("*" | "**"))
  {
    parts.pop();
  }
  // A wildcard takes a dot name only when it starts with a dot itself.
  let matches = parts.iter().zip(&store).all(|(part, stored)| {
    part == stored
      || (part.contains(['*', '?', '['])
        && (part.starts_with('.') || !stored.starts_with('.'))
        && wildcard_matches(part, stored))
  });
  if !matches || parts.len() > store.len() + 1 {
    return None;
  }
  Some(match parts.len().cmp(&store.len()) {
    Ordering::Less => "a parent of the session store",
    Ordering::Equal => "the session store",
    Ordering::Greater => "a whole session folder",
  })
}

fn refusal_text(tool: &str, path: &str, what: &str) -> String {
  format!(
    "This command copies {path}, {what}, with `{tool}` and no size limit. Session folders hold GBs of run logs, and \
     such a copy has filled this host's disk. Name the files or subdirectories you need, such as `<session>/artifacts` \
     or one run's report, or use `rsync --max-size=<size>`."
  )
}
