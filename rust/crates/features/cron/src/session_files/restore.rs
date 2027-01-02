//! Brings moved files back to their places. An existing file that differs is never written over.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use charliebot_core::config::{CharlieBotConfig, SESSIONS_DIR_NAME};
use tar::Header;

use super::mover::{load_settings, lock, same_content};
use super::snapshots::{Repository, TAG, session_tag};

/// Restores the moved files of `session`, or only the file or folder `only` (relative to the session directory). Each
/// file comes from the newest copy that holds it. Returns the summary.
pub fn restore(cfg: &CharlieBotConfig, session: &str, only: Option<&Path>) -> Result<String> {
  if session.is_empty()
    || !session.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
  {
    bail!("--session takes a session id");
  }
  if only.is_some_and(|path| !path.components().all(|part| matches!(part, Component::Normal(_)))) {
    bail!("--path takes a path relative to the session directory");
  }
  let (_, restic) = load_settings(cfg)?;
  let _lock = lock(&cfg.charliebot_home)?;
  let repository = Repository::open(restic)?;
  let dir = cfg.charliebot_home.join(SESSIONS_DIR_NAME).join(session);
  let mut snapshots = repository.snapshots(&[TAG, &session_tag(session)])?;
  snapshots.sort_by_key(|snapshot| Reverse(snapshot.time));
  let mut seen = HashSet::new();
  let mut restored = 0;
  let mut present = 0;
  let mut differing = Vec::new();
  for snapshot in &snapshots {
    repository.dump(&snapshot.id, |path, header, copy| {
      let Ok(rel) = path.strip_prefix(&dir) else { return Ok(()) };
      if only.is_some_and(|only| !rel.starts_with(only)) || !seen.insert(rel.to_path_buf()) {
        return Ok(());
      }
      refuse_links(&dir, rel)?;
      if fs::symlink_metadata(&path).is_ok() {
        if same_content(&path, copy)? {
          present += 1;
        } else {
          differing.push(path.clone());
        }
      } else {
        write_new(&path, header, copy)?;
        restored += 1;
      }
      Ok(())
    })?;
  }
  if seen.is_empty() {
    bail!("no copy holds files of session {session} at the given path");
  }
  let summary =
    format!("restored={restored} already_present={present} differing={}", differing.len());
  if !differing.is_empty() {
    let named =
      differing.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join("\n");
    bail!("files that differ from their copy were left as they are:\n{named}\n{summary}");
  }
  Ok(summary)
}

/// A restore never writes through a symbolic link below the session directory.
fn refuse_links(session: &Path, rel: &Path) -> Result<()> {
  for ancestor in rel.ancestors().skip(1) {
    let path = session.join(ancestor);
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_symlink()) {
      bail!("{} is a symbolic link", path.display());
    }
  }
  Ok(())
}

/// Writes `copy` to a temporary file beside `path` and links it into place, which fails when `path` exists.
fn write_new(path: &Path, header: &Header, copy: &mut dyn Read) -> Result<()> {
  let parent = path.parent().context("a restored file has a parent directory")?;
  fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
  let temporary: PathBuf = parent.join(format!(".restore-{}", std::process::id()));
  let written = (|| -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
    io::copy(copy, &mut file)?;
    file.set_permissions(Permissions::from_mode(header.mode()? & 0o7777))?;
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(header.mtime()?))?;
    file.sync_all()?;
    fs::hard_link(&temporary, path)?;
    Ok(())
  })();
  let removed = fs::remove_file(&temporary);
  written.with_context(|| format!("restoring {}", path.display()))?;
  removed.with_context(|| format!("removing {}", temporary.display()))
}
