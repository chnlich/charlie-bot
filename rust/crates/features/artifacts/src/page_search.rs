//! `GET /api/artifacts/pages?q=`: the delivered pages that match a query, for the composer's page picker.
//!
//! A search asks the store for the sessions that can hold pages ([`Store::artifact_page_sessions`]), then for each
//! session's delivered page links ([`Store::linked_pages`]), and resolves those links under the session's
//! `artifacts` directory without following a symlink, so a search opens only pages their own session delivered.
//! Matches and order come from heading, file name, date and session name; headings and session names are kept in
//! memory and read again when their file changes. A query with words reads them for every page; the list before
//! typing only for its rows. A read-ahead fills both after the first session list, then runs the list before
//! typing once, so the store holds those sessions' links. A request whose client went away cancels the blocking
//! search. Nothing is stored.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::Builder;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use charliebot_compat::responses;
use charliebot_compat::routing::get_only;
use charliebot_compat::urlquote::query_value;
use charliebot_core::io_ledger;
use charliebot_html::heading_text;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::{Phase, Service, ServiceContext};
use charliebot_store::Store;
use charliebot_store::layout::{artifacts_dir, metadata_path};
use charliebot_store::metadata::read_metadata;
use futures_util::future::BoxFuture;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use memchr::memmem;
use serde::Serialize;

pub(crate) const PAGE_SEARCH_PATH: &str = "/api/artifacts/pages";
const ROW_LIMIT: usize = 30;
/// Above the core count: the workers mostly wait in file system calls.
const SCAN_THREADS: usize = 16;
/// Few readers: the read-ahead runs while the server serves.
const READ_AHEAD_THREADS: usize = 4;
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
  /// One index build at a time: the searches a user's typing starts would otherwise each read every new heading.
  indexing: Mutex<()>,
}

/// An artifact page on disk.
struct Page {
  session: Arc<str>,
  /// The path relative to the session's `artifacts` directory.
  relative: String,
  path: PathBuf,
  stamp: Stamp,
  /// `None` until the search needs them.
  texts: Option<Texts>,
}

/// The text of a page that takes a file read.
#[derive(Clone)]
struct Texts {
  title: Arc<str>,
  session_name: Arc<str>,
}

#[derive(Clone)]
struct Routes {
  features: Arc<FeatureContext>,
  search: Arc<PageSearch>,
}

pub(crate) fn routes(features: &Arc<FeatureContext>, search: &Arc<PageSearch>) -> Router {
  let state = Routes { features: Arc::clone(features), search: Arc::clone(search) };
  Router::new().route(PAGE_SEARCH_PATH, get_only(search_pages)).with_state(state)
}

/// Reads every delivered page's heading and session name after the first session list, so the first search with
/// words finds them in memory, then asks for the list before typing, so the first opening finds its sessions' links
/// in the store. It holds no lock of the search that a search waits on.
pub(crate) struct ReadAhead(pub(crate) Arc<PageSearch>);

impl Service for ReadAhead {
  fn name(&self) -> &'static str {
    "page_search_read_ahead"
  }

  fn phase(&self) -> Phase {
    Phase::Ready
  }

  fn start<'a>(&'a self, ctx: ServiceContext) -> BoxFuture<'a, anyhow::Result<()>> {
    let search = Arc::clone(&self.0);
    let features = Arc::clone(&ctx.features);
    Box::pin(async move {
      tokio::spawn(async move {
        if !features.services.wait_deferred_reads().await {
          return;
        }
        let store = Arc::clone(&features.store);
        let spawned = Builder::new().name("page-read-ahead".to_owned()).spawn(move || {
          io_ledger::measured("page_read_ahead", || {
            if let Err(error) = search.read_ahead(&store) {
              tracing::warn!(%error, "page_search_read_ahead_failed");
            }
          });
        });
        if let Err(error) = spawned {
          tracing::warn!(%error, "page_search_read_ahead_failed");
        }
      });
      Ok(())
    })
  }

  fn stop<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async { Ok(()) })
  }
}

/// Flips the search's cancellation flag when the handler's future ends, so the blocking search of a request whose
/// client went away stops instead of running to completion.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
  fn drop(&mut self) {
    self.0.store(true, Ordering::Relaxed);
  }
}

async fn search_pages(State(state): State<Routes>, RawQuery(query): RawQuery) -> Response {
  let terms = query.and_then(|query| query_value(&query, "q")).unwrap_or_default();
  let search = Arc::clone(&state.search);
  let store = Arc::clone(&state.features.store);
  let cancelled = Arc::new(AtomicBool::new(false));
  let _cancel = CancelOnDrop(Arc::clone(&cancelled));
  match tokio::task::spawn_blocking(move || search.run(&store, &terms, &cancelled)).await {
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
  pub(crate) fn run(
    &self,
    store: &Store,
    query: &str,
    cancelled: &AtomicBool,
  ) -> io::Result<Vec<PageRow>> {
    if is_cancelled(cancelled) {
      return Err(cancelled_error());
    }
    let sessions_dir = store.config().sessions_dir();
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let sessions = self.pages(store, &sessions_dir, SCAN_THREADS, cancelled)?;
    self.rows(store, &sessions_dir, sessions, &terms, SCAN_THREADS, cancelled)
  }

  /// The delivered pages of the sessions the store's index names, listed fresh on every search: each session's
  /// delivered links resolve under its `artifacts` directory, so a search opens no other file.
  fn pages(
    &self,
    store: &Store,
    sessions_dir: &Path,
    threads: usize,
    cancelled: &AtomicBool,
  ) -> io::Result<Vec<Vec<Page>>> {
    let sessions = store.artifact_page_sessions().map_err(io::Error::other)?;
    in_parallel(&sessions, threads, cancelled, |session| {
      let links = store.linked_pages(session).map_err(io::Error::other)?;
      let root = artifacts_dir(&sessions_dir.join(&**session));
      let mut pages = Vec::with_capacity(links.len());
      let mut seen = HashSet::with_capacity(links.len());
      for relative in links.iter() {
        if is_cancelled(cancelled) {
          return Err(cancelled_error());
        }
        let Some(page) = delivered_page(session, &root, relative)? else { continue };
        // Two spellings of one link resolve to one file; the directory walk listed it once.
        if seen.insert(page.relative.clone()) {
          pages.push(page);
        }
      }
      Ok(pages)
    })
  }

  /// The answer over `sessions`: texts for a query with words, then matches, order and delivery.
  fn rows(
    &self,
    store: &Store,
    sessions_dir: &Path,
    sessions: Vec<Vec<Page>>,
    terms: &[String],
    threads: usize,
    cancelled: &AtomicBool,
  ) -> io::Result<Vec<PageRow>> {
    let mut sessions = sessions;
    if !terms.is_empty() {
      let _indexing = self.indexing_lock(cancelled)?;
      sessions = self.with_texts(sessions_dir, sessions, threads, cancelled)?;
    }
    if is_cancelled(cancelled) {
      return Err(cancelled_error());
    }
    let pages: Vec<Page> = sessions.into_iter().flatten().collect();
    let mut candidates = matches(&pages, terms)?;
    candidates.sort_by_key(|candidate| {
      let page = &pages[candidate.page];
      (candidate.rank, Reverse(page.stamp.0), &page.path)
    });
    self.delivered_rows(store, sessions_dir, &pages, &candidates, threads, cancelled)
  }

  /// The index lock for a search, or the cancelled error when its request ends while it waits. The wait polls so
  /// a cancelled search never queues behind the index build another search runs.
  fn indexing_lock(&self, cancelled: &AtomicBool) -> io::Result<MutexGuard<'_, ()>> {
    loop {
      if is_cancelled(cancelled) {
        return Err(cancelled_error());
      }
      match self.indexing.try_lock() {
        Ok(guard) => return Ok(guard),
        Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
      }
    }
  }

  fn read_ahead(&self, store: &Store) -> io::Result<()> {
    let cancelled = AtomicBool::new(false);
    let sessions_dir = store.config().sessions_dir();
    let sessions = self.pages(store, &sessions_dir, READ_AHEAD_THREADS, &cancelled)?;
    let sessions = self.with_texts(&sessions_dir, sessions, READ_AHEAD_THREADS, &cancelled)?;
    self.rows(store, &sessions_dir, sessions, &[], READ_AHEAD_THREADS, &cancelled)?;
    Ok(())
  }

  /// The pages with their texts, without the ones that are gone.
  fn with_texts(
    &self,
    sessions_dir: &Path,
    sessions: Vec<Vec<Page>>,
    threads: usize,
    cancelled: &AtomicBool,
  ) -> io::Result<Vec<Vec<Page>>> {
    let texts = in_parallel(&sessions, threads, cancelled, |pages| {
      let Some(first) = pages.first() else { return Ok(Vec::new()) };
      let session_name = self.session_name(&sessions_dir.join(&*first.session))?;
      pages
        .iter()
        .map(|page| {
          if is_cancelled(cancelled) {
            return Err(cancelled_error());
          }
          self.texts(page, &session_name)
        })
        .collect::<io::Result<Vec<_>>>()
    })?;
    Ok(
      sessions
        .into_iter()
        .zip(texts)
        .map(|(pages, texts)| {
          pages
            .into_iter()
            .zip(texts)
            .filter_map(|(page, texts)| Some(Page { texts: Some(texts?), ..page }))
            .collect()
        })
        .collect(),
    )
  }

  /// The page's texts, or `None` when the page is gone.
  fn texts(&self, page: &Page, session_name: &Arc<str>) -> io::Result<Option<Texts>> {
    let title = self.headings.read(&page.path, page.stamp, || {
      let bytes = read_to_heading(&page.path)?;
      let source = String::from_utf8_lossy(&bytes);
      Ok(heading_text(&source).unwrap_or_else(|| file_name(&page.path).to_owned()))
    })?;
    Ok(title.map(|title| Texts { title, session_name: Arc::clone(session_name) }))
  }

  fn session_name(&self, session_dir: &Path) -> io::Result<Arc<str>> {
    let path = metadata_path(session_dir);
    let Some(stamp) = stamp_of(fs::metadata(&path))? else { return Ok(Arc::from("")) };
    let name = self.names.read(&path, stamp, || {
      let metadata =
        read_metadata(&path, "page_search_metadata_unreadable").map_err(io::Error::other)?;
      Ok(metadata.and_then(|data| data["name"].as_str().map(str::to_owned)).unwrap_or_default())
    })?;
    Ok(name.unwrap_or_else(|| Arc::from("")))
  }

  /// Walks the ordered candidates and keeps the delivered ones until the answer is full. Each round asks about only
  /// the sessions whose next candidates can still enter it.
  fn delivered_rows(
    &self,
    store: &Store,
    sessions_dir: &Path,
    pages: &[Page],
    candidates: &[Candidate],
    threads: usize,
    cancelled: &AtomicBool,
  ) -> io::Result<Vec<PageRow>> {
    let mut versions = HashMap::<(&str, String), Vec<(u32, &str)>>::new();
    for page in pages {
      let (family, version) = split_version(&page.relative);
      versions.entry((&page.session, family)).or_default().push((version, &page.relative));
    }
    let mut delivered = HashMap::<&str, Arc<BTreeSet<String>>>::new();
    let mut current = Vec::new();
    let mut older = Vec::new();
    let mut next = 0;
    while current.len() < ROW_LIMIT && next < candidates.len() {
      if is_cancelled(cancelled) {
        return Err(cancelled_error());
      }
      let batch = &candidates[next..candidates.len().min(next + ROW_LIMIT - current.len())];
      next += batch.len();
      let mut wanted: Vec<&str> =
        batch.iter().map(|candidate| &*pages[candidate.page].session).collect();
      wanted.sort_unstable();
      wanted.dedup();
      wanted.retain(|session| !delivered.contains_key(session));
      let found = in_parallel(&wanted, threads, cancelled, |session| {
        store.linked_pages(session).map_err(io::Error::other)
      })?;
      delivered.extend(wanted.into_iter().zip(found));
      let listed: Vec<&Candidate> = batch
        .iter()
        .filter(|candidate| {
          let page = &pages[candidate.page];
          delivered[&*page.session].contains(&page.relative)
        })
        .collect();
      let texts = in_parallel(&listed, threads, cancelled, |candidate| {
        let page = &pages[candidate.page];
        match &page.texts {
          Some(texts) => Ok(Some(texts.clone())),
          None => self.texts(page, &self.session_name(&sessions_dir.join(&*page.session))?),
        }
      })?;
      for (candidate, texts) in listed.into_iter().zip(texts) {
        let Some(texts) = texts else { continue };
        let page = &pages[candidate.page];
        let links = &delivered[&*page.session];
        let (family, version) = split_version(&page.relative);
        let is_older = versions[&(&*page.session, family)]
          .iter()
          .any(|(other, relative)| *other > version && links.contains(*relative));
        let row = PageRow {
          path: page.path.to_string_lossy().into_owned(),
          title: texts.title.to_string(),
          session_name: texts.session_name.to_string(),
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

/// The page a delivered link names under the session's `artifacts` directory, or `None` when the link does not
/// resolve to a real page file inside it. Each component is checked without following a symlink, so a link cannot
/// name a file outside the directory or through a link of its own.
fn delivered_page(session: &Arc<str>, root: &Path, relative: &str) -> io::Result<Option<Page>> {
  let link = Path::new(relative);
  let plain = relative.ends_with(".html")
    && link.components().all(|component| matches!(component, Component::Normal(_)));
  if !plain {
    return Ok(None);
  }
  let mut path = root.to_path_buf();
  let parts: Vec<Component> = link.components().collect();
  for (index, component) in parts.iter().enumerate() {
    path.push(component.as_os_str());
    let metadata = match fs::symlink_metadata(&path) {
      Ok(metadata) => metadata,
      // A name the file system cannot hold lists nothing, as a walked directory never produced it.
      Err(error)
        if matches!(
          error.kind(),
          ErrorKind::NotFound
            | ErrorKind::NotADirectory
            | ErrorKind::InvalidInput
            | ErrorKind::InvalidFilename
        ) =>
      {
        return Ok(None);
      }
      Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
      return Ok(None);
    }
    if index + 1 == parts.len() {
      if !metadata.is_file() {
        return Ok(None);
      }
      let name = path.strip_prefix(root).ok().and_then(Path::to_str);
      let Some(name) = name else { return Ok(None) };
      let stamp = (metadata.modified()?, metadata.len());
      return Ok(Some(Page {
        session: Arc::clone(session),
        relative: name.to_owned(),
        path,
        stamp,
        texts: None,
      }));
    }
    if !metadata.is_dir() {
      return Ok(None);
    }
  }
  Ok(None)
}

/// Whether the request that asked for the search ended before its answer was sent.
fn is_cancelled(cancelled: &AtomicBool) -> bool {
  cancelled.load(Ordering::Relaxed)
}

/// The error a cancelled search returns; its request is gone, so no answer reads it.
fn cancelled_error() -> io::Error {
  io::Error::new(ErrorKind::Interrupted, "the page search was cancelled")
}

/// The stamp a file's metadata gives, or `None` when the file is gone.
fn stamp_of(metadata: io::Result<Metadata>) -> io::Result<Option<Stamp>> {
  match metadata {
    Ok(metadata) => Ok(Some((metadata.modified()?, metadata.len()))),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(error),
  }
}

fn matches(pages: &[Page], terms: &[String]) -> io::Result<Vec<Candidate>> {
  let zone = TimeZone::system();
  let mut candidates = Vec::new();
  for (index, page) in pages.iter().enumerate() {
    let date = Timestamp::try_from(page.stamp.0)
      .map_err(io::Error::other)?
      .to_zoned(zone.clone())
      .date()
      .to_string();
    let lowered = page.texts.as_ref().map(|texts| {
      (
        texts.title.to_lowercase(),
        file_name(&page.path).to_lowercase(),
        texts.session_name.to_lowercase(),
      )
    });
    let mut rank = 0;
    let matched = terms.iter().all(|term| {
      let (title, file, session_name) =
        lowered.as_ref().expect("a query with words reads every page's texts");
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
  /// The text `load` takes from the file at `path` with `stamp`, or `None` when the file is gone.
  fn read(
    &self,
    path: &Path,
    stamp: Stamp,
    load: impl FnOnce() -> io::Result<String>,
  ) -> io::Result<Option<Arc<str>>> {
    let held = self.0.lock().expect("the memo lock is not poisoned").get(path).cloned();
    if let Some((_, text)) = held.filter(|(held, _)| *held == stamp) {
      return Ok(Some(text));
    }
    let text = match load() {
      Ok(text) => Arc::<str>::from(text),
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(error),
    };
    self
      .0
      .lock()
      .expect("the memo lock is not poisoned")
      .insert(path.to_path_buf(), (stamp, Arc::clone(&text)));
    Ok(Some(text))
  }
}

/// `work` over `items` on up to `threads` threads, with the results in the items' order. Each thread takes the next
/// item when it finishes one, so one slow read does not hold back the items behind it. A cancelled search stops
/// pulling items and fails.
fn in_parallel<T: Sync, R: Send>(
  items: &[T],
  threads: usize,
  cancelled: &AtomicBool,
  work: impl Fn(&T) -> io::Result<R> + Sync,
) -> io::Result<Vec<R>> {
  let next = AtomicUsize::new(0);
  let category = io_ledger::current();
  let worker = || {
    let mut done = Vec::new();
    loop {
      if is_cancelled(cancelled) {
        return Err(cancelled_error());
      }
      let index = next.fetch_add(1, Ordering::Relaxed);
      let Some(item) = items.get(index) else { return Ok::<_, io::Error>(done) };
      done.push((index, work(item)?));
    }
  };
  let mut results = std::thread::scope(|scope| {
    let workers: Vec<_> = (0..items.len().min(threads))
      .map(|_| scope.spawn(|| io_ledger::inherit(category, worker)))
      .collect();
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

#[cfg(test)]
#[path = "page_search_tests.rs"]
mod tests;
