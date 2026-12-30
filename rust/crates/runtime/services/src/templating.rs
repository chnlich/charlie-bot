//! The request-time template engine: a minijinja environment with the Jinja2 syntax the templates use.
//!
//! The server builds one `Templating` at startup and keeps it in the runtime services. A feature reads it as
//! `features.services.templating` and renders a page with `render_page`, as Starlette's `TemplateResponse` does. A
//! render reads each source's `(mtime, size)` and reuses its compiled environment while that list and globals compare
//! equal. A repeat render skips compiling the page and its partials. The template and static trees carry an inotify
//! watch ([`TreeWatch`]); the list and static digests are read only after an event reports a change. A render that
//! drained no event reuses its list, digest and page text; an unchanged page is one comparison of inputs. A changed
//! template, page part or template directory moves the list. The next render compiles a fresh environment; an edit then
//! takes effect without a restart, as Jinja2 auto-reload does. The environment is charliebot-compat's
//! `jinja::environment` with the registry's globals and `page_parts`. The search path is `web/templates`, package
//! `templates/` in registration order, `web/static`, then package `static/`. Static trees come last, so a template name
//! resolves to a template. A page includes the core script or style the static route serves. A stylesheet linked from
//! the static tree is inlined too. The file sits at the link, so the first paint never waits for a second request.

use std::collections::HashMap;
use std::fmt::{Display, Formatter};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::http::HeaderValue;
use axum::http::header;
use axum::http::request::Parts;
use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::compression::{
  CompressedEncoding, MINIMUM_DEFLATE_BYTES, ResponseEncoding, coded_response,
};
use charliebot_compat::mimetypes;
use charliebot_compat::mimetypes_table::TEXT_HTML;
use charliebot_compat::{jinja, responses};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::credentials::Credentials;
use charliebot_core::env_switch;
use charliebot_core::{git, posix_path, text_repr, timefmt};
use ignore::WalkBuilder;
use minijinja::{Environment, Error, ErrorKind, Value};
use serde_json::json;
use sha1::{Digest, Sha1};
use uuid::Uuid;

use crate::icons::{IconError, Icons};
use crate::pages::{
  self, STATIC_URL_PREFIX, package_static_directory, package_templates_directory,
};
use crate::watch::TreeWatch;

use page_compression::{PageCompressed, page_compressed};

mod inline_css;
mod minified_inline_script;
pub use minified_inline_script::{InlineJsLookup, InlineJsRow};
mod page_compression;
mod released_files;
pub use released_files::{AssetVersion, ReleasedFile};

/// A zero-argument template global: the name and the value the call returns.
///
/// The engine evaluates a live global at every render. A global registered stable reads only the config and the
/// credentials, and the engine reuses its value until either file moves ([`Templating::globals`]).
pub type TemplateGlobal = (&'static str, Value);

/// The value of one template global, so a caller outside this crate can build a [`TemplateGlobal`] to compare
/// against [`Templating::render_globals`].
pub use minijinja::value::Value as TemplateValue;

/// The template context key that carries [`Templating::static_asset_version`]. A page context that serves a static
/// asset inserts the version under it, and the page's template reads it to bust that asset's cache.
pub const STATIC_ASSET_VERSION_KEY: &str = "static_asset_version";

/// The marker a page writes where its static tail stands: this prefix, the environment's nonce, the tail's template
/// name, and [`STATIC_TAIL_CLOSE`].
///
/// A session's name reaches the page as text and may carry any character, so the closing control byte alone would
/// let a name spell a marker and make the engine render a template the name chose. The nonce
/// ([`static_tail_marker`]) is unguessable, so only the engine writes a marker.
const STATIC_TAIL_PREFIX: &str = "\u{4}charliebot-static-tail:";
const STATIC_TAIL_CLOSE: char = '\u{4}';

/// The open marker of one compiled environment: the prefix and a fresh nonce, which the tail's name follows.
fn static_tail_marker() -> String {
  format!("{STATIC_TAIL_PREFIX}{}:", Uuid::new_v4().simple())
}

/// One served source file: its path as a URL path, `mtime_ns` and size.
type SourceStat = (String, i64, u64);

/// The template engine of one server: the `web/` tree of `web_root`, and the checkout whose HEAD names its version.
pub struct Templating {
  repo_root: PathBuf,
  /// The directory whose `web/` tree the engine reads: the release's own tree, or the checkout's.
  web_root: PathBuf,
  /// The registered page packages in registration order, whose `templates/` and `static/` the page uses.
  packages: Vec<&'static str>,
  /// The template search path: `web/templates`, then each page package's `templates/`, in registration order.
  directories: Vec<PathBuf>,
  /// The loader's search path: `directories`, then `web/static` and each package's `static/`.
  ///
  /// A page carries a core script or style inline, so its document includes the file the server would otherwise
  /// serve at `/static/`. A template keeps the first place, so a template name always resolves to a template.
  loader: Vec<PathBuf>,
  /// The build-time table's lookup when a `.js` template is served from it: `Some` when the engine was given a table
  /// and `USE_MINIFIED_INLINE_JS` read at startup leaves the form on.
  minify_inline_js: Option<InlineJsLookup>,
  /// Whether the unique-name check has passed once (it runs when the engine is first built).
  names_checked: AtomicBool,
  /// The cached `git_version()` value, computed at the first render that asks for it.
  git_version: OnceLock<String>,
  asset_digest: Mutex<AssetDigestState>,
  /// What has been read from git to serve the static files of earlier releases.
  released: tokio::sync::Mutex<released_files::History>,
  /// The template source list and the watch revision it read.
  sources: Mutex<Option<SourceCache>>,
  /// The last compiled environment, kept while its template sources and globals still hold their value.
  render_cache: Mutex<Option<RenderCache>>,
  /// The page texts one render built, newest last, and the inputs each built from.
  pub(crate) render_memo: Mutex<Vec<RenderMemo>>,
  /// The stable globals one config and credentials version produced.
  pub(crate) globals_memo: Mutex<Option<StableGlobalsMemo>>,
  /// The compressed forms of the page bodies last compressed, one per body and coding, the oldest first.
  page_forms: Mutex<Vec<PageCompressed>>,
  /// The icon data the current static-tree revision supplied to Rust and template callers.
  icons: Mutex<Option<IconSnapshot>>,
  /// The watch whose revision says whether the template and static trees moved.
  pub(crate) watch: TreeWatch,
}

struct IconSnapshot {
  revision: u64,
  icons: Arc<Icons>,
}

/// The served form of each static page tail one environment rendered, by template name: the markup a page puts where
/// its tail's marker stands.
///
/// A tail renders with no context, so its bytes follow the template sources and the globals, the inputs of its
/// environment. A response with the same environment reuses the text the engine rendered and stripped once.
type StaticTails = Mutex<HashMap<String, Arc<String>>>;

#[derive(Default)]
struct AssetDigestState {
  /// The watch revision the digest was built at; `None` before the first build.
  revision: Option<u64>,
  signature: Vec<SourceStat>,
  digests: HashMap<String, [u8; 20]>,
  digest: String,
}

/// Each template source's `(rel path, mtime_ns, size)`, and the watch revision the walk saw them at.
struct SourceCache {
  revision: u64,
  sources: Arc<Vec<SourceStat>>,
}

/// One compiled template environment and the inputs it was compiled from.
///
/// A render compiles the page and every partial it includes into a fresh environment, so a repeat render of an
/// unchanged page repeats that compile. The environment is kept while the template sources and the globals compare
/// equal, which serves a repeat render from the compiled templates. A moved source or global rebuilds it, so an edit
/// on disk still takes effect at the next render.
struct RenderCache {
  sources: Arc<Vec<SourceStat>>,
  globals: Vec<TemplateGlobal>,
  environment: Arc<Environment<'static>>,
  /// The open marker this environment's `static_page_tail` writes, nonce and all.
  tail_marker: Arc<String>,
  /// The static tails this environment rendered; a rebuild drops them with it.
  static_tails: Arc<StaticTails>,
}

/// The text one render of one template with one context produced, and the watch revision it rendered at.
///
/// A page request renders the template into its finished body and compares that body with the one it served last.
/// The render is deterministic in the template sources, the globals and the context, so a repeat request whose
/// inputs compare equal serves this text and skips the engine. A moved tree moves the revision, and a moved context
/// or global compares unequal, so both render again.
///
/// The context and the request are held apart: the template sees one object carrying both, but a repeat request
/// compares the caller's context by reference and the request value on its own, so it pays neither the context copy
/// nor the request insert. The text is an `Arc` because a page body runs to hundreds of kilobytes, and the caller
/// keeps the handle rather than a copy.
pub(crate) struct RenderMemo {
  pub(crate) revision: u64,
  pub(crate) name: String,
  pub(crate) globals: Vec<TemplateGlobal>,
  pub(crate) context: serde_json::Value,
  pub(crate) request: serde_json::Value,
  pub(crate) html: Arc<String>,
}

/// The renders one watch revision keeps, newest last. A reader who moves between two sessions asks for a render whose
/// context differs only in that session's values, and one slot would rebuild the whole page on every switch.
pub(crate) const RENDER_MEMO_ENTRIES: usize = 4;

/// The stable globals one config and credentials version produced, by name.
///
/// Both hot reloads hand out a new `Arc` when their file moves, so the memo keeps a version's values while both
/// pointers hold. A live global is not here: its value may move without either file, so the engine evaluates it at
/// every render.
#[derive(Clone)]
pub struct StableGlobalsMemo {
  pub config: Arc<CharlieBotConfig>,
  pub credentials: Arc<Credentials>,
  pub values: Arc<HashMap<&'static str, Value>>,
}

impl Templating {
  /// The engine of the `web/` tree of `web_root` for the page packages `packages`, in registration order. `repo_root`
  /// is the checkout whose HEAD names the version. `inline_js` is the build-time minified table; `None` serves every
  /// `.js` template as its source stands.
  pub fn new(
    repo_root: &Path,
    web_root: &Path,
    packages: &[&'static str],
    inline_js: Option<InlineJsLookup>,
  ) -> Templating {
    let mut directories = vec![pages::web_templates_directory(web_root)];
    directories
      .extend(packages.iter().map(|package| package_templates_directory(web_root, package)));
    let mut trees = directories.clone();
    trees.push(pages::web_static_directory(web_root));
    trees.extend(packages.iter().map(|package| package_static_directory(web_root, package)));
    let loader = trees.clone();
    Templating {
      repo_root: repo_root.to_path_buf(),
      web_root: web_root.to_path_buf(),
      packages: packages.to_vec(),
      directories,
      loader,
      minify_inline_js: inline_js
        .filter(|_| env_switch::on_unless_off(minified_inline_script::USE_MINIFIED_INLINE_JS)),
      names_checked: AtomicBool::new(false),
      git_version: OnceLock::new(),
      asset_digest: Mutex::new(AssetDigestState::default()),
      released: tokio::sync::Mutex::default(),
      sources: Mutex::new(None),
      render_cache: Mutex::new(None),
      render_memo: Mutex::new(Vec::new()),
      globals_memo: Mutex::new(None),
      page_forms: Mutex::new(Vec::new()),
      icons: Mutex::new(None),
      watch: TreeWatch::new(&trees),
    }
  }

  /// The checkout's HEAD version as `"<short sha> · <MM-DD>"`, or `""` when git fails.
  pub fn git_version(&self) -> &str {
    self.git_version.get_or_init(|| {
      let version = git::head_sha(&self.repo_root, git::VERSION_TIMEOUT).and_then(|sha| {
        let date = git::run(
          &self.repo_root,
          &["log", "-1", "--format=%cd", "--date=format:%m-%d"],
          git::VERSION_TIMEOUT,
        )?;
        Some(format!("{sha} \u{b7} {date}"))
      });
      version.unwrap_or_else(|| {
        tracing::warn!("git_version_failed");
        String::new()
      })
    })
  }

  /// The static asset version: the git version plus the served static trees' content digest.
  pub fn static_asset_version(&self) -> io::Result<String> {
    let git_part = self.git_version().replace(" \u{b7} ", "-").replace(' ', "-");
    Ok(format!("{git_part}-{}", self.asset_tree_digest()?))
  }

  /// The file below the static mount `directory` as the release `asked` names served it; `None` when git cannot give
  /// exactly that: no such commit in the running release's history, other static files at it, or no such file there.
  pub async fn released_file(
    &self,
    asked: &AssetVersion,
    directory: &Path,
    below: &str,
  ) -> Option<ReleasedFile> {
    let mount = directory.strip_prefix(&self.web_root).ok()?.to_str()?;
    let path = format!("{mount}/{}", posix_path::normpath(below.trim_start_matches('/')));
    let head = self.git_version().split(' ').next().filter(|sha| !sha.is_empty())?;
    let mut history = self.released.lock().await;
    match history.file(&self.repo_root, head, asked, &path).await {
      Ok(file) => file,
      Err(error) => {
        tracing::warn!(error = format!("{error:#}"), "released_static_file_failed");
        None
      }
    }
  }

  /// The validated icons for the current static-tree revision.
  pub fn icons(&self) -> Result<Arc<Icons>, IconError> {
    self.icons_at_revision(self.watch.revision())
  }

  fn icons_at_revision(&self, revision: u64) -> Result<Arc<Icons>, IconError> {
    let mut snapshot = self.icons.lock().expect("the icon snapshot mutex is not poisoned");
    if let Some(snapshot) = snapshot.as_ref()
      && snapshot.revision == revision
    {
      return Ok(Arc::clone(&snapshot.icons));
    }
    let icons = Arc::new(Icons::load(&self.web_root)?);
    *snapshot = Some(IconSnapshot { revision, icons: Arc::clone(&icons) });
    Ok(icons)
  }

  /// The sha1 over each served static file's URL path and content sha1, in path order, as 12 hex digits.
  /// A file whose `(mtime_ns, size)` has not moved keeps its memoized sha1.
  fn asset_tree_digest(&self) -> io::Result<String> {
    let revision = self.watch.revision();
    {
      let state = self.asset_digest.lock().expect("the asset digest lock is never poisoned");
      if state.revision == Some(revision) {
        return Ok(state.digest.clone());
      }
    }
    let static_root = pages::web_static_directory(&self.web_root);
    if !static_root.is_dir() {
      return Ok(String::new());
    }
    let mut pairs: Vec<SourceStat> = Vec::new();
    let mut paths: HashMap<String, PathBuf> = HashMap::new();
    walk_static_tree(&static_root, "", &mut pairs, &mut paths)?;
    for package in &self.packages {
      let directory = package_static_directory(&self.web_root, package);
      if directory.is_dir() {
        let url_path = package.replace('.', "/");
        walk_static_tree(&directory, &format!("{url_path}/"), &mut pairs, &mut paths)?;
      }
    }
    pairs.sort();
    let mut state = self.asset_digest.lock().expect("the asset digest lock is never poisoned");
    if state.signature == pairs {
      state.revision = Some(revision);
      return Ok(state.digest.clone());
    }
    let old_stats: HashMap<&str, (i64, u64)> =
      state.signature.iter().map(|(rel, mtime, size)| (rel.as_str(), (*mtime, *size))).collect();
    let mut digests = state.digests.clone();
    for (rel, mtime, size) in &pairs {
      if digests.contains_key(rel) && old_stats.get(rel.as_str()) == Some(&(*mtime, *size)) {
        continue;
      }
      digests.insert(rel.clone(), Sha1::digest(std::fs::read(&paths[rel])?).into());
    }
    let value =
      released_files::tree_digest(pairs.iter().map(|(rel, _, _)| (rel.as_str(), digests[rel])));
    *state = AssetDigestState {
      revision: Some(revision),
      signature: pairs,
      digests,
      digest: value.clone(),
    };
    Ok(value)
  }

  /// The response of a page body the caller already holds, with the headers and the compressed form
  /// [`Self::render_page`] serves for it.
  pub fn page_response(&self, name: &str, html: String, request: &Parts) -> Response {
    let coding = ResponseEncoding::for_request(&request.headers)
      .compressed()
      .filter(|_| html.len() >= MINIMUM_DEFLATE_BYTES);
    // `no-store` names this body as a page: a page must never come out of a cache, because it names the static asset
    // version it was built against and an older body runs an older script. The transport's entity-tag layer, outside
    // this one, replaces the marker with `no-cache` and the body's tag, so every navigation still reaches the server
    // and an unchanged body costs a `304` instead of a transfer.
    let mut response = match coding {
      Some(coding) => {
        let (body, tag) = page_compressed(&self.page_forms, name, html.as_bytes(), coding);
        compressed_html(coding, body, &tag)
      }
      None => responses::html(html),
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
  }

  /// The revision of the template and static trees. A render built at one revision is stale at the next, so a caller
  /// that keeps a rendered page names the revision it built at.
  pub fn revision(&self) -> u64 {
    self.watch.revision()
  }

  /// The render of template `name` with `context` and the zero-argument `globals`, at watch revision `revision`.
  pub(crate) fn render(
    &self,
    name: &str,
    context: &serde_json::Value,
    globals: Vec<TemplateGlobal>,
    revision: u64,
  ) -> Result<String, RenderError> {
    if !self.names_checked.load(Ordering::Acquire) {
      assert_unique_template_names(&self.directories).map_err(RenderError::DuplicateName)?;
      self.names_checked.store(true, Ordering::Release);
    }
    let sources = self.template_sources(revision)?;
    let (environment, tail_marker, static_tails) = {
      let mut cache = self.render_cache.lock().expect("the render cache mutex is not poisoned");
      let reused = cache
        .as_ref()
        .is_some_and(|entry| Arc::ptr_eq(&entry.sources, &sources) && entry.globals == globals);
      if !reused {
        let marker = Arc::new(static_tail_marker());
        let icons = self
          .icons_at_revision(revision)
          .map_err(|error| RenderError::Icons(error.to_string()))?;
        *cache = Some(RenderCache {
          sources,
          globals: globals.clone(),
          environment: Arc::new(self.environment(globals, Arc::clone(&marker), icons)?),
          tail_marker: marker,
          static_tails: Arc::default(),
        });
      }
      let entry = cache.as_ref().expect("the render cache holds the environment it built");
      (
        Arc::clone(&entry.environment),
        Arc::clone(&entry.tail_marker),
        Arc::clone(&entry.static_tails),
      )
    };
    let template = environment.get_template(name).map_err(RenderError::Template)?;
    let html = template.render(Value::from_serialize(context)).map_err(RenderError::Template)?;
    let html = inline_local_stylesheets(&environment, html)?;
    let html = crate::inlined_markup::without_comments(&html);
    substitute_static_tails(&environment, &static_tails, html, &tail_marker)
  }

  /// The `(rel path, mtime_ns, size)` of every template source under the search directories, sorted, as the walk
  /// at watch revision `revision` saw them.
  ///
  /// A render reads a template through the loader and a page part through `page_parts`, and both live under a search
  /// directory. A source that moved changes this list, so a compiled environment that read the old bytes never
  /// answers a render that would read the new ones. While the revision holds, the list the last walk read is the
  /// list a walk would read now.
  fn template_sources(&self, revision: u64) -> Result<Arc<Vec<SourceStat>>, RenderError> {
    {
      let cache = self.sources.lock().expect("the template sources mutex is not poisoned");
      if let Some(cache) = cache.as_ref()
        && cache.revision == revision
      {
        return Ok(Arc::clone(&cache.sources));
      }
    }
    let mut sources = Vec::new();
    for directory in &self.directories {
      let mut paths = HashMap::new();
      let mut entries = Vec::new();
      walk_static_tree(directory, "", &mut entries, &mut paths).map_err(RenderError::Source)?;
      sources.extend(entries);
    }
    sources.sort();
    let sources = Arc::new(sources);
    *self.sources.lock().expect("the template sources mutex is not poisoned") =
      Some(SourceCache { revision, sources: Arc::clone(&sources) });
    Ok(sources)
  }

  fn environment(
    &self,
    globals: Vec<TemplateGlobal>,
    tail_marker: Arc<String>,
    icons: Arc<Icons>,
  ) -> Result<Environment<'static>, RenderError> {
    let loader = jinja::file_system_loader(self.loader.clone());
    // A page's `.js` includes take the build's minified text when the switch is on. An application stylesheet, linked or
    // included, takes its copy without standalone notes; a vendor sheet keeps its notices. Every other template keeps
    // its bytes as the file has them. A static file request does not read this loader.
    let minify_inline_js = self.minify_inline_js;
    let loader = move |name: &str| {
      let source = loader(name)?;
      let Some(text) = source else { return Ok(None) };
      let text = match minify_inline_js {
        Some(lookup) if name.ends_with(".js") => {
          minified_inline_script::served(lookup, name, &text)?
        }
        _ if name.ends_with(".css") && !name.starts_with("vendor/") => inline_css::served(&text),
        _ => text,
      };
      Ok(Some(text))
    };
    let mut environment = jinja::environment(loader);
    let icon_renderer = Arc::clone(&icons);
    environment.add_function(
      "icon",
      move |key: String, size: u32, cls: Option<String>, attrs: Option<String>| {
        let svg = icon_renderer
          .svg(&key, size, cls.as_deref().unwrap_or(""), attrs.as_deref().unwrap_or(""))
          .map_err(|error| Error::new(ErrorKind::InvalidOperation, error.to_string()))?;
        Ok(Value::from_safe_string(svg))
      },
    );
    environment.add_function("icon_script", move |keys: Option<Vec<String>>| {
      let keys: Option<Vec<&str>> =
        keys.as_deref().map(|keys| keys.iter().map(String::as_str).collect());
      let script = icons
        .script(keys.as_deref())
        .map_err(|error| Error::new(ErrorKind::InvalidOperation, error.to_string()))?;
      Ok(Value::from_safe_string(script))
    });
    let web_root = self.web_root.clone();
    let packages = self.packages.clone();
    // A page part is a template source, so this environment lives only while every source holds its value. A part
    // added, removed or moved on disk rebuilds the environment and drops the cache with it.
    let parts_cache: Arc<Mutex<HashMap<String, Vec<String>>>> =
      Arc::new(Mutex::new(HashMap::new()));
    environment.add_function("page_parts", move |slot: String| {
      if let Some(parts) =
        parts_cache.lock().expect("the page parts cache mutex is not poisoned").get(&slot)
      {
        return Ok(parts.clone());
      }
      let parts = pages::page_parts(&web_root, &packages, &slot).map_err(|message| {
        Error::new(ErrorKind::InvalidOperation, format!("ValueError: {message}"))
      })?;
      parts_cache
        .lock()
        .expect("the page parts cache mutex is not poisoned")
        .insert(slot, parts.clone());
      Ok(parts)
    });
    for (name, value) in globals {
      environment.add_function(name, move || value.clone());
    }
    // A page writes this at the place its static tail stands. The tail renders with no context, so the render keeps
    // its served form for this environment's life ([`substitute_static_tails`]).
    environment.add_function("static_page_tail", move |path: String| {
      Ok(Value::from_safe_string(format!("{tail_marker}{path}{STATIC_TAIL_CLOSE}")))
    });
    Ok(environment)
  }
}

/// The page markup with each static tail's marker replaced by the tail's served form.
///
/// A page's scripts follow the template sources and the globals alone, and on the chat page they are most of the
/// document. The page names them with `static_page_tail`, which writes `marker` and then the tail's template name; this
/// step puts the kept markup there, so the passes that run per response — the stylesheet inline and the comment strip —
/// read the page's own markup instead of the script bytes every body shares. A page that names no tail pays one search
/// of its own markup.
fn substitute_static_tails(
  environment: &Environment<'_>,
  tails: &StaticTails,
  html: String,
  marker: &str,
) -> Result<String, RenderError> {
  let mut out = String::new();
  let mut built = false;
  let mut copied = 0;
  let mut search = 0;
  while let Some(open) = html[search..].find(marker).map(|at| search + at) {
    let path_start = open + marker.len();
    let Some(close) = html[path_start..].find(STATIC_TAIL_CLOSE) else { break };
    let tail = static_tail(environment, tails, &html[path_start..path_start + close])?;
    if !built {
      out.reserve(html.len() + tail.len());
      built = true;
    }
    out.push_str(&html[copied..open]);
    out.push_str(&tail);
    copied = path_start + close + STATIC_TAIL_CLOSE.len_utf8();
    search = copied;
  }
  if !built {
    return Ok(html);
  }
  out.push_str(&html[copied..]);
  Ok(out)
}

/// One static tail's served form: its template rendered with no context and stripped of its comments, once per
/// compiled environment.
fn static_tail(
  environment: &Environment<'_>,
  tails: &StaticTails,
  path: &str,
) -> Result<Arc<String>, RenderError> {
  if let Some(html) = tails.lock().expect("the static tail mutex is not poisoned").get(path) {
    return Ok(Arc::clone(html));
  }
  let template = environment.get_template(path).map_err(RenderError::Template)?;
  let rendered =
    template.render(Value::from_serialize(json!({}))).map_err(RenderError::Template)?;
  let html = Arc::new(crate::inlined_markup::without_comments(&rendered));
  tails
    .lock()
    .expect("the static tail mutex is not poisoned")
    .insert(path.to_string(), Arc::clone(&html));
  Ok(html)
}

/// The page's local stylesheet links, carried inline where the link stands.
///
/// A stylesheet under `/static/` names a file the engine's loader already holds, and a page response is
/// `no-store`. A separate request for that file buys no caching; it only holds the first paint until the file
/// arrives. The element becomes a `<style>` at the link's place, so the cascade keeps the order the page states.
/// A tag that states any attribute beside `rel` and `href`, such as a media query or a disabled flag, stays a
/// link. A URL outside the static tree also stays a link, and so does a file the loader cannot hold. Inlining any
/// of them would change what the page means.
fn inline_local_stylesheets(
  environment: &Environment<'_>,
  html: String,
) -> Result<String, RenderError> {
  const LINK: &str = "<link";
  if !html.contains(LINK) {
    return Ok(html);
  }
  let mut out = String::with_capacity(html.len());
  let mut rest = html.as_str();
  while let Some(start) = rest.find(LINK) {
    out.push_str(&rest[..start]);
    let tag_rest = &rest[start + LINK.len()..];
    let Some(end) = tag_rest.find('>') else {
      out.push_str(&rest[start..]);
      return Ok(out);
    };
    match linked_stylesheet(environment, &tag_rest[..end])? {
      Some(css) => {
        out.push_str("<style>");
        out.push_str(&css);
        out.push_str("</style>");
      }
      None => {
        out.push_str(LINK);
        out.push_str(&tag_rest[..=end]);
      }
    }
    rest = &tag_rest[end + 1..];
  }
  out.push_str(rest);
  Ok(out)
}

/// The text of the stylesheet one `<link>` tag names, when the tag names a file under the served static tree.
fn linked_stylesheet(
  environment: &Environment<'_>,
  tag: &str,
) -> Result<Option<String>, RenderError> {
  let Some(attributes) = link_attributes(tag) else { return Ok(None) };
  let mut rel = None;
  let mut href = None;
  for (name, value) in attributes {
    match name {
      "rel" => rel = Some(value),
      "href" => href = Some(value),
      _ => return Ok(None),
    }
  }
  if rel != Some("stylesheet") {
    return Ok(None);
  }
  let Some(path) = href.and_then(|url| url.strip_prefix(STATIC_URL_PREFIX)) else {
    return Ok(None);
  };
  let path = path.split(['?', '#']).next().unwrap_or(path);
  match environment.get_template(path) {
    Ok(template) => Ok(Some(template.source().to_string())),
    Err(error) if error.kind() == ErrorKind::TemplateNotFound => Ok(None),
    Err(error) => Err(RenderError::Template(error)),
  }
}

/// The `(name, value)` pairs of one `<link>` tag's attributes, each value quoted, or `None` for a spelling this
/// engine does not read.
fn link_attributes(tag: &str) -> Option<Vec<(&str, &str)>> {
  let mut attributes = Vec::new();
  let mut rest = tag.trim();
  while !rest.is_empty() {
    let equals = rest.find('=')?;
    let name = rest[..equals].trim();
    let after = rest[equals + 1..].trim_start();
    let quote = after.chars().next()?;
    if quote != '"' && quote != '\'' {
      return None;
    }
    let close = after[1..].find(quote)?;
    attributes.push((name, &after[1..1 + close]));
    rest = after[close + 2..].trim_start();
  }
  Some(attributes)
}

/// The write of each `(placeholder, text)` pair's text where `html` carries its placeholder.
///
/// One pass finds the placeholders by their first byte and writes the page once. A pass per pair would search and
/// copy the whole page for each text, and the page is the largest text the server builds.
///
/// A placeholder that the rendered page does not carry fails the render, because serving the placeholder would
/// break the page's script. A pair's text never carries another pair's placeholder, because a page's texts are JSON,
/// which escapes the control characters a placeholder is spelled with.
pub fn substitute_placeholders(
  name: &str,
  html: String,
  substitutions: &[(&str, &str)],
) -> Result<String, RenderError> {
  if substitutions.iter().any(|(placeholder, _)| placeholder.is_empty()) {
    return substitute_placeholders_one_at_a_time(name, html, substitutions);
  }
  // A placeholder's text stands at the first byte of its spelling, and UTF-8 continuation bytes never equal ASCII or
  // a character's first byte, so one scan of those bytes finds every place a placeholder can start.
  let mut openers: Vec<u8> = Vec::with_capacity(substitutions.len());
  for (placeholder, _) in substitutions {
    let first = placeholder.as_bytes()[0];
    if !openers.contains(&first) {
      openers.push(first);
    }
  }
  let bytes = html.as_bytes();
  let mut found = vec![false; substitutions.len()];
  let mut out = String::new();
  let mut built = false;
  let mut copied = 0;
  let mut cursor = 0;
  while let Some(at) = next_opener(&openers, &bytes[cursor..]).map(|at| cursor + at) {
    match substitutions
      .iter()
      .position(|(placeholder, _)| bytes[at..].starts_with(placeholder.as_bytes()))
    {
      Some(index) => {
        found[index] = true;
        if !built {
          out.reserve(html.len());
          built = true;
        }
        out.push_str(&html[copied..at]);
        out.push_str(substitutions[index].1);
        copied = at + substitutions[index].0.len();
        cursor = copied;
      }
      None => cursor = at + 1,
    }
  }
  if let Some(index) = found.iter().position(|found| !found) {
    let placeholder = substitutions[index].0;
    let message =
      format!("{name}: the rendered page does not carry the placeholder {placeholder:?}");
    return Err(RenderError::Template(Error::new(ErrorKind::InvalidOperation, message)));
  }
  if !built {
    return Ok(html);
  }
  out.push_str(&html[copied..]);
  Ok(out)
}

/// The position of the first byte in `bytes` that opens one of `openers`.
///
/// The scan is the page's whole length and it runs on every first open of a session, so it takes the vectorized
/// searcher: two openers is every page the server serves, and three covers a page with one more large text.
fn next_opener(openers: &[u8], bytes: &[u8]) -> Option<usize> {
  match openers {
    [one] => memchr::memchr(*one, bytes),
    [one, two] => memchr::memchr2(*one, *two, bytes),
    [one, two, three] => memchr::memchr3(*one, *two, *three, bytes),
    _ => bytes.iter().position(|byte| openers.contains(byte)),
  }
}

/// The write of each pair's text in turn, for a placeholder with no first byte to scan for.
fn substitute_placeholders_one_at_a_time(
  name: &str,
  mut html: String,
  substitutions: &[(&str, &str)],
) -> Result<String, RenderError> {
  for (placeholder, text) in substitutions {
    if !html.contains(placeholder) {
      let message =
        format!("{name}: the rendered page does not carry the placeholder {placeholder:?}");
      return Err(RenderError::Template(Error::new(ErrorKind::InvalidOperation, message)));
    }
    html = html.replace(placeholder, text);
  }
  Ok(html)
}

/// Why a render failed.
#[derive(Debug)]
pub enum RenderError {
  /// Two template directories hold one template name (`_assert_unique_template_names`).
  DuplicateName(String),
  /// A template global raised; the page fails with its message.
  Global(String),
  /// Icon data failed its validation while a render built the page environment.
  Icons(String),
  /// A template search directory could not be read while the render confirmed its compiled templates.
  Source(io::Error),
  Template(Error),
}

impl RenderError {
  /// The exception class the same failure raises, for the request log.
  pub fn kind(&self) -> &'static str {
    match self {
      RenderError::DuplicateName(_) | RenderError::Global(_) | RenderError::Icons(_) => {
        "ValueError"
      }
      RenderError::Source(_) => "OSError",
      RenderError::Template(error) if error.kind() == ErrorKind::TemplateNotFound => {
        "TemplateNotFound"
      }
      RenderError::Template(error) if error.kind() == ErrorKind::UndefinedError => "UndefinedError",
      RenderError::Template(_) => "TemplateError",
    }
  }
}

impl Display for RenderError {
  fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
    match self {
      RenderError::DuplicateName(message)
      | RenderError::Global(message)
      | RenderError::Icons(message) => formatter.write_str(message),
      RenderError::Source(error) => write!(formatter, "{error}"),
      RenderError::Template(error) => write!(formatter, "{error:#}"),
    }
  }
}

impl std::error::Error for RenderError {}

/// The `request` a page template sees: the method, the raw path and the raw query string, a subset of Starlette's
/// `Request`.
pub(crate) fn request_context(request: &Parts) -> serde_json::Value {
  json!({"method": request.method.as_str(), "path": request.uri.path(), "query": request.uri.query().unwrap_or("")})
}

/// The page response carrying a body this layer compressed. The transport compression layer passes a response that
/// already sets `Content-Encoding` through, so this response names its encoding, its compressed length, the header its
/// bytes vary on, and the form's tag: the identity page's tag with the coding's name.
fn compressed_html(coding: CompressedEncoding, body: Bytes, tag: &str) -> Response {
  coded_response(&mimetypes::with_utf8_charset(TEXT_HTML), body, coding, tag)
}

/// A recursive walk that applies no hidden-file or ignore-file filters.
fn filesystem_walk(directory: &Path, follow_links: bool) -> WalkBuilder {
  let mut builder = WalkBuilder::new(directory);
  builder
    .min_depth(Some(1))
    .follow_links(follow_links)
    .hidden(false)
    .standard_filters(false)
    .parents(true);
  builder
}

/// The static trees under `directory`, following symlinked directories, with each file's `(rel, mtime, size)` and
/// path. `rel` is `prefix` plus the file's path under `directory`.
fn walk_static_tree(
  directory: &Path,
  prefix: &str,
  pairs: &mut Vec<SourceStat>,
  paths: &mut HashMap<String, PathBuf>,
) -> io::Result<()> {
  let mut ancestors = Vec::new();
  walk_static_directory(directory, Path::new(""), prefix, pairs, paths, &mut ancestors)
}

/// One directory of a static tree and its subdirectories, in the order the ignore walker yielded them.
///
/// The walk reads each directory itself instead of building an `ignore` walker for it. The walker's filters,
/// matchers and path bookkeeping cost more than the handful of files below each served tree. A directory whose
/// identity is already an ancestor is a symlink loop, so the walk leaves it out instead of entering it forever.
fn walk_static_directory(
  directory: &Path,
  relative: &Path,
  prefix: &str,
  pairs: &mut Vec<SourceStat>,
  paths: &mut HashMap<String, PathBuf>,
  ancestors: &mut Vec<(u64, u64)>,
) -> io::Result<()> {
  use std::os::unix::fs::MetadataExt;
  let root = match fs::metadata(directory) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
    Err(error) => return Err(error),
  };
  ancestors.push((root.dev(), root.ino()));
  let entries = match fs::read_dir(directory) {
    Ok(entries) => entries,
    Err(error) if error.kind() == io::ErrorKind::NotFound => {
      ancestors.pop();
      return Ok(());
    }
    Err(error) => {
      ancestors.pop();
      return Err(error);
    }
  };
  for entry in entries {
    let entry = match entry {
      Ok(entry) => entry,
      Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
      Err(error) => return Err(error),
    };
    let name = entry.file_name();
    let relative = relative.join(&name);
    let path_text = relative.to_str().ok_or_else(|| {
      io::Error::new(
        io::ErrorKind::InvalidData,
        format!("static file name is not UTF-8: {}", relative.to_string_lossy()),
      )
    })?;
    let rel = format!("{prefix}{path_text}");
    let path = entry.path();
    let metadata = match fs::metadata(&path) {
      Ok(metadata) => metadata,
      Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
      Err(error) => return Err(error),
    };
    if metadata.is_dir() {
      let identity = (metadata.dev(), metadata.ino());
      if ancestors.contains(&identity) {
        continue;
      }
      walk_static_directory(&path, &relative, prefix, pairs, paths, ancestors)?;
    } else if metadata.is_file() {
      let mtime_ns = timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64;
      pairs.push((rel.clone(), mtime_ns, metadata.size()));
      paths.insert(rel, path);
    }
  }
  ancestors.pop();
  Ok(())
}

/// Fails when one template name appears in two directories, because the first would hide the second.
fn assert_unique_template_names(directories: &[PathBuf]) -> Result<(), String> {
  let mut holder: HashMap<String, &Path> = HashMap::new();
  for directory in directories {
    let mut names = Vec::new();
    collect_html_names(directory, &mut names);
    names.sort();
    for name in names {
      if let Some(first) = holder.get(&name) {
        return Err(format!(
          "template {} is in both {} and {}",
          text_repr::str_repr(&name),
          first.display(),
          directory.display()
        ));
      }
      holder.insert(name, directory);
    }
  }
  Ok(())
}

/// The `*.html` names under `directory` as a recursive walk finds them: symlinked directories are not entered, and
/// an unreadable entry is skipped.
fn collect_html_names(directory: &Path, names: &mut Vec<String>) {
  for entry in filesystem_walk(directory, false).build() {
    let entry = match entry {
      Ok(entry) => entry,
      Err(error) => {
        tracing::debug!(error = %error, "template_name_walk_skipped");
        continue;
      }
    };
    let relative = entry
      .path()
      .strip_prefix(directory)
      .expect("a walk yields paths under its root")
      .to_path_buf();
    let rel = relative.to_string_lossy().into_owned();
    if rel.ends_with(".html") {
      names.push(rel);
    }
  }
}

#[cfg(test)]
mod tests;
