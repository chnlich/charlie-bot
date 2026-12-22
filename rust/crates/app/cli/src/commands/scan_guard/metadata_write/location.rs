//! The path shapes a guarded `metadata.json` expands through. A leaf of the metadata guard: the guard and its script
//! analysis both resolve paths here, so neither imports the other.

use std::path::{Path, PathBuf};

use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::metadata_slot::METADATA_FILE_NAME;
use charliebot_core::paths;
use charliebot_core::paths::realpath;
use charliebot_store::layout::{DATA_DIR_NAME, RUNS_DIR_NAME};
use charliebot_store::run_records::RUN_TASK_SPEC_NAME;

use crate::commands::shell_lexer;

/// The paths a Bash call's directory can be, or `None` when a `cd` target could not be resolved.
pub(super) type Dir = Option<String>;

/// The refusal for one guarded `metadata.json` write, naming the file and the writers the store owns.
pub(super) const METADATA_REASON: &str = "scan-guard refuses writes to a session's or run's metadata.json outside the \
   store; change the status with `charliebot web status set` or the task tools";

/// The refusal for one guarded `task_spec.md` write: a run's pinned spec is fixed when the run is created.
pub(super) const TASK_SPEC_REASON: &str = "scan-guard refuses writes to a run's pinned task_spec.md; the run's spec is \
   fixed at creation and its close checks the recorded hash, so a change to the task goes through `charliebot session \
   send` or a new delegation";

/// The two roots a guarded path expands through: the process home for `~`/`$HOME`, and the CharlieBot home for
/// `$CHARLIEBOT_HOME`.
pub(in crate::commands::scan_guard) struct Roots {
  pub(super) home: PathBuf,
  pub(in crate::commands::scan_guard) store: PathBuf,
}

/// `text` expanded (`~`, `$HOME`, `${HOME}`, `$CHARLIEBOT_HOME`, `${CHARLIEBOT_HOME}`), joined to `dir` when relative,
/// and normalized. `None` when the text names no known path: it holds another expansion or a substitution.
pub(in crate::commands::scan_guard) fn resolve(
  text: &str,
  dir: Option<&str>,
  roots: &Roots,
) -> Option<String> {
  let expanded = expand(text, roots)?;
  let joined = if expanded.starts_with('/') { expanded } else { format!("{}/{}", dir?, expanded) };
  Some(normalize(&joined))
}

/// `text` with the known home expansions applied. `None` when another `$` or a substitution remains.
pub(super) fn expand(text: &str, roots: &Roots) -> Option<String> {
  if text.contains(shell_lexer::SUBSTITUTION) {
    return None;
  }
  let home = paths::display(&roots.home);
  let store = paths::display(&roots.store);
  let mut out = String::with_capacity(text.len());
  let mut rest = text;
  while let Some(at) = rest.find(['$', '~']) {
    out.push_str(&rest[..at]);
    rest = &rest[at..];
    if rest.starts_with('~') {
      // `~` expands only as a leading component of the path text.
      if out.is_empty() {
        out.push_str(&home);
        rest = &rest[1..];
        continue;
      }
      out.push('~');
      rest = &rest[1..];
      continue;
    }
    let (name, len) = if let Some(braced) = rest.strip_prefix("${") {
      let end = braced.find('}')?;
      (&braced[..end], end + 3)
    } else {
      let name_len = rest[1..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len() - 1);
      (&rest[1..1 + name_len], name_len + 1)
    };
    let value = match name {
      paths::HOME_ENV => home.as_str(),
      CHARLIEBOT_HOME_ENV => store.as_str(),
      _ => return None,
    };
    out.push_str(value);
    rest = &rest[len..];
  }
  out.push_str(rest);
  (!out.contains('$')).then_some(out)
}

/// `path` normalized: `.` and empty components dropped, `..` resolved lexically, `/` kept at the root.
pub(in crate::commands::scan_guard) fn normalize(path: &str) -> String {
  let absolute = path.starts_with('/');
  let mut parts: Vec<&str> = Vec::new();
  for part in path.split('/') {
    match part {
      "" | "." => {}
      ".." => {
        parts.pop();
      }
      part => parts.push(part),
    }
  }
  let joined = parts.join("/");
  if absolute { format!("/{joined}") } else { joined }
}

/// The refusal a write to `path` earns, or `None` when the path is not guarded. The guarded files are
/// `<store>/sessions/<id>/metadata.json`, `<store>/sessions/<id>/data/runs/<run>/metadata.json` and
/// `<store>/sessions/<id>/data/runs/<run>/task_spec.md`.
pub(super) fn guarded_reason(path: &str, roots: &Roots) -> Option<&'static str> {
  let resolved = realpath(Path::new(path));
  let store = realpath(&roots.store);
  let rest = resolved.strip_prefix(&store).ok()?;
  let parts: Vec<&str> = rest.iter().filter_map(|part| part.to_str()).collect();
  if parts.first() != Some(&SESSIONS_DIR_NAME) {
    return None;
  }
  let file = parts.last().copied();
  match parts.len() {
    3 if file == Some(METADATA_FILE_NAME) => Some(METADATA_REASON),
    6 if parts[2] == DATA_DIR_NAME && parts[3] == RUNS_DIR_NAME => match file {
      Some(METADATA_FILE_NAME) => Some(METADATA_REASON),
      Some(RUN_TASK_SPEC_NAME) => Some(TASK_SPEC_REASON),
      _ => None,
    },
    _ => None,
  }
}
