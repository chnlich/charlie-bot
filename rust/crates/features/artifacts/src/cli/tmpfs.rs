//! The tmpfs refusal the page commands share. A fragment, a checked page or a published file must be
//! a durable file, so a path on shared tmpfs scratch outside the profile home is refused with the
//! directory to write in instead: the calling session's directory when the command knows the
//! session, else the profile home.

use std::path::{Path, PathBuf};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::sessions_dir_in;
use charliebot_core::paths;

/// The usage refusal of the file arguments `named` — each an argument's label and its path — that
/// sit on tmpfs scratch outside `home`; `Ok(())` when none does. The refusal names each offending
/// path, states where a durable file lives, and gives the directory to write in.
pub(super) fn refuse(
  named: &[(&str, &Path)],
  home: &Path,
  session_env: Option<&str>,
  cwd: Option<&Path>,
) -> Result<(), CliExit> {
  let offenders: Vec<String> = named
    .iter()
    .copied()
    .filter(|(_, path)| paths::tmpfs_outside(path, &[home]))
    .map(|(label, path)| format!("{label} {}", path.display()))
    .collect();
  if offenders.is_empty() {
    return Ok(());
  }
  let dir = caller_session_id(home, session_env, cwd)
    .map(|session| sessions_dir_in(home).join(session))
    .unwrap_or_else(|| home.to_path_buf());
  let (verb, file, pronoun) = match offenders.len() {
    1 => ("is", "file", "it"),
    _ => ("are", "files", "them"),
  };
  Err(CliExit::usage(format!(
    "{} {verb} under a tmpfs root outside the profile home; the {file} must be inside the session \
     directory or elsewhere in the profile home — write {pronoun} in {}",
    offenders.join(" and "),
    dir.display()
  )))
}

/// The calling session's id under `home`: `session_env`'s session, else the name `cwd` gives when
/// the cwd is a session directory. `None` when neither names a session.
pub(super) fn caller_session_id(
  home: &Path,
  session_env: Option<&str>,
  cwd: Option<&Path>,
) -> Option<String> {
  if let Some(session) = session_env.filter(|session| !session.is_empty()) {
    return Some(session.to_string());
  }
  let cwd = resolve_path(cwd?).ok()?;
  let sessions_dir = resolve_path(&sessions_dir_in(home)).ok()?;
  if cwd.parent() != Some(sessions_dir.as_path()) {
    return None;
  }
  cwd.file_name().map(|name| name.to_string_lossy().into_owned())
}

/// `Path(...).resolve()`: an absolute path, with an existing path's symlinks resolved.
fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
  match std::fs::canonicalize(path) {
    Ok(resolved) => Ok(resolved),
    Err(_) => std::path::absolute(path),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_caller_session_is_the_env_one_else_a_cwd_named_session_dir() {
    let home = tempfile::tempdir().unwrap();
    let session = sessions_dir_in(home.path()).join("sess-1");
    std::fs::create_dir_all(&session).unwrap();

    assert_eq!(
      caller_session_id(home.path(), Some("env-1"), Some(session.as_path())).as_deref(),
      Some("env-1")
    );
    assert_eq!(
      caller_session_id(home.path(), None, Some(session.as_path())).as_deref(),
      Some("sess-1")
    );
    assert_eq!(caller_session_id(home.path(), None, Some(home.path())), None);
    assert_eq!(caller_session_id(home.path(), None, None), None);
  }

  #[test]
  fn the_refusal_names_each_tmpfs_path_and_the_directory_to_write_in() {
    let home = tempfile::tempdir().unwrap();
    let session_dir = sessions_dir_in(home.path()).join("sess-1");
    let fragment = Path::new("/tmp/fragment.html");
    let output = Path::new("/tmp/page.html");

    let exit = refuse(&[("fragment", fragment)], home.path(), Some("sess-1"), None).unwrap_err();
    let message = exit.body["error"].as_str().unwrap();
    assert!(
      message
        .contains("fragment /tmp/fragment.html is under a tmpfs root outside the profile home"),
      "{message}"
    );
    assert!(
      message
        .contains("the file must be inside the session directory or elsewhere in the profile home"),
      "{message}"
    );
    assert!(message.contains(&format!("write it in {}", session_dir.display())), "{message}");

    let exit =
      refuse(&[("fragment", fragment), ("--output", output)], home.path(), None, None).unwrap_err();
    let message = exit.body["error"].as_str().unwrap();
    assert!(
      message.contains(
        "fragment /tmp/fragment.html and --output /tmp/page.html are under a tmpfs root outside \
         the profile home"
      ),
      "{message}"
    );
    assert!(
      message.contains(
        "the files must be inside the session directory or elsewhere in the profile home"
      ),
      "{message}"
    );
    assert!(message.contains(&format!("write them in {}", home.path().display())), "{message}");

    let inside = home.path().join("page.html");
    refuse(&[("artifact", inside.as_path())], home.path(), None, None).unwrap();
  }
}
