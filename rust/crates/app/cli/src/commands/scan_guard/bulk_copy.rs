//! The bulk-copy rule: refuses a recursive `cp`, a recursive `rsync` or a `tar` that creates an archive when a source is
//! the session store, a parent of it, or a whole session folder. Such a copy takes tens of GB of run logs. Named files and
//! subdirectories of a session pass, as do a dry run, a copy that only makes links, and a copy over ssh. An `rsync` also
//! passes when it names its files (`--files-from`, or includes that end with an exclude of everything else), and one
//! whole session folder passes with `--max-size`; that limit is per file, so it does not bound a copy of the store. What
//! the rule cannot decide passes.

use std::cmp::Ordering;

use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::home::{DEFAULT_HOME_DIR_NAME, charliebot_home_dir};
use charliebot_core::paths;

use super::command::base_name;
use super::started::{self, Homes, absolute};
use super::wildcard::wildcard_matches;

#[cfg(test)]
mod tests;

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
  "--max-size",
  "--files-from",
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
    let mut max_size = false;
    let sources = match name {
      "cp" => cp_sources(args),
      "rsync" => {
        max_size = args.iter().any(|arg| arg == "--max-size" || arg.starts_with("--max-size="));
        rsync_sources(args)
      }
      "tar" => tar_sources(args),
      _ => return None,
    };
    sources.iter().find_map(|(word, base)| {
      let dir = match base {
        Some(base) => Some(absolute(base, run.dir, &homes.user)?),
        None => run.dir.map(str::to_string),
      };
      let path = absolute(word, dir.as_deref(), &homes.user)?;
      let reach = stores.iter().find_map(|store| reaches(&path, store))?;
      if max_size && reach == Reach::Session {
        return None;
      }
      Some(refusal_text(name, &path, reach))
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

/// The sources of a recursive `cp`: every operand but the last, or every operand when `-t` names the target.
fn cp_sources(args: &[String]) -> Vec<Source> {
  let mut operands = Vec::new();
  let (mut recursive, mut links_only, mut has_target_option) = (false, false, false);
  let mut words = args.iter();
  while let Some(word) = words.next() {
    if word == "--" {
      operands.extend(words.by_ref().map(String::as_str));
    } else if let Some(long) = word.strip_prefix("--") {
      let (name, value) =
        long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value)));
      recursive |= matches!(name, "recursive" | "archive");
      links_only |= matches!(name, "link" | "symbolic-link");
      has_target_option |= name == "target-directory";
      if matches!(name, "target-directory" | "suffix") && value.is_none() {
        words.next();
      }
    } else if word.len() > 1 && word.starts_with('-') {
      for (at, letter) in word.char_indices().skip(1) {
        recursive |= matches!(letter, 'r' | 'R' | 'a');
        links_only |= matches!(letter, 'l' | 's');
        // `-t` and `-S` take the rest of the cluster, or else the next word, as their value.
        if matches!(letter, 't' | 'S') {
          has_target_option |= letter == 't';
          if at + 1 == word.len() {
            words.next();
          }
          break;
        }
      }
    } else {
      operands.push(word.as_str());
    }
  }
  if !recursive || links_only {
    return Vec::new();
  }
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
    arg.starts_with("--files-from")
      || matches!(*arg, "--dry-run" | "--list-only")
      || has_letter(arg, "n")
  });
  // `host:path` and `rsync://` name a place across ssh or a daemon.
  let remote =
    operands.iter().any(|word| word.split('/').next().is_some_and(|part| part.contains(':')));
  if !recursive || bounded || names_its_files(args) || remote || operands.len() < 2 {
    return Vec::new();
  }
  operands.pop();
  operands.into_iter().map(|word| (word.to_string(), None)).collect()
}

/// Whether the include and exclude rules of an `rsync` take only what they include: they include something short of
/// everything, and the last rule excludes everything else.
fn names_its_files(args: &[String]) -> bool {
  let everything = |pattern: &str| matches!(pattern, "*" | "**" | "***");
  let (mut includes, mut excludes_rest) = (false, false);
  let mut words = args.iter();
  while let Some(word) = words.next() {
    let (name, attached) =
      word.split_once('=').map_or((word.as_str(), None), |(name, value)| (name, Some(value)));
    if !matches!(name, "--include" | "--include-from" | "--exclude") {
      continue;
    }
    let Some(value) = attached.or_else(|| words.next().map(String::as_str)) else {
      break;
    };
    match name {
      "--include" if everything(value) => return false,
      "--exclude" => excludes_rest = everything(value),
      _ => (includes, excludes_rest) = (true, false),
    }
  }
  includes && excludes_rest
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

/// What of the session store a copy takes.
#[derive(Clone, Copy, PartialEq)]
enum Reach {
  Parent,
  Store,
  Session,
}

/// What the absolute `path` holds of the session store at `store`: the store, a parent of it, or a whole session folder.
/// A trailing `*` below a session folder takes the folder. In place of the folder, a wildcard that starts with a literal
/// part of a session id takes one session, and any other takes the store.
fn reaches(path: &str, store: &str) -> Option<Reach> {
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
    Ordering::Less => Reach::Parent,
    Ordering::Equal => Reach::Store,
    Ordering::Greater if parts[store.len()].starts_with(['*', '?', '[']) => Reach::Store,
    Ordering::Greater => Reach::Session,
  })
}

fn refusal_text(tool: &str, path: &str, reach: Reach) -> String {
  let (what, limit) = match reach {
    Reach::Parent => ("a parent of the session store", ""),
    Reach::Store => ("the session store", ""),
    Reach::Session => {
      ("a whole session folder", ", or use `rsync --max-size=<size>` for this one folder")
    }
  };
  format!(
    "This command copies {path}, {what}, with `{tool}`. Session folders hold GBs of run logs, and such a copy has \
     filled this host's disk. Name the files or subdirectories you need, such as `<session>/artifacts` or one run's \
     report, or list them with `rsync --files-from`{limit}."
  )
}
