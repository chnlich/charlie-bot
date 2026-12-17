//! The access rules for a job's log, read from the answers of the directory commands and of the one
//! open of the log.
//!
//! Every directory from `/` down to the log's directory must let other users enter it, and the log
//! must let other users read it. An access list narrows a level when a named user, a named group or
//! the owning group has, after the mask, fewer rights than the read needs: `x` for a directory, `r`
//! for the log. The owner's entry and the other entry are the mode bits' own, and the mask narrows
//! nothing alone. The default entries of a directory do not decide access to it. An entry that
//! cannot be read refuses the log.

use anyhow::{Context, Result, bail};

/// The index of the read right in an entry's rights, which are `r`, `w` and `x` in that order.
const READ: usize = 0;
/// The index of the execute right, which a directory's entries need so that others may enter it.
const ENTER: usize = 2;

/// The outcome of the access checks on the log.
#[derive(Debug, PartialEq, Eq)]
pub enum LogAccess {
  /// Every user can read the log. `modified_secs` is its last change, in whole seconds since the
  /// epoch.
  Readable { modified_secs: i64 },
  /// The log fails a check. The reason names the check.
  Refused(String),
}

/// What one access list entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
  /// The owner's entry, which the mode bits give.
  Owner,
  /// The owning group's entry, which the mask limits.
  OwningGroup,
  /// A named user's or a named group's entry, which the mask limits.
  Named,
  /// The mask, which limits the named and owning-group entries.
  Mask,
  /// The other entry, which the mode bits give.
  Other,
}

/// One access list entry: what it is, and its rights as `r`, `w` and `x`.
#[derive(Debug)]
struct Entry {
  kind: Kind,
  rights: [bool; 3],
}

/// Checks the directories of a log path from the answers of stat and getfacl over `dirs`, in that
/// order. None when every directory lets other users enter it and no access list narrows it. The
/// reason otherwise, which names the directory.
pub fn directories(mode: &str, access_list: &str, dirs: &[String]) -> Result<Option<String>> {
  let rows: Vec<&str> = mode.lines().collect();
  if rows.len() != dirs.len() {
    bail!("stat answered {} rows for {} directories", rows.len(), dirs.len());
  }
  for (row, dir) in rows.iter().zip(dirs) {
    let (bits, kind, _, name) = stat_fields(row)?;
    if name != dir.as_str() {
      bail!("stat did not answer for {dir}");
    }
    if kind != "directory" {
      return Ok(Some(format!("{dir} is not a directory")));
    }
    if !matches!(mode_bits(bits)?[9], b'x' | b't') {
      return Ok(Some(format!("{dir} does not let other enter it")));
    }
  }
  for (dir, entries) in blocks(access_list, dirs)? {
    if narrows(&entries, ENTER)? {
      return Ok(Some(format!("{dir} has an access list entry that narrows it")));
    }
  }
  Ok(None)
}

/// Checks the log from the answers of stat and getfacl on `descriptor`, the path the open holds the
/// log under.
pub fn log(stat_row: &str, access_list: &str, descriptor: &str) -> Result<LogAccess> {
  let (bits, kind, modified, name) = stat_fields(stat_row)?;
  if name != descriptor {
    bail!("stat did not answer for the log's descriptor");
  }
  if !kind.starts_with("regular") {
    return Ok(LogAccess::Refused("the log is not a regular file".to_string()));
  }
  if mode_bits(bits)?[7] != b'r' {
    return Ok(LogAccess::Refused("the log is not readable by other".to_string()));
  }
  let modified_secs: i64 =
    modified.parse().context("the log's last change is not a number of seconds")?;
  for (_, entries) in blocks(access_list, &[descriptor.to_string()])? {
    if narrows(&entries, READ)? {
      return Ok(LogAccess::Refused(
        "the log has an access list entry that narrows it".to_string(),
      ));
    }
  }
  Ok(LogAccess::Readable { modified_secs })
}

/// The mode, type, modification time and name of one stat row, which was printed as `%A|%F|%Y|%n`.
fn stat_fields(row: &str) -> Result<(&str, &str, &str, &str)> {
  let fields: Vec<&str> = row.splitn(4, '|').collect();
  let [bits, kind, modified, name] = fields[..] else {
    bail!("a stat row does not have four fields");
  };
  Ok((bits, kind, modified, name))
}

/// The mode string of a stat row, which holds at least the ten characters of `-rwxrwxrwx`.
fn mode_bits(bits: &str) -> Result<&[u8]> {
  if bits.len() < 10 {
    bail!("a mode does not hold ten characters");
  }
  Ok(bits.as_bytes())
}

/// The access list entries of each name in `names`, one block per name, headed `# file: <name>`.
/// Each name has exactly one block, and no other block may appear. Comment and blank lines are not
/// entries.
fn blocks<'a>(access_list: &'a str, names: &[String]) -> Result<Vec<(String, Vec<&'a str>)>> {
  let mut blocks: Vec<(String, Vec<&str>)> = Vec::new();
  for line in access_list.lines() {
    if let Some(name) = line.strip_prefix("# file: ") {
      if blocks.iter().any(|(seen, _)| seen == name) {
        bail!("the access list answers one name twice");
      }
      blocks.push((name.to_string(), Vec::new()));
    } else if line.starts_with('#') || line.trim().is_empty() {
      continue;
    } else {
      let Some((_, entries)) = blocks.last_mut() else {
        bail!("the access list has an entry before any file header");
      };
      // getfacl follows a masked entry with a tab and a `#effective:` note, which is no part of the
      // entry.
      entries.push(line.split_once("\t#").map_or(line, |(entry, _)| entry));
    }
  }
  if blocks.len() != names.len()
    || names.iter().any(|name| !blocks.iter().any(|(seen, _)| seen == name))
  {
    bail!("the access list does not hold one block for each of the {} names", names.len());
  }
  Ok(blocks)
}

/// Whether a level's entries narrow it for a read that needs the right at `index`. Default entries
/// are skipped. The entries that count are the named ones and the owning group's, each limited by
/// the mask when the level has one.
fn narrows(entries: &[&str], index: usize) -> Result<bool> {
  let parsed = entries
    .iter()
    .filter(|line| !line.starts_with("default:"))
    .map(|line| entry(line))
    .collect::<Result<Vec<Entry>>>()?;
  let mask = parsed.iter().find(|entry| entry.kind == Kind::Mask).map(|entry| entry.rights);
  Ok(parsed.iter().any(|entry| {
    matches!(entry.kind, Kind::Named | Kind::OwningGroup) && !effective(entry.rights, mask)[index]
  }))
}

/// The rights of an entry after the mask, when the level has one.
fn effective(rights: [bool; 3], mask: Option<[bool; 3]>) -> [bool; 3] {
  match mask {
    Some(mask) => [rights[0] && mask[0], rights[1] && mask[1], rights[2] && mask[2]],
    None => rights,
  }
}

/// Reads one access list entry, `tag:qualifier:rights`. An entry of another shape, or with rights
/// other than `r`, `w`, `x` and `-`, cannot be read.
fn entry(line: &str) -> Result<Entry> {
  let parts: Vec<&str> = line.split(':').collect();
  let [tag, qualifier, rights] = parts[..] else {
    bail!("an access list entry does not have three fields");
  };
  let kind = match (tag, qualifier) {
    ("user", "") => Kind::Owner,
    ("group", "") => Kind::OwningGroup,
    ("user", _) | ("group", _) => Kind::Named,
    ("mask", "") => Kind::Mask,
    ("other", "") => Kind::Other,
    _ => bail!("an access list entry is not one this check reads"),
  };
  let letters = rights.as_bytes();
  if letters.len() != 3 || !letters.iter().all(|letter| matches!(letter, b'r' | b'w' | b'x' | b'-'))
  {
    bail!("an access list entry has rights that are not rwx");
  }
  Ok(Entry { kind, rights: [letters[0] == b'r', letters[1] == b'w', letters[2] == b'x'] })
}

#[cfg(test)]
mod tests {
  use super::{LogAccess, directories, log};
  use crate::platforms::slack::auto_reply::job_remote::directory_levels;

  const PATH: &str = "/scratch/example-user/slurm-1234567.out";
  const DESCRIPTOR: &str = "/dev/fd/3";

  /// One level's access list block, with `group` for the owning group entry and `other` for the
  /// other entry.
  fn block(file: &str, group: &str, other: &str, extra: &str) -> String {
    format!(
      "# file: {file}\n# owner: example-user\nuser::rw-\ngroup::{group}\nother::{other}\n{extra}\n"
    )
  }

  /// The block of one directory, whose owning group and other entries allow `r-x`.
  fn dir_block(file: &str, extra: &str) -> String {
    block(file, "r-x", "r-x", extra)
  }

  /// The block of the log, whose owning group and other entries allow `r--`.
  fn log_block(extra: &str) -> String {
    block(DESCRIPTOR, "r--", "r--", extra)
  }

  fn dirs() -> Vec<String> {
    directory_levels(PATH)
  }

  /// The stat rows of the directories, each with `dir_mode`.
  fn dir_rows(dir_mode: &str) -> String {
    dirs().iter().map(|dir| format!("{dir_mode}|directory|1700000000|{dir}\n")).collect()
  }

  fn log_row(file_mode: &str) -> String {
    format!("{file_mode}|regular file|1765700000|{DESCRIPTOR}")
  }

  /// The access list of the directories, each with `extra` in its block.
  fn dir_acl(extra: &str) -> String {
    dirs().iter().map(|dir| dir_block(dir, extra)).collect::<Vec<_>>().join("\n")
  }

  /// The directories' answer with `dir_extra` in each block, and the log's with `log_extra`.
  fn log_answer_with(log_extra: &str) -> LogAccess {
    let acl = log_block(log_extra);
    log(&log_row("-rw-r--r--"), &acl, DESCRIPTOR).unwrap()
  }

  fn dirs_answer_with(dir_extra: &str) -> Option<String> {
    directories(&dir_rows("drwxr-xr-x"), &dir_acl(dir_extra), &dirs()).unwrap()
  }

  #[test]
  fn a_log_every_user_can_read_gives_its_last_change() {
    let acl = log_block("");
    let answer = log(&log_row("-rw-r--r--"), &acl, DESCRIPTOR).unwrap();
    assert_eq!(answer, LogAccess::Readable { modified_secs: 1_765_700_000 });
    assert_eq!(dirs_answer_with(""), None);
  }

  #[test]
  fn a_closed_directory_and_a_closed_file_each_refuse() {
    let acl = log_block("");
    let closed_dir = directories(&dir_rows("drwxr-x---"), &dir_acl(""), &dirs()).unwrap();
    assert!(closed_dir.is_some_and(|reason| reason.contains("enter it")));
    let closed_file = log(&log_row("-rw-r-----"), &acl, DESCRIPTOR).unwrap();
    assert!(matches!(closed_file, LogAccess::Refused(ref reason) if reason.contains("other")));
  }

  #[test]
  fn a_sticky_directory_lets_other_enter_and_a_file_is_not_a_directory() {
    assert_eq!(directories(&dir_rows("drwxr-xrwt"), &dir_acl(""), &dirs()).unwrap(), None);
    let not_dir = directories(
      &dir_rows("-rw-r--r--").replace("directory", "regular file"),
      &dir_acl(""),
      &dirs(),
    )
    .unwrap();
    assert!(not_dir.is_some_and(|reason| reason.contains("not a directory")));
  }

  #[test]
  fn a_log_that_is_not_a_regular_file_refuses() {
    let acl = log_block("");
    let row = format!("-rw-r--r--|character special file|1765700000|{DESCRIPTOR}\n");
    let answer = log(row.trim_end(), &acl, DESCRIPTOR).unwrap();
    assert!(matches!(answer, LogAccess::Refused(ref reason) if reason.contains("regular")));
  }

  #[test]
  fn an_unparseable_or_incomplete_answer_is_an_error() {
    assert!(directories("", &dir_acl(""), &dirs()).is_err());
    assert!(directories(&dir_rows("drwxr-xr-x"), "not an access list\n", &dirs()).is_err());
    let missing: String = dirs()[..2].iter().map(|dir| dir_block(dir, "")).collect();
    assert!(directories(&dir_rows("drwxr-xr-x"), &missing, &dirs()).is_err());
    assert!(log(&log_row("-rw-r--r--"), &dir_acl(""), DESCRIPTOR).is_err());
  }

  #[test]
  fn a_directory_whose_only_narrowing_entries_are_defaults_is_readable() {
    assert_eq!(dirs_answer_with("default:user:example-user:---\ndefault:mask::---\n"), None);
    let log_default = log_answer_with("default:user:example-user:---\n");
    assert!(matches!(log_default, LogAccess::Readable { .. }), "{log_default:?}");
  }

  #[test]
  fn a_mask_alone_refuses_nothing_and_a_named_user_is_read_through_the_mask() {
    assert!(matches!(log_answer_with("mask::r--\n"), LogAccess::Readable { .. }));
    assert!(matches!(
      log_answer_with("user:example-user:rw-\nmask::r--\n"),
      LogAccess::Readable { .. }
    ));
    assert_eq!(dirs_answer_with("mask::r-x\n"), None);
    assert!(
      dirs_answer_with("mask::---\n").is_some(),
      "a mask that takes the owning group's right after the mask narrows the directory"
    );
  }

  #[test]
  fn an_effective_annotation_after_an_entry_is_not_part_of_the_entry() {
    let acl = dir_acl("mask::r-x\n").replace("group::r-x", "group::r-x\t#effective:r-x");
    assert_eq!(directories(&dir_rows("drwxr-xr-x"), &acl, &dirs()).unwrap(), None);
  }

  #[test]
  fn a_named_user_or_group_without_the_needed_right_after_the_mask_refuses() {
    for extra in
      ["user:example-user:---\n", "user:example-user:rw-\nmask::---\n", "group:example-group:---\n"]
    {
      let answer = log_answer_with(extra);
      assert!(
        matches!(answer, LogAccess::Refused(ref reason) if reason.contains("narrows")),
        "{extra:?}: {answer:?}"
      );
    }
    let named_dir = dirs_answer_with("user:example-user:r--\n");
    assert!(named_dir.is_some_and(|reason| reason.contains("narrows")));
  }

  #[test]
  fn an_owning_group_without_the_right_a_directory_needs_refuses() {
    // The directories' owning group has r-- and no x, while their other entry still lets others
    // enter them.
    let blocks: String = dirs().iter().map(|dir| block(dir, "r--", "r-x", "")).collect();
    let reason = directories(&dir_rows("drwxr--r-x"), &blocks, &dirs()).unwrap();
    assert!(reason.is_some_and(|reason| reason.contains("narrows")));
  }

  #[test]
  fn an_entry_that_cannot_be_read_is_an_error() {
    for extra in
      ["user:example-user:rwq\n", "bogus-entry\n", "user:example-user\n", "other:x:r--\n"]
    {
      let acl = log_block(extra);
      assert!(log(&log_row("-rw-r--r--"), &acl, DESCRIPTOR).is_err(), "{extra:?}");
    }
  }
}
