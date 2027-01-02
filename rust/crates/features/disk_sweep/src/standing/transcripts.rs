//! The `transcripts` class (class 6): the agent transcripts of four CLIs, each under its own layout. A Devin CLI
//! directory holds its conversations in one database, which `devin` reads and deletes from. A transcript of the other
//! three is a unit of paths: a Claude `<session>.jsonl` with its `<session>/` sidecar directory, a charlie-code `<id>.json` with its
//! `<id>.d/` directory, or one codex rollout file. A unit is selected or kept whole, so a sidecar never outlives its
//! transcript.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use charliebot_core::config::sessions_dir_in;
use charliebot_core::home::{
  CHARLIE_CODE_HOME_DIR_NAME, CLAUDE_CONFIG_DIR_NAME, CODEX_HOME_DIR_NAME,
};
use charliebot_core::paths;
use walkdir::WalkDir;

use super::age::{self, Scan, TreeScan};
use super::closed::ClosedSessions;
use super::devin;
use super::guard_records::GuardRecords;
use super::kept::{Guard, Kept};
use super::roots::expanded;
use super::types::{Candidate, ClassScan, Inputs, Judge};
use super::{guards, keys, references, resume_guard};
use crate::config::{ClassConfig, ClassName};
use charliebot_core::deadline::Deadline;

/// The three file layouts a transcript root may hold, told apart by the root's own path. A Devin root is not one of
/// them: `devin::is_root` tells it first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
  /// `<root>/<encoded working directory>/<session>.jsonl`, with `<session>/` beside it.
  Claude,
  /// `<root>/<id>.json`, with `<root>/<id>.d/` beside it.
  CharlieCode,
  /// `<root>/YYYY/MM/DD/rollout-<time>-<id>.jsonl`, at any depth.
  Codex,
}

impl Layout {
  /// The layout `root` holds. A Claude root sits under a Claude config directory: `.claude`, or an account directory
  /// such as `.claude-work` that the `~/.claude*` pattern reaches. A charlie-code or codex root is the `sessions`
  /// directory of its own home directory: charlie-code's `.charlie-code`, codex's `.codex` or one of `codex_homes`.
  /// Any other root has no known layout, so a run that names it fails.
  fn of(root: &Path, codex_homes: &[PathBuf]) -> Result<Self> {
    let names: Vec<&str> =
      root.components().filter_map(|component| component.as_os_str().to_str()).collect();
    if names.iter().any(|name| name.starts_with(CLAUDE_CONFIG_DIR_NAME)) {
      return Ok(Self::Claude);
    }
    if let Some(parent) = root.parent().filter(|parent| sessions_dir_in(parent).as_path() == root) {
      let home = parent.file_name().and_then(|name| name.to_str());
      if home == Some(CHARLIE_CODE_HOME_DIR_NAME) {
        return Ok(Self::CharlieCode);
      }
      if home == Some(CODEX_HOME_DIR_NAME) || codex_homes.iter().any(|dir| dir == parent) {
        return Ok(Self::Codex);
      }
    }
    bail!(
      "transcript root {} has no known layout: expected a Claude projects directory, a charlie-code sessions \
       directory, a codex sessions directory or a Devin CLI directory",
      root.display()
    )
  }
}

/// The candidates of the transcript roots of `class`. The `transcripts` class selects each unit that passes the age,
/// socket or named-pipe, resume, and reference guards. The `closed_transcripts` class selects only the units whose
/// resume ids are all named by sessions that closed their task, and judges them by the reference guard alone: a unit a
/// session still resumes is not its candidate. A unit a record keeps is reported in `kept`, each member with the record
/// that names it.
/// The deadline is checked before each unit, so a run that stops returns the units it has, with `expired` set.
pub(super) fn select(
  class: ClassName,
  settings: &ClassConfig,
  protected: &[PathBuf],
  inputs: &Inputs,
  deadline: &Deadline,
  records: &GuardRecords,
) -> Result<ClassScan> {
  let closed_only = class == ClassName::ClosedTranscripts;
  let judge = Judge {
    now: inputs.now,
    hours: keys::idle_hours(class, settings)?,
    class,
    resume: !closed_only,
  };
  let mut closed = ClosedSessions::default();
  let mut candidates = Vec::new();
  let mut kept = Vec::new();
  let mut skipped = Vec::new();
  for configured in keys::roots(class, settings)? {
    for root in matching_roots(&expanded(configured))? {
      if devin::is_root(&root) {
        let expired = devin::select(
          &root,
          protected,
          judge,
          &records.resume_ids,
          &mut closed,
          deadline,
          &mut candidates,
          &mut kept,
          &mut skipped,
        )?;
        if expired {
          return Ok(ClassScan { candidates, kept, skipped, expired });
        }
        continue;
      }
      let layout = Layout::of(&root, &inputs.codex_homes)?;
      let real_root = paths::realpath(&root);
      for members in unit_members(layout, &root, &real_root, protected)?.into_values() {
        if deadline.expired() {
          return Ok(ClassScan { candidates, kept, skipped, expired: true });
        }
        if closed_only && !owned_by_closed(&members, records, &mut closed)? {
          continue;
        }
        if let Some(unit) = admit(&real_root, &members, protected, judge, records, &mut kept)? {
          candidates.extend(unit);
        }
      }
    }
  }
  Ok(ClassScan { candidates, kept, skipped, expired: false })
}

/// Whether a unit is owned by closed sessions only: one of its paths names a resume id, and every session that names
/// one of its ids has closed its task. An archived session has not closed its task, so a unit it names is not owned. A
/// unit that names no id is not owned by any session, so it is not this class's.
fn owned_by_closed(
  members: &[PathBuf],
  records: &GuardRecords,
  closed: &mut ClosedSessions,
) -> Result<bool> {
  let mut owned = false;
  for member in members {
    for named in resume_guard::named(&records.resume_ids, member) {
      if !closed.is_closed(&named.session)? {
        return Ok(false);
      }
      owned = true;
    }
  }
  Ok(owned)
}

/// The directories a configured root names. A `*` in a component matches the names in its directory, as the shell's glob
/// does for `~/.claude*/projects`; a root without `*` names itself.
fn matching_roots(root: &Path) -> Result<Vec<PathBuf>> {
  let mut bases = vec![PathBuf::new()];
  for component in root.components() {
    let Some(pattern) = component.as_os_str().to_str().filter(|text| text.contains('*')) else {
      for base in &mut bases {
        base.push(component);
      }
      continue;
    };
    let mut next = Vec::new();
    for base in &bases {
      for child in children(base)? {
        if wildcard_matches(pattern, &child.name) && child.path.is_dir() {
          next.push(child.path);
        }
      }
    }
    bases = next;
  }
  Ok(bases)
}

/// Whether `name` matches `pattern`, where `*` stands for any run of characters and nothing else is special.
fn wildcard_matches(pattern: &str, name: &str) -> bool {
  let pieces: Vec<&str> = pattern.split('*').collect();
  let Some((first, rest)) = pieces.split_first() else {
    return false;
  };
  let Some((last, middle)) = rest.split_last() else {
    return name == *first;
  };
  let Some(mut remaining) = name.strip_prefix(first) else {
    return false;
  };
  for piece in middle {
    let Some(index) = remaining.find(piece) else {
      return false;
    };
    remaining = &remaining[index + piece.len()..];
  }
  remaining.ends_with(last)
}

/// The member paths of each unit under `root`, keyed by the unit's path. Entries that the layout does not name are not
/// members, and a root that is gone has none. A sidecar directory is a member only beside its transcript file, so a
/// directory that names no transcript, such as Claude's `memory` directory, is never selected.
fn unit_members(
  layout: Layout,
  root: &Path,
  real_root: &Path,
  protected: &[PathBuf],
) -> Result<BTreeMap<PathBuf, Vec<PathBuf>>> {
  let mut units: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
  match layout {
    Layout::Claude => {
      for cwd in children(root)? {
        guards::check_entry(real_root, &cwd.path, protected, None)?;
        if !cwd.is_dir {
          continue;
        }
        // An unreadable project directory holds no unit this run.
        let members = match children(&cwd.path) {
          Ok(members) => members,
          Err(error) if error.downcast_ref::<io::Error>().is_some_and(age::is_unreadable) => {
            continue;
          }
          Err(error) => return Err(error),
        };
        let transcripts = file_stems(&members, ".jsonl");
        for member in members {
          let stem = if member.is_dir {
            Some(member.name.as_str())
          } else {
            member.name.strip_suffix(".jsonl")
          };
          if let Some(stem) = stem.filter(|stem| transcripts.contains(*stem)) {
            units.entry(cwd.path.join(stem)).or_default().push(member.path);
          }
        }
      }
    }
    Layout::CharlieCode => {
      let members = children(root)?;
      let transcripts = file_stems(&members, ".json");
      for member in members {
        let stem = if member.is_dir {
          member.name.strip_suffix(".d")
        } else {
          member.name.strip_suffix(".json")
        };
        if let Some(stem) = stem.filter(|stem| transcripts.contains(*stem)) {
          units.entry(root.join(stem)).or_default().push(member.path);
        }
      }
    }
    Layout::Codex => {
      // An unreadable root fails the run; an unreadable directory below it holds no unit this run.
      fs::read_dir(root).with_context(|| format!("reading transcript root {}", root.display()))?;
      for entry in WalkDir::new(root) {
        let entry = match entry {
          Ok(entry) => entry,
          Err(error)
            if error.io_error().is_some_and(|e| age::is_gone(e) || age::is_unreadable(e)) =>
          {
            continue;
          }
          Err(error) => {
            return Err(error)
              .with_context(|| format!("walking transcript root {}", root.display()));
          }
        };
        if entry.file_type().is_dir() || !entry.file_name().to_string_lossy().ends_with(".jsonl") {
          continue;
        }
        let path = entry.into_path();
        units.insert(path.clone(), vec![path]);
      }
    }
  }
  Ok(units)
}

/// The candidates of one unit, or `None` when the unit is kept: a member is a symbolic link or holds a socket or named
/// pipe, a member vanished or changed under its scan, a member names a resume id, a record names a member, or the unit
/// changed within the age line. A unit that a resume id or a record names adds each member to `kept`, with the record
/// that names it. Every member must resolve inside the root, or the run fails.
pub(super) fn admit(
  real_root: &Path,
  members: &[PathBuf],
  protected: &[PathBuf],
  judge: Judge,
  records: &GuardRecords,
  kept: &mut Vec<Kept>,
) -> Result<Option<Vec<Candidate>>> {
  let mut owns = Vec::new();
  for member in members {
    owns.push(guards::check_entry(real_root, member, protected, None)?);
  }
  if judge.resume {
    let resumed = owns.iter().find_map(|own| {
      resume_guard::named(&records.resume_ids, own).first().map(|named| named.record.clone())
    });
    if let Some(record) = resumed {
      keep_members(kept, judge.class, &owns, Guard::Resume, &record);
      return Ok(None);
    }
  }
  let mut candidates = Vec::new();
  let mut newest: Option<i128> = None;
  for own in owns {
    let metadata = match fs::symlink_metadata(&own) {
      Ok(metadata) => metadata,
      // A member that vanished after the listing has no settled age, so the unit stays.
      Err(error) if age::is_gone(&error) => return Ok(None),
      Err(error) => return Err(error).with_context(|| format!("inspecting {}", own.display())),
    };
    // A symbolic link inside its root is not a tree the class owns, so the unit stays.
    if metadata.file_type().is_symlink() {
      return Ok(None);
    }
    // A member that changed under its scan or cannot be read has no settled age, so the unit stays.
    let Scan::Tree(scan) = TreeScan::of(&own)? else {
      return Ok(None);
    };
    if scan.has_ipc_entry() {
      return Ok(None);
    }
    newest = Some(newest.map_or(scan.newest_nanos, |newest| newest.max(scan.newest_nanos)));
    candidates.push(Candidate {
      path: own,
      bytes: scan.bytes,
      root: real_root.to_path_buf(),
      uv_cache: None,
      devin_session: None,
    });
  }
  match newest {
    Some(newest) if age::unchanged_longer_than(judge.now, judge.hours, newest) => {
      if let Some(record) = references::naming(&records.references, &candidates) {
        let members: Vec<PathBuf> =
          candidates.iter().map(|candidate| candidate.path.clone()).collect();
        keep_members(kept, judge.class, &members, Guard::Reference, &record);
        return Ok(None);
      }
      Ok(Some(candidates))
    }
    _ => Ok(None),
  }
}

/// Adds each path of `members` to `kept` as kept by `guard` through `record`, under `class`.
fn keep_members(
  kept: &mut Vec<Kept>,
  class: ClassName,
  members: &[PathBuf],
  guard: Guard,
  record: &Path,
) {
  kept.extend(members.iter().map(|member| Kept::of(class, member, guard, record)));
}

/// A direct child of a transcript directory: its UTF-8 name, its path, and whether it is a directory itself. A symbolic
/// link is not a directory here.
struct Child {
  name: String,
  path: PathBuf,
  is_dir: bool,
}

/// The stems of the files among `members` whose names end in `suffix`: the transcripts a sidecar directory may join.
fn file_stems(members: &[Child], suffix: &str) -> HashSet<String> {
  members
    .iter()
    .filter(|member| !member.is_dir)
    .filter_map(|member| member.name.strip_suffix(suffix))
    .map(str::to_owned)
    .collect()
}

/// The direct children of `dir` whose names are UTF-8. A directory that is gone has none; any other read failure fails
/// the run.
fn children(dir: &Path) -> Result<Vec<Child>> {
  let entries = match fs::read_dir(dir) {
    Ok(entries) => entries,
    Err(error) if age::is_gone(&error) => return Ok(Vec::new()),
    Err(error) => {
      return Err(error).with_context(|| format!("reading transcript directory {}", dir.display()));
    }
  };
  let mut children = Vec::new();
  for entry in entries {
    let entry = entry.with_context(|| format!("reading transcript directory {}", dir.display()))?;
    let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
      continue;
    };
    let is_dir =
      entry.file_type().with_context(|| format!("inspecting {}", entry.path().display()))?.is_dir();
    children.push(Child { name, path: entry.path(), is_dir });
  }
  children.sort_by(|left, right| left.path.cmp(&right.path));
  Ok(children)
}
