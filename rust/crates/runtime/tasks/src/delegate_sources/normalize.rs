use super::local_copy::{SourceCheckError, git, local_source};
use crate::task_spec_headings::is_heading;
use charliebot_core::paths;
use std::path::{Component, Path};

fn refused(entry: &str) -> SourceCheckError {
  SourceCheckError::Refused(format!("missing or unclear task spec path: {entry}"))
}

fn exists(entry: &str, repo: Option<&Path>) -> Result<bool, SourceCheckError> {
  if entry.starts_with('/') {
    return Ok(Path::new(entry).exists());
  }
  let Some(repo) = repo else { return Ok(false) };
  let (branch, path) = match entry.split_once(':') {
    Some((branch, path)) => (Some(branch), path),
    None => (None, entry),
  };
  if path.is_empty()
    || Path::new(path).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
  {
    return Ok(false);
  }
  if let Some(branch) = branch {
    let reference = format!("refs/remotes/origin/{branch}");
    return Ok(
      git(repo, &["check-ref-format", &reference])?.status.success()
        && git(repo, &["cat-file", "-e", &format!("{reference}:{path}")])?.status.success(),
    );
  }
  Ok(
    repo
      .join(path)
      .canonicalize()
      .is_ok_and(|p| repo.canonicalize().is_ok_and(|root| p.starts_with(root))),
  )
}

pub(super) fn check_relative(
  entry: &str,
  repo: Option<&Path>,
  allowed: &[&Path],
) -> Result<(), SourceCheckError> {
  if entry.contains('$') || !exists(entry, repo)? {
    return Err(refused(entry));
  }
  let repo = repo.expect("relative sources require a repository");
  let path = if entry.contains(':') { repo.to_owned() } else { repo.join(entry) };
  if paths::tmpfs_outside(&path, allowed) {
    return Err(SourceCheckError::Refused(format!("task spec source {entry} is on tmpfs")));
  }
  Ok(())
}

fn split_entry<'a>(
  entry: &'a str,
  repo: Option<&Path>,
  output: bool,
) -> Result<(&'a str, &'a str), SourceCheckError> {
  if let Some(quoted) = entry.strip_prefix('`') {
    let (path, tail) = quoted.split_once('`').ok_or_else(|| refused(entry))?;
    if path.is_empty()
      || path.trim() != path
      || !(tail.is_empty() || tail.starts_with([' ', '(', '（']))
    {
      return Err(refused(entry));
    }
    return Ok((path, tail));
  }
  if !entry.contains([' ', '(', '（']) || exists(entry, repo)? {
    return Ok((entry, ""));
  }
  for (i, ch) in entry.char_indices().rev() {
    if ch == ' ' || ch == '(' && entry.ends_with(')') || ch == '（' && entry.ends_with('）') {
      let path = entry[..i].trim_end();
      if !path.is_empty() && (exists(path, repo)? || output && !path.contains([' ', '(', '（'])) {
        return Ok((path, &entry[path.len()..]));
      }
    }
  }
  Ok((entry, ""))
}

/// Whether `note` is one parenthesized group, ASCII or full-width, from its first character to its last.
fn one_group(note: &str) -> bool {
  [('(', ')'), ('（', '）')].into_iter().any(|(open, close)| {
    let mut depth = 0;
    note.starts_with(open)
      && note.char_indices().all(|(i, ch)| {
        depth += i32::from(ch == open) - i32::from(ch == close);
        depth > 0 || i + ch.len_utf8() == note.len()
      })
      && depth == 0
  })
}

fn has_extension(word: &str) -> bool {
  word
    .trim_end_matches('.')
    .rsplit_once('.')
    .is_some_and(|(_, extension)| extension.chars().any(|c| c.is_ascii_alphabetic()))
}

/// Whether the text after `path` is surely a note, not the rest of a file name or a further path. A bare note holds no
/// `/` and no file name. After an unquoted output that does not exist yet, it also needs `path` to end in a file name
/// with an extension or a glob, or `My Report` would be read as `My`.
fn clear_note(path: &str, tail: &str, delimited: bool) -> bool {
  let note = tail.trim();
  if note.is_empty() || one_group(note) {
    return true;
  }
  let whole_name = delimited
    || Path::new(path).is_file()
    || Path::new(path)
      .file_name()
      .and_then(|name| name.to_str())
      .is_some_and(|name| has_extension(name) || name.contains('*'));
  whole_name
    && tail.starts_with(' ')
    && !note.starts_with(['=', '`'])
    && !note.contains('/')
    && !note
      .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
      .any(has_extension)
}

/// Notes live outside both lists so the close reads only paths.
pub fn normalize(
  spec: &str,
  repo: Option<&Path>,
  allowed: &[&Path],
) -> Result<String, SourceCheckError> {
  let mut text = String::new();
  let mut notes = String::new();
  let mut target = None;
  let mut sources = false;
  let mut outputs = false;
  let mut listed = false;
  for raw in spec.split_inclusive('\n') {
    let line = raw.trim_end();
    if line.starts_with("## ") {
      sources = is_heading(line, "Source Files");
      outputs = is_heading(line, "Expected Outputs");
      if sources && listed {
        return Err(refused(line));
      }
      listed |= sources;
    }
    let Some(entry) = line.trim_start().strip_prefix("- ").map(str::trim) else {
      if sources && !line.is_empty() && !is_heading(line, "Source Files") {
        return Err(refused(line));
      }
      text.push_str(raw);
      continue;
    };
    if !(sources || outputs) || entry == "(none)" || outputs && entry.starts_with("ref:") {
      text.push_str(raw);
      continue;
    }
    let unquoted = entry.strip_prefix('`').unwrap_or(entry);
    let expanded = if unquoted.starts_with("~/") {
      let absolute = paths::expanduser(unquoted);
      if !absolute.starts_with('/') {
        return Err(refused(entry));
      }
      format!("{}{absolute}", &entry[..entry.len() - unquoted.len()])
    } else {
      entry.to_owned()
    };
    let (path, tail) = split_entry(&expanded, repo.filter(|_| sources), outputs)?;
    if path.contains(['$', '`'])
      || path == "(none)"
      || outputs && path != entry && !path.starts_with('/')
      || !clear_note(path, tail, !outputs || entry.starts_with('`'))
      || outputs
        && !entry.starts_with('`')
        && !tail.is_empty()
        && (path.contains(['：', '，', '、', '；', '。'])
          || path.ends_with([',', ':', ';'])
          || path.contains(['*', '?', '[']))
    {
      return Err(refused(entry));
    }
    let mut plain = path.to_owned();
    if sources && path.starts_with('/') {
      let resolved = Path::new(path).canonicalize().map_err(|_| refused(entry))?;
      if paths::tmpfs_outside(Path::new(path), allowed) {
        return Err(SourceCheckError::Refused(format!("task spec source {entry} is on tmpfs")));
      }
      if let Some(repo) = repo
        && let Some((relative, _)) = local_source(&resolved, repo, &mut target)?
      {
        plain = relative.to_str().ok_or_else(|| refused(entry))?.to_owned();
        if plain.contains([':', '\n', '\r']) || plain.trim() != plain || plain == "(none)" {
          return Err(refused(entry));
        }
      }
    }
    if sources && !plain.starts_with('/') {
      check_relative(&plain, repo, allowed)?;
    }
    if plain == entry {
      text.push_str(raw);
    } else {
      eprintln!("delegate: {entry} -> {plain}");
      text.push_str(&format!("- {plain}\n"));
      if !tail.is_empty() {
        notes.push_str(&format!("- {plain} {}\n", tail.trim()));
      }
    }
  }
  if !listed {
    text.push_str("\n## Source Files\n- (none)\n");
  }
  if !notes.is_empty() {
    text.push_str("\n## Path Notes\n");
    text.push_str(&notes);
  }
  Ok(text)
}
