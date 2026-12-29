//! The text the per-session-process rule reads: in a command whose every store path names its sessions, those paths stand
//! outside the store. A `cd` into the store is no such path by itself, and an `ls <store> | grep -E '^(id|id)'` that a
//! loop reads lists those ids. A quoted `;` stays visible, and a `find ... -exec ... {} +` is told apart from a per-file one.

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::{Captures, Regex};

use super::shell::parse_error;
use super::words::{names_sessions, once_set_value, referenced_name};

/// The length of a session id, a UUID.
const SESSION_ID_LEN: usize = 36;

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

/// `command` with each `ls <dir> | grep -E '^(id|id)'` that only a loop reads written as the `ls -d <dir>/{id,id}*` that
/// lists the same directories.
pub(super) fn name_id_listings(command: &str) -> String {
  let mut out = String::new();
  let mut last = 0;
  for captures in id_listing_pattern().captures_iter(command) {
    let whole = captures.get(0).expect("group 0 is the whole match");
    let end = captures.name("end").map_or("", |end| end.as_str());
    // A substitution is the loop's own list; a pipe into `while read` is the loop itself.
    if end == ")" && !for_list_pattern().is_match(&command[..whole.start()]) {
      continue;
    }
    let dir = captures["dir"].trim_end_matches('/');
    let ids = match captures.name("list") {
      Some(list) if list.as_str().contains('|') => {
        format!("{{{}}}", list.as_str().replace('|', ","))
      }
      Some(list) => list.as_str().to_string(),
      None => captures["one"].to_string(),
    };
    out.push_str(&command[last..whole.start()]);
    out.push_str(&format!("ls -d {dir}/{ids}*{end}"));
    last = whole.end();
  }
  out.push_str(&command[last..]);
  out
}

fn id_listing_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(concat!(
      r"\bls(?:[ \t]+-[1tr]+)*[ \t]+(?P<dir>[^\s;&|()<>'\x22`-][^\s;&|()<>'\x22`]*)[ \t]*",
      r"\|[ \t]*grep[ \t]+-E[ \t]+['\x22]\^(?:\((?P<list>[0-9a-f|-]+)\)|(?P<one>[0-9a-f-]+))['\x22]",
      r"(?P<end>\)|[ \t]*\|[ \t]*while[ \t]+read\b)",
    ))
    .expect("id listing pattern is valid")
  })
}

/// The text ahead of a substitution that a `for` loop takes its items from.
fn for_list_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r"\bfor[ \t]+\w+[ \t]+in[ \t][^;\n]*\$\([ \t]*$").expect("for list pattern is valid")
  })
}

/// The text of the per-session-process rule: `shell` with its named sessions hidden and each batched `-exec` renamed.
/// `store` is the pattern of the session store's path.
pub(super) fn per_session_text(shell: &str, command: &str, store: &str) -> Result<String, String> {
  let hidden = hide_named_sessions(shell, command, store)?;
  Ok(batched_exec_pattern().replace_all(&hidden, "-batched${1}").into_owned())
}

/// `shell` with its store paths moved out of the store when each of them names its sessions and has no `..` after it,
/// and `shell` as written otherwise. A component that is a variable counts as the value that `command` sets once.
fn hide_named_sessions(shell: &str, command: &str, store: &str) -> Result<String, String> {
  let hidden = named_session_pattern(store)?.replace_all(shell, |captures: &Captures<'_>| {
    let component = &captures[1];
    let value = match referenced_name(component) {
      Some(name) => once_set_value(command, name),
      None => Some(component.to_string()),
    };
    if !climbs(&captures[2])
      && value.is_some_and(|value| !value.contains('/') && names_sessions(&value))
    {
      format!("{NAMED_SESSION}{}", &captures[2])
    } else {
      captures[0].to_string()
    }
  });
  // A relative word that names sessions, as one stands after a `cd` into the store. A bare word counts only as a prefix
  // with its `*` or as a full id.
  let hidden = relative_session_pattern().replace_all(&hidden, |captures: &Captures<'_>| {
    let (component, rest) = (&captures[2], &captures[3]);
    let whole_word = component.ends_with('*') || component.len() == SESSION_ID_LEN;
    let path = rest.starts_with('/') || (rest.is_empty() && whole_word);
    if path && !climbs(rest) && names_sessions(component) {
      format!("{}{NAMED_SESSION}{}", &captures[1], &captures[3])
    } else {
      captures[0].to_string()
    }
  });
  // A store path that stays can sit beside a named one, as a second search root does.
  let store_path = Regex::new(store).map_err(parse_error)?;
  if !store_path.is_match(&hidden) {
    return Ok(hidden.into_owned());
  }
  // A `cd` into the store reads no session by itself. A relative wildcard or a bare `ls` after it could read them all.
  if relative_listing_pattern().is_match(&unquoted(&hidden)) {
    return Ok(shell.to_string());
  }
  let cd =
    format!(r"(?P<lead>(?:^|[;&|(\n`])[ \t]*cd[ \t]+)(?:{store})/?(?P<end>[ \t]*(?:$|[;&\n)]))");
  let cd = Regex::new(&cd).map_err(parse_error)?;
  let without_cd = cd.replace_all(&hidden, "${lead}.${end}");
  if store_path.is_match(&without_cd) {
    return Ok(shell.to_string());
  }
  // In `cd <store> && ls <named> | xargs`, the `cd` shares the pipe's command text, so it leaves the store too.
  let joined = format!(
    r"cd[ \t]+(?:{store})/?(?P<ls>[ \t]*&&[ \t]*ls(?:[ \t]+-\w+)*(?:[ \t]+{NAMED_SESSION}[^\s;&|()<>]*)+[ \t]*\|)"
  );
  let joined = Regex::new(&joined).map_err(parse_error)?;
  Ok(joined.replace_all(&hidden, "cd .${ls}").into_owned())
}

/// `shell` without its quoted spans, where no wildcard expands: a script for another program often holds `[`. A span
/// with a substitution stays, and so does every span of a text that may run a quoted string as shell.
fn unquoted(shell: &str) -> Cow<'_, str> {
  static RUNS_SHELL: OnceLock<Regex> = OnceLock::new();
  static QUOTED: OnceLock<Regex> = OnceLock::new();
  let runs = RUNS_SHELL.get_or_init(|| {
    Regex::new(r"\b(?:eval|source|sh|bash|zsh|dash|ksh)\b").expect("shell name pattern is valid")
  });
  if runs.is_match(shell) {
    return Cow::Borrowed(shell);
  }
  let quoted = QUOTED.get_or_init(|| {
    Regex::new(r#"(?s)"(?:[^"\\]|\\.)*"|'[^']*'"#).expect("quoted span pattern is valid")
  });
  quoted.replace_all(shell, |captures: &Captures<'_>| {
    let span = &captures[0];
    if span.contains("$(") || span.contains('`') { span.to_string() } else { "_".to_string() }
  })
}

/// Whether the rest of a path leaves the directory it follows.
fn climbs(rest: &str) -> bool {
  rest.split('/').any(|part| part == "..")
}

/// A relative word whose first component is an id, an id prefix or a brace list, then the rest of the word.
fn relative_session_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(r#"(^|[\s(=])((?:\{[^\s{}/]*\}|[0-9a-f-]{8,})\*?)([^\s;&|()<>"'`]*)"#)
      .expect("relative session pattern is valid")
  })
}

/// A relative word with a wildcard or a brace list in its first component, or an `ls` with no operand.
fn relative_listing_pattern() -> &'static Regex {
  static PATTERN: OnceLock<Regex> = OnceLock::new();
  PATTERN.get_or_init(|| {
    Regex::new(concat!(
      r"\bls(?:[ \t]+-[\w-]+)*[ \t]*(?:$|[;&|)\n`]|\d?>)|",
      r#"(?:^|[\s(=])(?:[*?]|\[[^\s\[\]]|\{[^\s{}]*(?:,|\.\.)"#,
      r#"|[^\s/$~'"`;&|()<>-][^\s/'"`;&|()<>]*[*?\[])"#,
    ))
    .expect("relative listing pattern is valid")
  })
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
  fn processes_over_listed_and_cd_named_sessions_pass() {
    let store = format!("{}/.charliebot/sessions", home());
    let ids = "0123abcd|4567cdef";
    let commands = [
      format!("ls -d {store}/{{0123abcd,4567cdef}}* | xargs -n1 basename"),
      format!("for f in {store}/{{0123abcd,4567cdef}}*/data/x.json; do head -1 $f; done"),
      format!("for s in $(ls {store} | grep -E '^({ids})'); do echo $s; done"),
      format!(
        "cd {}/.charliebot && for s in $(ls sessions | grep -E '^({ids})'); do echo $s; done",
        home()
      ),
      format!("ls {store} | grep -E '^0123abcd' | while read s; do basename $s; done"),
      format!("cd {store}; for r in $(ls -d 0123abcd*/data/runs/*/); do ls $r; done"),
      format!("cd {store}; head -c 9 0123abcd-*/data/runs/*/out.md"),
      format!("cd {store} && ls -d 0123abcd* | xargs -n1 basename"),
      format!(
        "cd {store}; python3 -c \"\nprint(o[n])\"; for f in $(ls 0123abcd*/data); do echo $f; done"
      ),
      // A control group's name holds `sess`, and its path is outside the store.
      "for c in /sys/fs/cgroup/a/charliebot-sess-*; do cat $c/cpu.stat; done".to_string(),
    ];
    for command in commands {
      assert!(scan_forms(&command, &home()).unwrap().is_empty(), "{command}");
    }
  }

  #[test]
  fn listings_and_cd_commands_that_reach_every_session_stay_refused() {
    let store = format!("{}/.charliebot/sessions", home());
    let commands = [
      format!("ls -d {store}/{{0123abcd,4567}}* | xargs -n1 basename"),
      format!("ls -d {store}/{{0123abcd,*}} | xargs -n1 basename"),
      format!("for s in $(ls {store} | grep -E '^(0123abcd|)'); do echo $s; done"),
      format!("for s in $(ls {store} | grep -E '^(0123|4567cdef)'); do echo $s; done"),
      format!("for s in $(ls {store} | grep -v -E '^(0123abcd)'); do echo $s; done"),
      format!("for s in $(ls {store} | grep -E '^(0123abcd)' | head); do echo $s; done"),
      format!("cd {store}; for f in */data/runs/0123abcd*; do echo $f; done"),
      format!("cd {store}; for s in $(ls -dt */ | head -60); do echo $s; done"),
      format!("cd {store} && ls | xargs -n1 basename"),
      format!("cd {store} && ls -d 0123abcd* * | xargs -n1 basename"),
      format!("cd {store} && ls -d 0123abcd* && ls | xargs -n1 cat"),
      format!("cd {store}; ls -d 0123abcd* | xargs -n1 basename; find . -exec cat {{}} \\;"),
      format!("cd {store}; ls -d 0123abcd*; grep -l x */memo.md | while read f; do cat $f; done"),
      format!("cd {store}; for f in 0123abcd*/../*/data/x; do cat $f; done"),
    ];
    for command in commands {
      assert_eq!(
        scan_forms(&command, &home()).unwrap().first(),
        Some(&ScanForm::PerFileProcess),
        "{command}"
      );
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
