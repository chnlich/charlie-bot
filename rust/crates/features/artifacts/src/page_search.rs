//! `GET /api/artifacts/pages?q=`: the delivered pages that match a query, for the composer's page picker.
//!
//! A search lists every HTML file under the sessions' `artifacts` directories, matches and orders them by heading,
//! file name, date and session name, and only then asks `page_delivery` about the rows that can enter the answer.
//! Headings and session names are kept in memory and read again when their file changes. Nothing is stored.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::file_urls::FILE_SERVER_MOUNT;
use charliebot_compat::responses;
use charliebot_compat::routing::get_only;
use charliebot_compat::urlquote::query_value;
use charliebot_html::dom::{self, Child, Element};
use charliebot_services::FeatureContext;
use charliebot_store::layout::metadata_path;
use charliebot_store::metadata::read_metadata;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use memchr::memmem;
use serde::Serialize;

use crate::page_delivery::Deliveries;

pub(crate) const PAGE_SEARCH_PATH: &str = "/api/artifacts/pages";
const ROW_LIMIT: usize = 30;
/// Above the core count: the workers mostly wait in file system calls.
const SCAN_THREADS: usize = 16;
const ARTIFACTS_DIR: &str = "artifacts";
const HEAD_BLOCK: u64 = 16 * 1024;

/// One row of the answer.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct PageRow {
  pub(crate) path: String,
  pub(crate) title: String,
  pub(crate) session_name: String,
  /// The file's modification day in the server's local zone, `YYYY-MM-DD`.
  pub(crate) date: String,
  /// Whether a newer version of this page was delivered.
  pub(crate) older: bool,
}

/// What a memo compares to tell that a file changed.
type Stamp = (SystemTime, u64);

/// Text read from a file, by path, kept while the file's stamp holds.
#[derive(Default)]
struct Memo(Mutex<HashMap<PathBuf, (Stamp, Arc<str>)>>);

#[derive(Default)]
pub(crate) struct PageSearch {
  headings: Memo,
  names: Memo,
  deliveries: Deliveries,
  /// One index build at a time: the searches a user's typing starts would otherwise each read every new heading.
  indexing: Mutex<()>,
}

/// An artifact page on disk.
struct Page {
  session: Arc<str>,
  session_name: Arc<str>,
  /// The path relative to the session's `artifacts` directory.
  relative: String,
  path: PathBuf,
  modified: SystemTime,
  title: Arc<str>,
}

#[derive(Clone)]
struct Routes {
  features: Arc<FeatureContext>,
  search: Arc<PageSearch>,
}

pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  let state = Routes { features: Arc::clone(features), search: Arc::default() };
  Router::new().route(PAGE_SEARCH_PATH, get_only(search_pages)).with_state(state)
}

async fn search_pages(State(state): State<Routes>, RawQuery(query): RawQuery) -> Response {
  let config = match state.features.config.get() {
    Ok(config) => config,
    Err(error) => {
      return responses::internal_error(responses::CONFIG_ERROR_CLASS, error.to_string());
    }
  };
  let sessions_dir = config.sessions_dir();
  let terms = query.and_then(|query| query_value(&query, "q")).unwrap_or_default();
  let search = Arc::clone(&state.search);
  match tokio::task::spawn_blocking(move || search.run(&sessions_dir, &terms)).await {
    Ok(Ok(rows)) => match serde_json::to_value(rows) {
      Ok(body) => responses::fast_json(StatusCode::OK, &body),
      Err(error) => responses::internal_error("ValueError", error.to_string()),
    },
    Ok(Err(error)) => responses::internal_error("OSError", error.to_string()),
    Err(error) => responses::internal_error("RuntimeError", error.to_string()),
  }
}

/// A page that matches the query, before its delivery is known.
struct Candidate {
  page: usize,
  /// 0 when the title and the date hold every term, 1 when the file name is needed, 2 when the session name is.
  rank: u8,
  date: String,
}

impl PageSearch {
  /// At most `ROW_LIMIT` delivered pages that hold every term of `query`. Pages with a newer delivered version come
  /// last; within that, a match in title and date comes before one that needs the file name, then before one that
  /// needs the session name; then the newest first.
  pub(crate) fn run(&self, sessions_dir: &Path, query: &str) -> io::Result<Vec<PageRow>> {
    let pages = {
      let _indexing = self.indexing.lock().expect("the index lock is not poisoned");
      self.index(sessions_dir)?
    };
    let mut candidates = matches(&pages, query)?;
    candidates.sort_by_key(|candidate| {
      let page = &pages[candidate.page];
      (candidate.rank, Reverse(page.modified), &page.path)
    });
    self.delivered_rows(sessions_dir, &pages, &candidates)
  }

  /// Every artifact page with its heading.
  fn index(&self, sessions_dir: &Path) -> io::Result<Vec<Page>> {
    let mut sessions = Vec::new();
    for entry in fs::read_dir(sessions_dir)? {
      let entry = entry?;
      if let Ok(name) = entry.file_name().into_string() {
        sessions.push(Arc::<str>::from(name));
      }
    }
    let found = in_parallel(&sessions, |session| {
      let mut pages = Vec::new();
      let session_dir = sessions_dir.join(&**session);
      let root = session_dir.join(ARTIFACTS_DIR);
      self.collect(session, &root, &root, &mut pages)?;
      if !pages.is_empty() {
        let name = self.session_name(&session_dir)?;
        pages.iter_mut().for_each(|page| page.session_name = Arc::clone(&name));
      }
      Ok(pages)
    })?;
    Ok(found.into_iter().flatten().collect())
  }

  /// Adds the pages under `directory`. A symlink is not followed, so no file outside `root` is listed.
  fn collect(
    &self,
    session: &Arc<str>,
    root: &Path,
    directory: &Path,
    pages: &mut Vec<Page>,
  ) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
      Ok(entries) => entries,
      // A session without artifacts, or a plain file among the sessions.
      Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
        return Ok(());
      }
      Err(error) => return Err(error),
    };
    for entry in entries {
      let entry = entry?;
      let path = entry.path();
      let kind = entry.file_type()?;
      if kind.is_dir() {
        self.collect(session, root, &path, pages)?;
        continue;
      }
      let relative = path.strip_prefix(root).ok().and_then(Path::to_str);
      let Some(relative) = relative.filter(|name| kind.is_file() && name.ends_with(".html")) else {
        continue;
      };
      let Some((modified, title)) =
        self.headings.read(&path, || Ok(heading(&read_to_heading(&path)?, &path)))?
      else {
        continue;
      };
      pages.push(Page {
        session: Arc::clone(session),
        session_name: Arc::default(),
        relative: relative.to_owned(),
        path,
        modified,
        title,
      });
    }
    Ok(())
  }

  fn session_name(&self, session_dir: &Path) -> io::Result<Arc<str>> {
    let path = metadata_path(session_dir);
    let read = self.names.read(&path, || {
      let metadata =
        read_metadata(&path, "page_search_metadata_unreadable").map_err(io::Error::other)?;
      Ok(metadata.and_then(|data| data["name"].as_str().map(str::to_owned)).unwrap_or_default())
    })?;
    Ok(read.map_or_else(|| Arc::from(""), |(_, name)| name))
  }

  /// Walks the ordered candidates and keeps the delivered ones until the answer is full. Each round reads the logs
  /// of only the sessions whose next candidates can still enter it.
  fn delivered_rows(
    &self,
    sessions_dir: &Path,
    pages: &[Page],
    candidates: &[Candidate],
  ) -> io::Result<Vec<PageRow>> {
    let mut versions = HashMap::<(&str, String), Vec<(u32, &str)>>::new();
    for page in pages {
      let (family, version) = split_version(&page.relative);
      versions.entry((&page.session, family)).or_default().push((version, &page.relative));
    }
    let mut current = Vec::new();
    let mut older = Vec::new();
    let mut next = 0;
    while current.len() < ROW_LIMIT && next < candidates.len() {
      let batch = &candidates[next..candidates.len().min(next + ROW_LIMIT - current.len())];
      next += batch.len();
      // Delivery of a row's page decides whether it is listed, and delivery of a newer version where it sorts.
      let mut wanted = HashMap::<&str, HashSet<&str>>::new();
      for candidate in batch {
        let page = &pages[candidate.page];
        let (family, version) = split_version(&page.relative);
        let files = wanted.entry(&page.session).or_default();
        files.insert(&page.relative);
        files.extend(
          versions[&(&*page.session, family)]
            .iter()
            .filter(|(other, _)| *other > version)
            .map(|(_, relative)| *relative),
        );
      }
      let wanted: Vec<_> = wanted.into_iter().collect();
      let found = in_parallel(&wanted, |(session, files)| {
        let session_dir = sessions_dir.join(session);
        let link_root =
          format!("{FILE_SERVER_MOUNT}{}/", session_dir.join(ARTIFACTS_DIR).to_string_lossy());
        self.deliveries.of_session(&session_dir, &link_root, files)
      })?;
      let delivered: HashMap<&str, HashSet<String>> =
        wanted.iter().map(|(session, _)| *session).zip(found).collect();
      for candidate in batch {
        let page = &pages[candidate.page];
        let links = &delivered[&*page.session];
        if !links.contains(&page.relative) {
          continue;
        }
        let (family, version) = split_version(&page.relative);
        let is_older = versions[&(&*page.session, family)]
          .iter()
          .any(|(other, relative)| *other > version && links.contains(*relative));
        let row = PageRow {
          path: page.path.to_string_lossy().into_owned(),
          title: page.title.to_string(),
          session_name: page.session_name.to_string(),
          date: candidate.date.clone(),
          older: is_older,
        };
        if is_older { &mut older } else { &mut current }.push(row);
      }
    }
    current.extend(older);
    current.truncate(ROW_LIMIT);
    Ok(current)
  }
}

fn matches(pages: &[Page], query: &str) -> io::Result<Vec<Candidate>> {
  let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
  let zone = TimeZone::system();
  let mut candidates = Vec::new();
  for (index, page) in pages.iter().enumerate() {
    let date = Timestamp::try_from(page.modified)
      .map_err(io::Error::other)?
      .to_zoned(zone.clone())
      .date()
      .to_string();
    let title = page.title.to_lowercase();
    let file = file_name(&page.path).to_lowercase();
    let session_name = page.session_name.to_lowercase();
    let mut rank = 0;
    let matched = terms.iter().all(|term| {
      let needs = if title.contains(term) || date.contains(term) {
        0
      } else if file.contains(term) {
        1
      } else if session_name.contains(term) {
        2
      } else {
        return false;
      };
      rank = rank.max(needs);
      true
    });
    if matched {
      candidates.push(Candidate { page: index, rank, date });
    }
  }
  Ok(candidates)
}

impl Memo {
  /// The file's modification time and the text `load` takes from it, or `None` when the file is gone.
  fn read(
    &self,
    path: &Path,
    load: impl FnOnce() -> io::Result<String>,
  ) -> io::Result<Option<(SystemTime, Arc<str>)>> {
    let gone = |error: io::Error| {
      if error.kind() == ErrorKind::NotFound { Ok(None) } else { Err(error) }
    };
    let meta = match fs::metadata(path) {
      Ok(meta) => meta,
      Err(error) => return gone(error),
    };
    let stamp = (meta.modified()?, meta.len());
    let held = self.0.lock().expect("the memo lock is not poisoned").get(path).cloned();
    if let Some((_, text)) = held.filter(|(held, _)| *held == stamp) {
      return Ok(Some((stamp.0, text)));
    }
    let text = match load() {
      Ok(text) => Arc::<str>::from(text),
      Err(error) => return gone(error),
    };
    self
      .0
      .lock()
      .expect("the memo lock is not poisoned")
      .insert(path.to_path_buf(), (stamp, Arc::clone(&text)));
    Ok(Some((stamp.0, text)))
  }
}

/// `work` over `items` on up to `SCAN_THREADS` threads, with the results in the items' order. Each thread takes the
/// next item when it finishes one, so one large log does not hold back the items behind it.
fn in_parallel<T: Sync, R: Send>(
  items: &[T],
  work: impl Fn(&T) -> io::Result<R> + Sync,
) -> io::Result<Vec<R>> {
  let next = AtomicUsize::new(0);
  let worker = || {
    let mut done = Vec::new();
    loop {
      let index = next.fetch_add(1, Ordering::Relaxed);
      let Some(item) = items.get(index) else { return Ok::<_, io::Error>(done) };
      done.push((index, work(item)?));
    }
  };
  let mut results = std::thread::scope(|scope| {
    let workers: Vec<_> = (0..items.len().min(SCAN_THREADS)).map(|_| scope.spawn(worker)).collect();
    let mut results = Vec::with_capacity(items.len());
    for worker in workers {
      results.extend(worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?);
    }
    Ok::<_, io::Error>(results)
  })?;
  results.sort_unstable_by_key(|(index, _)| *index);
  Ok(results.into_iter().map(|(_, result)| result).collect())
}

/// The page's bytes up to the end of its first `h1` in the body, or all of them when it has none.
fn read_to_heading(path: &Path) -> io::Result<Vec<u8>> {
  let mut file = File::open(path)?;
  let mut source = Vec::new();
  loop {
    let read = (&mut file).take(HEAD_BLOCK).read_to_end(&mut source)?;
    let body = memmem::find(&source, b"<body");
    if read == 0 || body.is_some_and(|body| memmem::find(&source[body..], b"</h1>").is_some()) {
      return Ok(source);
    }
  }
}

fn file_name(path: &Path) -> &str {
  path.file_name().and_then(|name| name.to_str()).unwrap_or_default()
}

/// A page's name without its `_v<n>` mark, and `n`; a name without the mark is version 1. Another language's page
/// keeps its own name part, so it is another page.
fn split_version(relative: &str) -> (String, u32) {
  for (at, mark) in relative.rmatch_indices("_v") {
    let rest = &relative[at + mark.len()..];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if rest[digits..].starts_with(['_', '.'])
      && let Ok(version) = rest[..digits].parse()
    {
      return (format!("{}{}", &relative[..at], &rest[digits..]), version);
    }
  }
  (relative.to_owned(), 1)
}

/// The text of the page's first `h1` in the body without its genre badge, or the file name when there is none.
fn heading(source: &[u8], path: &Path) -> String {
  let source = String::from_utf8_lossy(source);
  let body = &source[source.find("<body").unwrap_or(0)..];
  let title = body
    .match_indices("<h1")
    .find(|(at, tag)| {
      body[at + tag.len()..].starts_with(|c: char| c == '>' || c.is_ascii_whitespace())
    })
    .and_then(|(at, _)| {
      let end = body[at..].find("</h1>")?;
      let nodes = dom::parse_dom(&body[at..at + end]).ok()?;
      let mut text = String::new();
      title_text(&nodes, 0, &mut text);
      Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
    })
    .filter(|title| !title.is_empty());
  title.unwrap_or_else(|| file_name(path).to_owned())
}

/// The text below `element`, leaving out the `span.status` badge.
fn title_text(nodes: &[Element], element: usize, output: &mut String) {
  for child in &nodes[element].children {
    match child {
      Child::Element(child) => {
        let node = &nodes[*child];
        if !(node.tag == "span" && node.classes.contains("status")) {
          title_text(nodes, *child, output);
        }
      }
      Child::Text(text) => output.push_str(text),
    }
  }
}

#[cfg(test)]
#[path = "page_search_tests.rs"]
mod tests;
