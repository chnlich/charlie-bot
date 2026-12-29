//! The access rules for a job's log, read from the answers of the directory commands and of the one
//! open of the log.
//!
//! Every directory from `/` down to the log's directory must let other users enter it, and the log
//! must let other users read it. An access list narrows a level when a named user, a named group or
//! the owning group has, after the mask, fewer rights than the read needs: `x` for a directory, `r`
//! for the log. The owner's entry and the other entry are the mode bits' own, and the mask narrows
//! nothing alone. The default entries of a directory do not decide access to it. An entry that
//! cannot be read refuses the log.

use anyhow::{Context, Result, bail, ensure};

use super::job_remote::DESCRIPTOR;

/// The letter of the read right, which the log's entries need.
const READ: u8 = b'r';
/// The letter of the execute right, which a directory's entries need so that others may enter it.
const ENTER: u8 = b'x';

/// Checks the directories of a log path from the answers of stat and getfacl over `dirs`, in that
/// order. An error when a directory does not let other users enter it, when an access list narrows
/// it, or when an answer cannot be read. The error names the check.
pub fn check_directories(mode: &str, access_list: &str, dirs: &[String]) -> Result<()> {
  let rows: Vec<&str> = mode.lines().collect();
  if rows.len() != dirs.len() {
    bail!("stat answered {} rows for {} directories", rows.len(), dirs.len());
  }
  for (row, dir) in rows.iter().zip(dirs) {
    let (bits, kind, _, name) = stat_fields(row)?;
    ensure!(name == dir, "stat did not answer for {dir}");
    ensure!(kind == "directory", "{dir} is not a directory");
    ensure!(matches!(bits[9], b'x' | b't'), "{dir} does not let other enter it");
  }
  if let Some(dir) = narrowed(access_list, dirs, ENTER)? {
    bail!("{dir} has an access list entry that narrows it");
  }
  Ok(())
}

/// The last change of a log that every user can read, in whole seconds since the epoch, from the
/// answers of stat and getfacl on the descriptor that holds it. An error as `check_directories`
/// gives it.
pub fn readable_log_change(stat_row: &str, access_list: &str) -> Result<i64> {
  let (bits, kind, modified, name) = stat_fields(stat_row)?;
  ensure!(name == DESCRIPTOR, "stat did not answer for the log's descriptor");
  ensure!(kind.starts_with("regular"), "the log is not a regular file");
  ensure!(bits[7] == b'r', "the log is not readable by other");
  if narrowed(access_list, &[DESCRIPTOR.to_string()], READ)?.is_some() {
    bail!("the log has an access list entry that narrows it");
  }
  modified.parse().context("the log's last change is not a number of seconds")
}

/// The mode, type, modification time and name of one stat row, which was printed as `%A|%F|%Y|%n`.
/// The mode holds at least the ten characters of `-rwxrwxrwx`.
fn stat_fields(row: &str) -> Result<(&[u8], &str, &str, &str)> {
  let fields: Vec<&str> = row.splitn(4, '|').collect();
  let [bits, kind, modified, name] = fields[..] else {
    bail!("a stat row does not have four fields");
  };
  ensure!(bits.len() >= 10, "a mode does not hold ten characters");
  Ok((bits.as_bytes(), kind, modified, name))
}

/// The first of `names` whose access list narrows a read that needs `right`. The access list holds
/// one block for each name, in that order, headed `# file: <name>`. Other comment lines, blank
/// lines and default entries do not decide access.
fn narrowed<'a>(access_list: &str, names: &'a [String], right: u8) -> Result<Option<&'a str>> {
  let mut blocks: Vec<(&str, Vec<&str>)> = Vec::new();
  for line in access_list.lines() {
    if let Some(name) = line.strip_prefix("# file: ") {
      blocks.push((name, Vec::new()));
    } else if !line.starts_with('#') && !line.trim().is_empty() {
      let (_, entries) =
        blocks.last_mut().context("the access list has an entry before any file header")?;
      // getfacl follows a masked entry with a tab and a `#effective:` note, which is no part of the
      // entry.
      entries.push(line.split_once("\t#").map_or(line, |(entry, _)| entry));
    }
  }
  if !blocks.iter().map(|(name, _)| *name).eq(names) {
    bail!("the access list does not hold one block for each of the {} names", names.len());
  }
  for ((_, entries), name) in blocks.iter().zip(names) {
    if narrows(entries, right)? {
      return Ok(Some(name));
    }
  }
  Ok(None)
}

/// Whether a level's entries narrow it for a read that needs `right`: a named user, a named group
/// or the owning group lacks the right after the mask, when the level has one. The entries of the
/// owner and of other are the mode bits' own.
fn narrows(entries: &[&str], right: u8) -> Result<bool> {
  let mut masked: Vec<bool> = Vec::new();
  let mut mask = true;
  for entry in entries {
    if entry.starts_with("default:") {
      continue;
    }
    let parts: Vec<&str> = entry.split(':').collect();
    let [tag, qualifier, rights] = parts[..] else {
      bail!("an access list entry does not have three fields");
    };
    let letters = rights.as_bytes();
    let is_rights = letters.len() == 3
      && letters.iter().zip(b"rwx").all(|(letter, place)| letter == place || *letter == b'-');
    ensure!(is_rights, "an access list entry has rights that are not rwx");
    let held = letters.contains(&right);
    match (tag, qualifier) {
      ("user" | "other", "") => {}
      ("user" | "group", _) => masked.push(held),
      ("mask", "") => mask &= held,
      _ => bail!("an access list entry is not one this check reads"),
    }
  }
  Ok(masked.iter().any(|held| !(*held && mask)))
}

#[cfg(test)]
mod tests {
  use super::{DESCRIPTOR, Result, check_directories, readable_log_change};

  /// The access list block of `file`, whose three base entries allow `rights`, then `extra`.
  fn block(file: &str, rights: &str, extra: &str) -> String {
    format!(
      "# file: {file}\n# owner: example-user\nuser::rwx\ngroup::{rights}\nother::{rights}\n{extra}\n"
    )
  }

  /// Checks `/` and `/scratch`, where `/scratch` has the stat fields `mode` and the block `extra`.
  fn directory(mode: &str, extra: &str) -> Result<()> {
    let rows = format!("drwxr-xr-x|directory|17|/\n{mode}|17|/scratch\n");
    let list = block("/", "r-x", "") + &block("/scratch", "r-x", extra);
    check_directories(&rows, &list, &["/".to_string(), "/scratch".to_string()])
  }

  fn log(mode: &str, extra: &str) -> Result<i64> {
    readable_log_change(&format!("{mode}|17|{DESCRIPTOR}"), &block(DESCRIPTOR, "r--", extra))
  }

  /// The outcome as the reason for the refusal, empty when the check passes.
  fn reason<T>(outcome: Result<T>) -> String {
    outcome.err().map(|error| error.to_string()).unwrap_or_default()
  }

  #[test]
  fn the_mode_decides_whether_other_users_can_enter_a_directory_and_read_the_log() {
    assert_eq!(log("-rw-r--r--|regular file", "").unwrap(), 17);
    for (outcome, refusal) in [
      (directory("drwxr-xr-x|directory", ""), ""),
      (directory("drwxr-xrwt|directory", ""), ""),
      (directory("drwxr-x---|directory", ""), "/scratch does not let other enter it"),
      (directory("-rwxr-xr-x|regular file", ""), "/scratch is not a directory"),
      (log("-rw-r-----|regular file", "").map(drop), "the log is not readable by other"),
      (log("crw-rw-rw-|character special file", "").map(drop), "the log is not a regular file"),
    ] {
      assert_eq!(reason(outcome), refusal);
    }
  }

  #[test]
  fn an_access_list_narrows_a_level_when_a_named_or_group_entry_lacks_the_right_after_the_mask() {
    for (extra, dir_narrowed, log_narrowed) in [
      ("mask::r-x\n", false, false),
      ("mask::r--\n", true, false),
      ("mask::--x\n", false, true),
      ("user:example-user:rwx\nmask::r-x\n", false, false),
      ("user:example-user:---\n", true, true),
      ("group:example-group:r--\n", true, false),
      ("group:example-group:r-x\t#effective:r--\n", false, false),
      ("default:user:example-user:---\ndefault:mask::---\n", false, false),
    ] {
      let narrowed = |outcome: String| {
        let told = outcome.ends_with("has an access list entry that narrows it");
        assert!(told || outcome.is_empty(), "{extra:?}: {outcome}");
        told
      };
      let dir = narrowed(reason(directory("drwxr-xr-x|directory", extra)));
      let file = narrowed(reason(log("-rw-r--r--|regular file", extra)));
      // The directory's base entries hold `r-x` and the log's `r--`, so each narrows by its own.
      assert_eq!((dir, file), (dir_narrowed, log_narrowed), "{extra:?}");
    }
  }

  #[test]
  fn an_answer_that_cannot_be_read_or_leaves_a_level_out_is_an_error() {
    for extra in [
      "user:example-user:rwq\n",
      "user:example-user:xwr\n",
      "bogus-entry\n",
      "user:example-user\n",
      "other:x:r--\n",
      "# file: /more\n",
    ] {
      assert!(log("-rw-r--r--|regular file", extra).is_err(), "{extra:?}");
    }
    let dirs = ["/".to_string()];
    let (row, list) = ("drwxr-xr-x|directory|17|/\n", block("/", "r-x", ""));
    assert!(check_directories(row, &list, &dirs).is_ok());
    assert!(check_directories(row, &format!("default:user::rwx\n{list}"), &dirs).is_err());
    for (rows, lists) in [("", list.as_str()), (row, ""), (row, "user::rwx\n"), ("x\n", &list)] {
      assert!(check_directories(rows, lists, &dirs).is_err(), "{rows:?} {lists:?}");
    }
    assert!(check_directories(&row.replace("|/\n", "|/x\n"), &list, &dirs).is_err());
    assert!(
      readable_log_change("-rw-r--r--|regular file|17|/x", &block(DESCRIPTOR, "r--", "")).is_err()
    );
  }
}
