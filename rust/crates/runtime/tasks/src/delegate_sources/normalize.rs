use super::local_copy::{
  SourceCheckError, git, git_objects, git_remote, local_source, output_text,
};
use crate::expected_outputs;
use crate::fetch_retry::{FETCH_RETRY_PAUSE, retry_contended_fetch};
use crate::task_spec_headings::{SOURCE_FILES, is_heading};
use charliebot_core::git::{
  REMOTE_NAME, heads_ref, object_exists_args, remote_url_key, strip_remote_ref,
};
use charliebot_core::paths;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};
use std::time::Duration;

fn refused(entry: &str) -> SourceCheckError {
  SourceCheckError::Refused(format!("missing or unclear task spec path: {entry}"))
}

fn mismatch(entry: &str, base: &str) -> SourceCheckError {
  SourceCheckError::Refused(format!(
    "task spec source {entry} differs from or is missing on {base}. Push it and use \
    <branch>:<path>, or copy it outside the repository and name that copy."
  ))
}

/// The remote reads one source list makes, each branch once: the task base's reference and the
/// tracking ref of every `<branch>:<path>` entry. The worker refreshes its tracking ref before
/// checkout, so the cached tracking ref can already be stale when the author delegates; a
/// fetch brings a stale `refs/remotes/origin/<branch>` to origin's tip before the check reads it.
pub struct Refs {
  base: Option<String>,
  /// Origin's tip of the task base branch, when the list made the check read it.
  pub(super) base_tip: Option<String>,
  held: HashMap<String, Option<String>>,
  /// The bound of each remote call the check makes.
  remote_limit: Duration,
}

impl Default for Refs {
  fn default() -> Self {
    Self {
      base: None,
      base_tip: None,
      held: HashMap::new(),
      remote_limit: crate::git::subprocess_git_remote_attempt_timeout(),
    }
  }
}

impl Refs {
  /// The reference a repo-relative entry reads: the task base's, resolved once per source list.
  fn base(&mut self, repo: &Path, base: &str) -> Result<String, SourceCheckError> {
    if let Some(reference) = &self.base {
      return Ok(reference.clone());
    }
    let base = base.trim();
    let reference = if crate::git::is_full_sha(base) {
      base.to_owned()
    } else {
      let explicit = strip_remote_ref(base);
      let branch = explicit.unwrap_or(base);
      self.base_tip = self.origin_tip(repo, branch)?;
      if self.base_tip.is_some() {
        crate::git::origin_tracking_ref(branch)
      } else if explicit.is_some() {
        return Err(SourceCheckError::Refused(format!("missing base branch {base}")));
      } else {
        heads_ref(branch)
      }
    };
    self.base = Some(reference.clone());
    Ok(reference)
  }

  /// The tracking ref a `<branch>:<path>` entry reads, its branch fetched first so a branch
  /// pushed a moment ago passes.
  fn branch(&mut self, repo: &Path, branch: &str) -> Result<String, SourceCheckError> {
    let branch = strip_remote_ref(branch).unwrap_or(branch);
    if self.origin_tip(repo, branch)?.is_none()
      && git(repo, &["config", "--get", &remote_url_key()])?.status.success()
    {
      return Err(SourceCheckError::Refused(format!("missing source branch origin/{branch}")));
    }
    Ok(crate::git::origin_tracking_ref(branch))
  }

  /// Origin's tip of `refs/heads/<branch>`, with the tracking ref brought to it first, or `None`
  /// when origin does not hold the branch. Probed once per branch per source list.
  fn origin_tip(&mut self, repo: &Path, branch: &str) -> Result<Option<String>, SourceCheckError> {
    if let Some(tip) = self.held.get(branch) {
      return Ok(tip.clone());
    }
    let tip = fetch_branch(repo, branch, self.remote_limit, FETCH_RETRY_PAUSE)?;
    self.held.insert(branch.to_owned(), tip.clone());
    Ok(tip)
  }
}

/// `git ls-remote origin refs/heads/<branch>` then, when the tracking ref is not at the listed tip,
/// `git fetch origin +refs/heads/<branch>:refs/remotes/origin/<branch>`: the tracking ref reads
/// origin's tip, not a possibly stale cache. Each remote call ends within `limit`, its process
/// group killed at the bound. A fetch that finds the tracking ref contended is tried again after
/// `pause`. `Ok(Some(tip))` says origin holds the branch at `tip`;
/// `Ok(None)` says no origin is configured or origin lists no such branch, and the tracking
/// ref keeps what the repository already had. A git failure is the command's error, never a
/// refusal of the entry.
pub(super) fn fetch_branch(
  repo: &Path,
  branch: &str,
  limit: Duration,
  pause: Duration,
) -> Result<Option<String>, SourceCheckError> {
  let configured = git(repo, &["config", "--get", &remote_url_key()])?;
  match configured.status.code() {
    Some(0) => {}
    Some(1) => return Ok(None),
    _ => {
      return Err(SourceCheckError::Failed(format!(
        "read git origin: {}",
        output_text(&configured.stderr)?
      )));
    }
  }
  let head = heads_ref(branch);
  let listed = git_remote(repo, &["ls-remote", REMOTE_NAME, &head], limit)?;
  if !listed.status.success() {
    return Err(SourceCheckError::Failed(output_text(&listed.stderr)?.to_owned()));
  }
  let Some(tip) = crate::git::ls_remote_ref_sha(output_text(&listed.stdout)?, &head) else {
    return Ok(None);
  };
  let tracking = crate::git::origin_tracking_ref(branch);
  // A fetch costs a second round trip and its negotiation, even when it brings nothing.
  let held = git(repo, &["rev-parse", "--verify", "--quiet", &tracking])?;
  if held.status.success() && output_text(&held.stdout)? == tip {
    return Ok(Some(tip));
  }
  let refspec = format!("+{head}:{tracking}");
  let fetched =
    retry_contended_fetch(pause, || git_remote(repo, &["fetch", REMOTE_NAME, &refspec], limit))?;
  if !fetched.status.success() {
    return Err(SourceCheckError::Failed(output_text(&fetched.stderr)?.to_owned()));
  }
  Ok(Some(tip))
}

fn base_label(base: &str, reference: &str) -> String {
  if reference == heads_ref(base)
    || crate::git::is_full_sha(base)
    || strip_remote_ref(base).is_some()
  {
    base.to_owned()
  } else {
    charliebot_core::git::remote_ref(base)
  }
}

pub(super) fn check_relative(
  cache: &mut Refs,
  entry: &str,
  repo: Option<(&Path, &str)>,
  allowed: &[&Path],
) -> Result<(), SourceCheckError> {
  let (repo, base) = repo.ok_or_else(|| refused(entry))?;
  let (reference, path) = match entry.split_once(':') {
    Some((branch, path)) => (cache.branch(repo, branch)?, path),
    None => (cache.base(repo, base)?, entry),
  };
  if entry.contains('$')
    || path.is_empty()
    || Path::new(path).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    || (entry.contains(':') || reference.starts_with(charliebot_core::git::HEADS_REF_PREFIX))
      && !charliebot_core::git::ref_name_is_valid(&reference)
        .map_err(|error| SourceCheckError::Failed(format!("check ref name {reference}: {error}")))?
  {
    return Err(refused(entry));
  }
  let name = Path::new(path)
    .components()
    .filter_map(|c| match c {
      Component::Normal(name) => name.to_str(),
      _ => None,
    })
    .collect::<Vec<_>>()
    .join("/");
  if !git_objects(repo, &object_exists_args(&format!("{reference}:{name}")))?.status.success() {
    return Err(if entry.contains(':') {
      refused(entry)
    } else {
      mismatch(entry, &base_label(base, &reference))
    });
  }
  if paths::tmpfs_outside(repo, allowed) {
    return Err(SourceCheckError::Refused(format!("task spec source {entry} is on tmpfs")));
  }
  Ok(())
}

fn strip_current_dir(mut path: &str) -> &str {
  while let Some(rest) = path.strip_prefix("./") {
    path = rest.trim_start_matches('/');
  }
  path
}

fn split_entry<'a>(
  cache: &mut Refs,
  entry: &'a str,
  repo: Option<(&Path, &str)>,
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
  if !entry.contains([' ', '(', '（']) {
    return Ok((entry, ""));
  }
  // Try every note boundary against one listing, even when a note has many words.
  let listing = if let Some((repo, base)) = repo.filter(|_| !entry.starts_with('/')) {
    let reference = match entry.split_once(':') {
      Some((branch, _)) if !branch.contains([' ', '(', '（']) => cache.branch(repo, branch)?,
      _ => cache.base(repo, base)?,
    };
    git_objects(repo, &["ls-tree", "-rtz", "--name-only", &reference])?.stdout
  } else {
    Vec::new()
  };
  let exists = |candidate: &str| {
    if candidate.starts_with('/') {
      return Path::new(candidate).exists();
    }
    let path = candidate.split_once(':').map_or(candidate, |(_, path)| path);
    // A tracked path never holds a `.` component, so a leading `./` of the entry is dropped
    // before the listing compare.
    let path = Path::new(strip_current_dir(path));
    listing
      .split(|&b| b == 0)
      .any(|name| !name.is_empty() && Path::new(OsStr::from_bytes(name)) == path)
  };
  if exists(entry) {
    return Ok((entry, ""));
  }
  for (i, ch) in entry.char_indices().rev() {
    if ch == ' ' || ch == '(' && entry.ends_with(')') || ch == '（' && entry.ends_with('）') {
      let path = entry[..i].trim_end();
      if !path.is_empty() && (exists(path) || output && !path.contains([' ', '(', '（'])) {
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
pub(super) fn rewrite(
  spec: &str,
  repo: Option<(&Path, &str)>,
  allowed: &[&Path],
  cache: &mut Refs,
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
      sources = is_heading(line, SOURCE_FILES);
      outputs = is_heading(line, "Expected Outputs");
      if sources && listed {
        return Err(refused(line));
      }
      listed |= sources;
    }
    let Some(entry) = line.trim_start().strip_prefix("- ").map(str::trim) else {
      if sources && !line.is_empty() && !is_heading(line, SOURCE_FILES) {
        return Err(refused(line));
      }
      text.push_str(raw);
      continue;
    };
    if !(sources || outputs)
      || entry == "(none)"
      || outputs && expected_outputs::git_reference(entry).is_some()
    {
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
    let (path, tail) = split_entry(cache, &expanded, repo.filter(|_| sources), outputs)?;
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
    let mut plain = if sources && path.contains(':') {
      strip_remote_ref(path).unwrap_or(path).to_owned()
    } else if sources {
      // A leading `./` names the same tracked path; the spec keeps the plain form.
      strip_current_dir(path).to_owned()
    } else {
      path.to_owned()
    };
    if sources && path.starts_with('/') {
      let resolved = Path::new(path).canonicalize().map_err(|_| refused(entry))?;
      if paths::tmpfs_outside(Path::new(path), allowed) {
        return Err(SourceCheckError::Refused(format!("task spec source {entry} is on tmpfs")));
      }
      if let Some((repo, base)) = repo
        && let Some((relative, root)) = local_source(&resolved, repo, &mut target)?
      {
        plain = relative.to_str().ok_or_else(|| refused(entry))?.to_owned();
        if plain.contains([':', '\n', '\r']) || plain.trim() != plain || plain == "(none)" {
          return Err(refused(entry));
        }
        let reference = cache.base(repo, base)?;
        if !super::content::matches_base(repo, &reference, &root, &plain)? {
          return Err(mismatch(path, &base_label(base, &reference)));
        }
      }
    }
    if sources && !plain.starts_with('/') {
      check_relative(cache, &plain, repo, allowed)?;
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
