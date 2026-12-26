//! The text the per-session-process rule reads: in a command whose every store path names one session, those paths stand
//! outside the store. A quoted `;` stays visible, and a `find ... -exec ... {} +` is told apart from a per-file one.

use std::sync::OnceLock;

use regex::{Captures, Regex};

use super::shell::parse_error;
use super::words::{names_one_session, once_set_value, referenced_name};

/// Stands for a quoted `;` in the text of the per-session-process rule. [`shell_text`] would otherwise drop it.
pub(super) const QUOTED_TERMINATOR: char = '\u{3}';

/// The path that stands for one named session's directory in the text of the per-session-process rule.
const NAMED_SESSION: &str = "/one-named-session";

fn quoted_terminator_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r#"([ \t])(?:';'|";")([\s;&|)]|$)"#).expect("quoted terminator pattern is valid")
  })
}

/// `command` with each quoted `;` marked, so [`shell_text`](super::shell_text) keeps it.
pub(super) fn mark_quoted_terminators(command: &str) -> String {
  quoted_terminator_pattern()
    .replace_all(command, format!("${{1}}{QUOTED_TERMINATOR}${{2}}"))
    .into_owned()
}

/// The text of the per-session-process rule: `shell` with its named sessions hidden and each batched `-exec` renamed.
/// `store` is the pattern of the session store's path.
pub(super) fn per_session_text(shell: &str, command: &str, store: &str) -> Result<String, String> {
  let hidden = hide_named_sessions(shell, command, store)?;
  Ok(batched_exec_pattern().replace_all(&hidden, "-batched${1}").into_owned())
}

/// `shell` with its store paths moved out of the store when each of them names one session and has no `..` after it, and
/// `shell` as written otherwise. A component that is a variable counts as the value that `command` sets once.
fn hide_named_sessions(shell: &str, command: &str, store: &str) -> Result<String, String> {
  let hidden = named_session_pattern(store)?.replace_all(shell, |captures: &Captures<'_>| {
    let component = &captures[1];
    let value = match referenced_name(component) {
      Some(name) => once_set_value(command, name),
      None => Some(component.to_string()),
    };
    let climbs = captures[2].split('/').any(|part| part == "..");
    if !climbs && value.is_some_and(|value| !value.contains('/') && names_one_session(&value)) {
      format!("{NAMED_SESSION}{}", &captures[2])
    } else {
      captures[0].to_string()
    }
  });
  // A store path that stays can sit beside a named one, as a second search root does.
  let reaches_store = Regex::new(store).map_err(parse_error)?.is_match(&hidden);
  Ok(if reaches_store { shell.to_string() } else { hidden.into_owned() })
}

/// A store path: its session component, then the rest of its word.
fn named_session_pattern(store: &str) -> Result<&'static Regex, String> {
  static PATTERN: OnceLock<Result<Regex, String>> = OnceLock::new();
  PATTERN
    .get_or_init(|| {
      Regex::new(&format!(r#"(?:{})/([^\s/;&|()<>"'`]+)([^\s;&|()<>"'`]*)"#, store))
        .map_err(parse_error)
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// An `-exec` that ends in `{} +`, which runs one process per batch of files. The per-session-process rule renames it,
/// so the `;` of a later command does not end it.
fn batched_exec_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"-exec(\b[^;\n\x03]*\{\}[ \t]+\+(?:[\s;&|)]|$))")
      .expect("batched exec pattern is valid")
  })
}

#[cfg(test)]
mod tests {
  use charliebot_core::paths;

  use super::super::{ScanForm, scan_forms};

  fn home() -> String {
    paths::process_home_text().unwrap().to_string()
  }

  #[test]
  fn processes_over_named_sessions_pass() {
    let store = format!("{}/.charliebot/sessions", home());
    let id = "0123abcd-1111-2222-3333-444455556666";
    let inside = format!("{store}/{id}");
    let commands = [
      format!("for r in $(ls {store}/{id}/data/runs/); do python3 -c 'print(1)' $r; done"),
      format!("S={id}; for r in $(ls {store}/$S/data/runs/); do python3 -c 'print(1)'; done"),
      format!("ls -d {store}/0123abcd* | xargs -n1 basename"),
      format!("ls -d {store}/0123abcd* {store}/4567cdef* {store}/89ab0123* | xargs -n1 basename"),
      "ls -d ../0123abcd* ../4567cdef* | xargs -n1 basename".to_string(),
      format!("for s in $(ls -d {store}/0123abcd* {store}/4567cdef*); do basename $s; done"),
      format!("find {store}/{id}/data/runs -maxdepth 2 -name x -exec grep -c y {{}} + ; grep y f"),
      format!("find {store} -maxdepth 2 -name x -exec grep -c y {{}} + ; grep y f"),
    ];
    for command in commands {
      assert!(scan_forms(&command, &inside).unwrap().is_empty(), "{command}");
    }
  }

  #[test]
  fn processes_over_unnamed_sessions_stay_refused() {
    let store = format!("{}/.charliebot/sessions", home());
    let named = format!("{store}/0123abcd*");
    let climbed = format!("{store}/0123abcd/..");
    let commands = [
      format!("find {climbed} -maxdepth 2 -exec cat {{}} \\;"),
      format!("for s in $(ls {climbed}); do basename $s; done"),
      format!("find {named} {store} -maxdepth 2 -exec cat {{}} \\;"),
      format!("for s in $(ls -d {named} {store}); do basename $s; done"),
      format!("ls -d {named} {store} | xargs -n1 basename"),
      format!("for s in $(ls {store}); do basename $s; done"),
      format!("for s in $(ls -d {named} {store}/*); do basename $s; done"),
      format!("ls -d {named} {store}/* | xargs -n1 basename"),
      format!("for s in $(ls -d {named}); do find {store} -maxdepth 2 -exec cat {{}} \\;; done"),
      format!("find {store} -maxdepth 2 -exec cat {{}} \\;"),
      format!("find {store} -maxdepth 2 -exec cat {{}} ';'"),
      format!("find {store} -maxdepth 2 -exec cat {{}} \";\""),
      format!("find {store} -maxdepth 1 -exec sh -c 'echo a; cat b' _ {{}} \\;"),
      format!("find {store} -maxdepth 1 -exec echo {{}} +suffix \\;"),
      format!("find {store} -maxdepth 1 -exec echo {{}} + -exec cat {{}} \\;"),
      format!("ls -d {store}/0123abc* | xargs -n1 basename"),
      format!("ls -d {store}/0123abcz* | xargs -n1 basename"),
      format!("S=0123abcd; S=4567cdef; for r in $(ls {store}/$S); do basename $r; done"),
      format!("S=0123abcd; read S; for r in $(ls {store}/$S); do basename $r; done"),
      format!("for S in 0123abcd; do for r in $(ls {store}/$S); do basename $r; done; done"),
      format!("S=$(cat f); for r in $(ls {store}/$S); do basename $r; done"),
      format!("for r in $(ls {store}/$S); do basename $r; done"),
    ];
    for command in commands {
      assert_eq!(
        scan_forms(&command, &home()).unwrap().first(),
        Some(&ScanForm::PerFileProcess),
        "{command}"
      );
    }
  }
}
