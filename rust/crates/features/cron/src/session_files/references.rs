//! The reference search: which files of the candidate sessions an open session names, or a page links. One pass over
//! the text files, finding each `sessions/<id>` path by its text. A read error other than a vanished file, or the
//! deadline, fails the whole search, so nothing moves.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::deadline::Deadline;
use charliebot_core::git::GIT_DIR_NAME;
use charliebot_core::paths::{PYCACHE_DIR_NAME, VENV_DIR_NAME};
use charliebot_store::layout;
use percent_encoding::percent_decode;
use regex::bytes::Regex;

use super::select::{Kept, KeptReason, Plan, is_open};

const TEXT_EXTENSIONS: [&str; 11] =
  ["md", "html", "json", "py", "sh", "txt", "yaml", "yml", "toml", "js", "bash"];
const DEPENDENCY_DIRS: [&str; 5] =
  ["node_modules", "target", VENV_DIR_NAME, "venv", PYCACHE_DIR_NAME];
const CHUNK_BYTES: usize = 1 << 20;
/// The longest path text read after a `sessions/<id>`.
const TAIL_BYTES: usize = 4096;
const CARRY_BYTES: usize = 2 * TAIL_BYTES;

static PAGE_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r#"(?i)(?:href|src)\s*=\s*(?:"([^"]*)"|'([^']*)')|url\(\s*['"]?([^'")]+)"#)
    .expect("valid pattern")
});

/// The paths of one candidate session that a reference can name, and those it did name. The empty path is the session
/// directory itself.
#[derive(Default)]
struct Paths {
  exists: HashSet<Vec<u8>>,
  named: HashMap<Vec<u8>, KeptReason>,
}

struct Search {
  /// The text that may stand before `sessions/`.
  roots: Vec<Vec<u8>>,
  candidates: HashMap<Vec<u8>, Paths>,
}

/// Moves every file of `plan` that a reference names into its session's kept list.
pub(super) fn keep_referenced(
  plan: &mut Plan,
  all: &[(String, PathBuf)],
  home: &Path,
  user_home: &Path,
  deadline: &Deadline,
) -> Result<()> {
  if plan.sessions.is_empty() {
    return Ok(());
  }
  let mut search = Search { roots: roots(home, user_home), candidates: HashMap::new() };
  for session in &plan.sessions {
    let paths = search.candidates.entry(session.id.as_bytes().to_vec()).or_default();
    for file in &session.files {
      for ancestor in file.rel.ancestors() {
        paths.exists.insert(ancestor.as_os_str().as_bytes().to_vec());
      }
    }
  }
  let sessions_dir = home.join(SESSIONS_DIR_NAME);
  for (_, dir) in all {
    if deadline.expired() {
      bail!("reference search incomplete: {}", deadline.stop_reason());
    }
    search.pages(dir, &sessions_dir)?;
    if is_open(dir) {
      search.open_session(dir, deadline)?;
    }
  }
  for session in &mut plan.sessions {
    let named = &search.candidates[session.id.as_bytes()].named;
    let kept = &mut session.kept;
    session.files.retain(|file| {
      let reason =
        file.rel.ancestors().find_map(|ancestor| named.get(ancestor.as_os_str().as_bytes()));
      if let Some(&reason) = reason {
        kept.push(Kept { rel: file.rel.clone(), size: file.size, reason });
      }
      reason.is_none()
    });
  }
  Ok(())
}

/// The spellings of the profile home that may precede `sessions/` in a text. A file-server link holds the absolute
/// path, so the first spelling covers it.
fn roots(home: &Path, user_home: &Path) -> Vec<Vec<u8>> {
  let mut homes = vec![home.to_path_buf()];
  if let Ok(real) = fs::canonicalize(home)
    && real != home
  {
    homes.push(real);
  }
  let mut roots = vec![b"$CHARLIEBOT_HOME/".to_vec(), b"${CHARLIEBOT_HOME}/".to_vec()];
  for home in &homes {
    roots.push([home.as_os_str().as_bytes(), b"/"].concat());
    if let Ok(relative) = home.strip_prefix(user_home) {
      for prefix in ["~/", "$HOME/", "${HOME}/"] {
        roots.push([prefix.as_bytes(), relative.as_os_str().as_bytes(), b"/"].concat());
      }
    }
  }
  roots
}

/// A vanished file is skipped; any other error fails the search.
fn present<T>(result: io::Result<T>, path: &Path) -> Result<Option<T>> {
  match result {
    Ok(value) => Ok(Some(value)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => {
      Err(error).with_context(|| format!("reference search incomplete: reading {}", path.display()))
    }
  }
}

impl Search {
  /// The links of every page of one session, relative links included.
  fn pages(&mut self, session: &Path, sessions_dir: &Path) -> Result<()> {
    let artifacts = layout::artifacts_dir(session);
    let Some(entries) = present(fs::read_dir(&artifacts), &artifacts)? else { return Ok(()) };
    for entry in entries {
      let Some(entry) = present(entry, &artifacts)? else { continue };
      let path = entry.path();
      if path.extension().is_none_or(|extension| extension != "html") {
        continue;
      }
      let Some(bytes) = present(fs::read(&path), &path)? else { continue };
      self.scan(&bytes, true, KeptReason::LinkedByPage);
      for captures in PAGE_LINK_RE.captures_iter(&bytes) {
        let link = captures.get(1).or_else(|| captures.get(2)).or_else(|| captures.get(3));
        if let Some(link) = link {
          self.relative_link(link.as_bytes(), &artifacts, sessions_dir);
        }
      }
    }
    Ok(())
  }

  fn relative_link(&mut self, link: &[u8], page_dir: &Path, sessions_dir: &Path) {
    let end = link.iter().position(|byte| matches!(byte, b'?' | b'#')).unwrap_or(link.len());
    let link = &link[..end];
    let first = link.split(|byte| *byte == b'/').next().unwrap_or_default();
    if link.is_empty() || link.starts_with(b"/") || first.contains(&b':') {
      return;
    }
    let decoded: Vec<u8> = percent_decode(link).collect();
    let mut resolved = page_dir.to_path_buf();
    for component in Path::new(OsStr::from_bytes(&decoded)).components() {
      match component {
        Component::ParentDir => {
          resolved.pop();
        }
        Component::Normal(name) => resolved.push(name),
        _ => {}
      }
    }
    let Ok(below) = resolved.strip_prefix(sessions_dir) else { return };
    let mut parts = below.components();
    let Some(id) = parts.next() else { return };
    let rest = parts.as_path().as_os_str().as_bytes().to_vec();
    if let Some(paths) = self.candidates.get_mut(id.as_os_str().as_bytes())
      && paths.exists.contains(&rest)
    {
      paths.named.insert(rest, KeptReason::LinkedByPage);
    }
  }

  /// The text files of one open session, at any depth.
  fn open_session(&mut self, session: &Path, deadline: &Deadline) -> Result<()> {
    let data = layout::data_dir(session);
    let runs = layout::runs_dir(session);
    let archives = layout::archives_dir(session);
    let mut pending = vec![session.to_path_buf()];
    while let Some(dir) = pending.pop() {
      if deadline.expired() {
        bail!("reference search incomplete: {}", deadline.stop_reason());
      }
      let Some(entries) = present(fs::read_dir(&dir), &dir)? else { continue };
      for entry in entries {
        let Some(entry) = present(entry, &dir)? else { continue };
        let path = entry.path();
        let Some(kind) = present(entry.file_type(), &path)? else { continue };
        let name = entry.file_name();
        if kind.is_dir() {
          let dependency = DEPENDENCY_DIRS.iter().chain([&GIT_DIR_NAME]).any(|skip| name == *skip);
          if !dependency && path != runs && path != archives {
            pending.push(path);
          }
          continue;
        }
        let text = path
          .extension()
          .and_then(|extension| extension.to_str())
          .is_some_and(|extension| TEXT_EXTENSIONS.contains(&extension));
        // The files directly in `data` derive from the chat log.
        if kind.is_file() && text && path.parent() != Some(data.as_path()) {
          self.file(&path)?;
        }
      }
    }
    Ok(())
  }

  fn file(&mut self, path: &Path) -> Result<()> {
    let Some(mut file) = present(File::open(path), path)? else { return Ok(()) };
    let mut buffer = Vec::new();
    loop {
      let read =
        present((&mut file).take(CHUNK_BYTES as u64).read_to_end(&mut buffer), path)?.unwrap_or(0);
      let last = read < CHUNK_BYTES;
      self.scan(&buffer, last, KeptReason::NamedByOpenSession);
      if last {
        return Ok(());
      }
      buffer.drain(..buffer.len().saturating_sub(CARRY_BYTES));
    }
  }

  /// Marks the candidate paths that `bytes` names, reading percent-encoded links too. In a chunk that is not the last,
  /// a match near the end is left for the next chunk, which starts with it.
  fn scan(&mut self, bytes: &[u8], last: bool, reason: KeptReason) {
    let limit = if last { bytes.len() } else { bytes.len().saturating_sub(TAIL_BYTES) };
    self.scan_plain(bytes, limit, reason);
    if memchr::memchr(b'%', bytes).is_some() {
      let decoded: Vec<u8> = percent_decode(bytes).collect();
      let limit = if last { decoded.len() } else { decoded.len().saturating_sub(TAIL_BYTES / 2) };
      self.scan_plain(&decoded, limit, reason);
    }
  }

  fn scan_plain(&mut self, bytes: &[u8], limit: usize, reason: KeptReason) {
    let marker = [SESSIONS_DIR_NAME.as_bytes(), b"/"].concat();
    for at in memchr::memmem::find_iter(bytes, &marker) {
      if at >= limit || !self.roots.iter().any(|root| bytes[..at].ends_with(root)) {
        continue;
      }
      let rest = &bytes[at + marker.len()..];
      let id_end = rest.iter().position(|byte| !is_word(*byte)).unwrap_or(rest.len());
      let Some(paths) = self.candidates.get_mut(&rest[..id_end]) else { continue };
      let after = &rest[id_end..];
      let tail = after.strip_prefix(b"/").unwrap_or(b"");
      let tail = &tail[..tail.len().min(TAIL_BYTES)];
      let tail = &tail[..memchr::memchr(b'\n', tail).unwrap_or(tail.len())];
      if let Some(path) = named_path(&paths.exists, tail) {
        paths.named.entry(path).or_insert(reason);
      }
    }
  }
}

/// Whether the byte continues a path component's name.
fn is_word(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte >= 0x80
}

/// The longest existing path that `tail` starts with and ends a name at. A tail that names nothing after the session
/// directory names the session directory; one that names a missing file in it names nothing.
fn named_path(exists: &HashSet<Vec<u8>>, tail: &[u8]) -> Option<Vec<u8>> {
  for end in (1..=tail.len()).rev() {
    if end == tail.len() || !is_word(tail[end]) {
      let path = &tail[..end];
      let path = path.strip_suffix(b"/").unwrap_or(path);
      if !path.is_empty() && exists.contains(path) {
        return Some(path.to_vec());
      }
    }
  }
  tail.first().is_none_or(|first| !is_word(*first) && *first != b'.').then(Vec::new)
}
