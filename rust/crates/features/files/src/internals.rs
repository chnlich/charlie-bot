//! The file server's routes and answers: the file views, the directory listing, the file and run-log answers, and the
//! 403 page that refuses a path the server process cannot read, or an entry that is not a regular file.
//!
//! The public surface is `api.rs`, which hands the routes and the matcher to the registry.

use std::fs;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_compat::file_urls::FILE_SERVER_ROOT_URL;
use charliebot_compat::mimetypes::{self, MimeTypes};
use charliebot_compat::mimetypes_table::{TEXT_HTML, TEXT_PLAIN};
use charliebot_compat::responses;
use charliebot_compat::routing::get_and_head;
use charliebot_compat::static_files::{self, StaticDirectory};
use charliebot_core::paths;
use charliebot_html::script_policy::{self, AllowedScripts};
use charliebot_services::FeatureContext;
use charliebot_services::icons::Icons;
use charliebot_services::templating::Templating;
use charliebot_store::run_logs;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};

use crate::error_page;
use crate::error_page::Refusal;
use crate::lines;
use crate::listing::{self, FailureKind, ListingError};
use crate::mount::MOUNT;

/// The `mimetypes` table of this process, read once at first use.
static MIME_TYPES: LazyLock<MimeTypes> = LazyLock::new(MimeTypes::load);

/// The file server's routes, with the feature context as their state.
pub(crate) fn routes(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route(FILE_SERVER_ROOT_URL, get_and_head(serve_root))
    .route(&format!("{FILE_SERVER_ROOT_URL}{{*path}}"), get_and_head(serve))
    .with_state(Arc::clone(features))
}

/// Whether a request path falls under the mount, whatever the method. For a request to the bare prefix, the server's
/// trailing-slash redirect asks this of the slashed path, which turns the 404 into a 307.
pub(crate) fn matches(path: &str) -> bool {
  path.strip_prefix(MOUNT).is_some_and(|rest| rest.starts_with('/'))
}

/// `GET /absolute_filepath/`: the listing of the root.
async fn serve_root(State(features): State<Arc<FeatureContext>>, request: Request) -> Response {
  let (parts, _) = request.into_parts();
  answer(&features, &parts, "").await
}

/// `GET /absolute_filepath/{path:path}`, where `path` is the decoded text below the mount.
async fn serve(
  State(features): State<Arc<FeatureContext>>,
  Path(path): Path<String>,
  request: Request,
) -> Response {
  let (parts, _) = request.into_parts();
  answer(&features, &parts, &path).await
}

/// The answer to `path`: the first registered file view that answers, else the file system.
async fn answer(features: &FeatureContext, parts: &Parts, path: &str) -> Response {
  for (_, view) in features.hooks.file_views() {
    match view.view(features, parts, path).await {
      Ok(Some(response)) => return response,
      Ok(None) => {}
      Err(response) => return response,
    }
  }
  let templating = Arc::clone(&features.services.templating);
  let (path, method, headers) = (path.to_string(), parts.method.clone(), parts.headers.clone());
  let lines_view =
    parts.uri.query().is_some_and(|query| query.split('&').any(|p| p == "view=lines"));
  tokio::task::spawn_blocking(move || {
    let response =
      answer_from_disk(&path, lines_view, &method, &headers, || listing_icons(&templating));
    with_script_policy(response, &paths::realpath(&FsPath::new("/").join(&path)))
  })
  .await
  .expect("the file server's blocking work does not panic")
}

/// Put the script policy on an answer that a browser may run script from: an HTML, XHTML, SVG or XML document, or an
/// answer whose type the browser would guess. A file that holds script gets the isolated policy and any other the
/// no-script one, so the file's bytes are unchanged and a page's script never runs on this origin. A 304 has no type of
/// its own, so it takes the type of the path: the policy it carries replaces the one of the stored copy.
fn with_script_policy(mut response: Response, fs_path: &FsPath) -> Response {
  if response.headers().contains_key(header::CONTENT_SECURITY_POLICY) {
    return response;
  }
  let content_type = match response.headers().get(header::CONTENT_TYPE) {
    Some(value) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
    None => MIME_TYPES.guess_type(&paths::display(fs_path)).unwrap_or(TEXT_PLAIN).to_string(),
  };
  if !is_document_type(&content_type) {
    return response;
  }
  let policy = if holds_script(fs_path) {
    script_policy::ISOLATED_POLICY
  } else {
    script_policy::NO_SCRIPT_POLICY
  };
  response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(policy));
  response
}

fn is_document_type(content_type: &str) -> bool {
  let essence = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
  matches!(
    essence.as_str(),
    "" | TEXT_HTML
      | "text/xml"
      | "application/xml"
      | "unknown/unknown"
      | "application/unknown"
      | "*/*"
  ) || essence.ends_with("+xml")
}

/// Whether the regular file at `fs_path` carries script. A file that does not parse counts as holding some.
fn holds_script(fs_path: &FsPath) -> bool {
  if !fs::metadata(fs_path).is_ok_and(|metadata| metadata.is_file()) {
    return false;
  }
  let Ok(bytes) = fs::read(fs_path) else {
    return false;
  };
  let text = String::from_utf8_lossy(&bytes);
  script_policy::own_scripts(&text, &AllowedScripts::default())
    .map_or(true, |names| !names.is_empty())
}

/// The icon table the directory listing draws its glyphs from, for the current static-tree revision. The listing
/// asks for it only when the path is a directory, so a file answer does not need the templating.
fn listing_icons(templating: &Templating) -> Result<Arc<Icons>, String> {
  templating.icons().map_err(|error| error.to_string())
}

/// The answer below the file views, on the blocking pool: a directory listing, a file, the 404 or 403 page that refuses
/// the path, or the 500 that the route raises for it.
fn answer_from_disk(
  path: &str,
  lines_view: bool,
  method: &Method,
  headers: &HeaderMap,
  load_icons: impl FnOnce() -> Result<Arc<Icons>, String>,
) -> Response {
  // The path joined under the root, then resolved to its real path.
  let fs_path = paths::realpath(&FsPath::new("/").join(path));
  let url_prefix = if path.is_empty() { MOUNT.to_string() } else { format!("{MOUNT}/{path}") };
  let display = fs_path.display().to_string();
  match listing::dir_listing_page(&fs_path, &url_prefix, load_icons) {
    Ok(Some(page)) => return responses::html(page),
    Ok(None) => {}
    // A missing path is 404 unless the compaction stored a run log here as `<name>.zst`.
    Err(ListingError::Missing) => {
      return answer_compressed_run_log(
        &fs_path,
        lines_view.then_some(&url_prefix),
        method,
        headers,
      )
      .map(revalidated)
      .unwrap_or_else(|| error_page::refusal(Refusal::Missing, &display, &url_prefix));
    }
    Err(ListingError::PermissionDenied) => return denied(&fs_path, &display, &url_prefix),
    Err(ListingError::Failed { kind, detail }) => {
      return responses::internal_error(kind.as_str(), detail);
    }
  }
  // Not a directory. The metadata read decides between 404, the refusal of a path that is not a regular file, and the
  // file answer.
  match fs::metadata(&fs_path) {
    Err(_) => error_page::refusal(Refusal::Missing, &display, &url_prefix),
    Ok(metadata) if !metadata.is_file() => {
      error_page::refusal(Refusal::NotRegularFile, &display, &url_prefix)
    }
    // The open tells whether the server process may read the file, before the static answer opens it for its own read.
    Ok(metadata) => match File::open(&fs_path) {
      Ok(_) => {
        let view = if lines_view && metadata.len() <= lines::MAX_BYTES {
          match lines::read_bounded(&fs_path) {
            Ok(bytes) => bytes.and_then(|bytes| {
              lines::answer(&fs_path, &url_prefix, &bytes, &MIME_TYPES, method, headers)
            }),
            Err(error) => {
              return responses::internal_error(
                FailureKind::OSError.as_str(),
                format!("{display}: {error}"),
              );
            }
          }
        } else {
          None
        };
        revalidated(view.unwrap_or_else(|| answer_file(&fs_path, method, headers)))
      }
      Err(error) if error.kind() == ErrorKind::PermissionDenied => {
        denied(&fs_path, &display, &url_prefix)
      }
      Err(error) => {
        responses::internal_error(FailureKind::OSError.as_str(), format!("{display}: {error}"))
      }
    },
  }
}

/// The refusal of a path whose permissions deny the server process. A directory whose metadata the server process can
/// read is refused as unlistable. Any other entry is refused as unreadable, including an entry under a directory that
/// the server process cannot search, because its metadata is denied too.
fn denied(fs_path: &FsPath, display: &str, url_prefix: &str) -> Response {
  let is_dir = fs::metadata(fs_path).is_ok_and(|metadata| metadata.is_dir());
  let refusal = if is_dir { Refusal::DirectoryDenied } else { Refusal::EntryDenied };
  error_page::refusal(refusal, display, url_prefix)
}

/// The file answer for a regular file. The static answer honors `If-None-Match`, so a request that names the file's
/// current tag gets a 304, and an edited file answers its new bytes under a new tag. `If-Modified-Since` is removed
/// first: a date compare at whole seconds could answer 304 for a rewrite in the same second as the stored copy. The
/// static root is `/`, so the answer serves the resolved path wherever it lies.
fn answer_file(fs_path: &FsPath, method: &Method, headers: &HeaderMap) -> Response {
  let Some(route_path) = fs_path.to_str() else {
    return responses::internal_error(
      FailureKind::UnicodeEncodeError.as_str(),
      format!("{fs_path:?} is not UTF-8"),
    );
  };
  let mut headers = headers.clone();
  headers.remove(header::IF_MODIFIED_SINCE);
  static_files::serve(
    &StaticDirectory::new(PathBuf::from("/")),
    &MIME_TYPES,
    route_path,
    method,
    &headers,
  )
}

/// A successful file answer, and its 304, carries `Cache-Control: no-cache` unless the route already names a cache
/// policy. A browser then checks the file with the server before it reuses a stored copy, so an edited file shows its
/// new bytes, and an unchanged one costs a 304 with no body.
fn revalidated(mut response: Response) -> Response {
  if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
    response
      .headers_mut()
      .entry(header::CACHE_CONTROL)
      .or_insert(HeaderValue::from_static("no-cache"));
  }
  response
}

/// A run log whose plain file the compaction replaced with `<name>.zst`: the decompressed bytes answer the plain
/// path an evidence link names, as their numbered lines when `view_url` names the request path. Any other missing path, and an unreadable or empty log, answers `None` for the 404.
fn answer_compressed_run_log(
  fs_path: &FsPath,
  view_url: Option<&String>,
  method: &Method,
  headers: &HeaderMap,
) -> Option<Response> {
  if !run_logs::is_run_log_name(fs_path.file_name()?.to_str()?) {
    return None;
  }
  let bytes = run_logs::read_bytes(fs_path).ok().flatten()?;
  if let Some(view) =
    view_url.and_then(|url| lines::answer(fs_path, url, &bytes, &MIME_TYPES, method, headers))
  {
    return Some(view);
  }
  let guessed = MIME_TYPES.guess_type(&paths::display(fs_path)).unwrap_or(TEXT_PLAIN);
  let content_type = mimetypes::with_utf8_charset(guessed);
  let size = bytes.len() as u64;
  let body = if method == Method::HEAD { Body::empty() } else { Body::from(bytes.to_vec()) };
  Response::builder()
    .status(StatusCode::OK)
    .header(header::CONTENT_TYPE, content_type)
    .header(header::CONTENT_LENGTH, size)
    .body(body)
    .ok()
}

#[cfg(test)]
mod tests {
  use std::fs::Permissions;
  use std::os::unix::fs::PermissionsExt;

  use axum::body::to_bytes;
  use axum::http::Request as HttpRequest;

  use charliebot_services::hooks::FileView;
  use charliebot_services::{HookError, RuntimeHooks};

  use futures_util::future::BoxFuture;
  use nix::sys::stat::Mode;
  use percent_encoding::percent_decode_str;
  use tempfile::TempDir;

  use super::*;
  use crate::api::register;

  fn parts(method: Method, headers: &[(&str, &str)]) -> Parts {
    let mut builder = HttpRequest::builder().method(method).uri("/");
    for (name, value) in headers {
      builder = builder.header(*name, *value);
    }
    builder.body(()).expect("the request builds").into_parts().0
  }

  fn test_features(registry: RuntimeHooks) -> (TempDir, Arc<FeatureContext>) {
    let home = tempfile::tempdir().expect("a temporary home is available");
    let features = charliebot_services::test_home::features_over(home.path(), Arc::new(registry));
    (home, features)
  }

  async fn answer_text(
    features: &FeatureContext,
    parts: &Parts,
    path: &str,
  ) -> (StatusCode, String) {
    let response = answer(features, parts, path).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    (status, String::from_utf8_lossy(&body).into_owned())
  }

  /// A path below a temp dir, as the decoded text the route receives after the mount.
  fn below(dir: &TempDir, name: &str) -> String {
    dir
      .path()
      .join(name)
      .to_str()
      .expect("the temp path is UTF-8")
      .trim_start_matches('/')
      .to_string()
  }

  #[test]
  fn the_mount_is_the_one_prefix_below_which_a_path_is_routed() {
    assert_eq!(MOUNT, "/absolute_filepath");
    assert!(matches("/absolute_filepath/"));
    assert!(matches("/absolute_filepath/tmp/x.txt"));
    assert!(!matches("/absolute_filepathx/"));
  }

  #[test]
  fn the_legacy_spellings_are_not_routed() {
    assert!(!matches("/files/x"));
    assert!(!matches("/file/x"));
  }

  #[test]
  fn the_bare_prefix_is_not_routed_but_its_slashed_form_is() {
    // The server's trailing-slash redirect asks `matches` of `/absolute_filepath/`, so the bare prefix gets a 307.
    assert!(!matches("/absolute_filepath"));
    assert!(matches("/absolute_filepath/"));
  }

  #[test]
  fn register_mounts_the_router_and_lists_the_home_card() {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.files", register).expect("the package registers");
    assert_eq!(registry.routers().len(), 1);
    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].name, "File browser");
    assert_eq!(cards[0].url, "/absolute_filepath/");
    assert_eq!(cards[0].description, "Open any file on this host.");
  }

  struct Passes;

  impl FileView for Passes {
    fn view<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _request: &'a Parts,
      _path: &'a str,
    ) -> BoxFuture<'a, Result<Option<Response>, Response>> {
      Box::pin(async { Ok(None) })
    }
  }

  struct Answers(&'static str);

  impl FileView for Answers {
    fn view<'a>(
      &'a self,
      _features: &'a FeatureContext,
      _request: &'a Parts,
      _path: &'a str,
    ) -> BoxFuture<'a, Result<Option<Response>, Response>> {
      Box::pin(async { Ok(Some(responses::plain_text(StatusCode::OK, self.0))) })
    }
  }

  fn passing_package(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.file_view("passes", Arc::new(Passes))
  }

  fn answering_package(registry: &mut RuntimeHooks) -> Result<(), HookError> {
    registry.file_view("answers", Arc::new(Answers("answered")))
  }

  #[tokio::test]
  async fn the_first_file_view_that_answers_ends_the_request() {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.passes", passing_package).expect("registers");
    registry.install_package("features.answers", answering_package).expect("registers");
    let (_home, features) = test_features(registry);
    let (status, body) = answer_text(&features, &parts(Method::GET, &[]), "/no/such/file").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "answered"));
  }

  #[tokio::test]
  async fn a_missing_path_is_404_and_a_missing_path_under_a_file_is_404() {
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("plain.txt"), "x").expect("the file writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let get = parts(Method::GET, &[]);
    for missing in ["gone.txt", "plain.txt/gone.txt"] {
      let (status, body) = answer_text(&features, &get, &below(&dir, missing)).await;
      assert_eq!(status, StatusCode::NOT_FOUND);
      assert!(body.contains(Refusal::Missing.reason()), "{body}");
      assert!(body.contains(r#"<a class="parent""#), "{body}");
    }
  }

  /// A run log the compaction stored as `<name>.zst` answers the plain path an evidence link names, with the
  /// decompressed content.
  #[tokio::test]
  async fn a_compressed_run_log_answers_its_plain_path_with_the_decompressed_content() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let plain = dir.path().join("events.jsonl");
    let content = "{\"type\": \"result\"}\n{\"type\": \"assistant\"}\n";
    let compressed = run_logs::compressed_path(&plain);
    fs::write(
      &compressed,
      zstd::stream::encode_all(content.as_bytes(), 3).expect("the content compresses"),
    )
    .expect("the compressed log writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let path = below(&dir, "events.jsonl");
    let (status, body) = answer_text(&features, &parts(Method::GET, &[]), &path).await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, content));
    let head = answer(&features, &parts(Method::HEAD, &[]), &path).await;
    assert_eq!(head.status(), StatusCode::OK);
    let view = answer_text(&features, &view_parts(Method::GET, &[]), &path).await;
    assert!(view.1.contains(r#"<div id="L2">"#), "{}", view.1);
  }

  /// A compressed file that is not a run log keeps the 404 its missing plain path answers.
  #[tokio::test]
  async fn a_compressed_file_outside_the_run_logs_keeps_its_plain_path_a_404() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let plain = dir.path().join("notes.txt");
    let content = "notes";
    fs::write(
      run_logs::compressed_path(&plain),
      zstd::stream::encode_all(content.as_bytes(), 3).unwrap(),
    )
    .unwrap();
    let (_home, features) = test_features(RuntimeHooks::new());
    let (status, _) =
      answer_text(&features, &parts(Method::GET, &[]), &below(&dir, "notes.txt")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
  }

  #[tokio::test]
  async fn an_unreadable_file_is_a_403_page_on_get_and_on_head() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let locked = dir.path().join("locked.bin");
    fs::write(&locked, b"secret").expect("the file writes");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("the mode sets");
    let (_home, features) = test_features(RuntimeHooks::new());
    let path = below(&dir, "locked.bin");
    let (status, body) = answer_text(&features, &parts(Method::GET, &[]), &path).await;
    let head = answer(&features, &parts(Method::HEAD, &[]), &path).await;
    fs::set_permissions(&locked, Permissions::from_mode(0o644)).expect("the mode restores");
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains(Refusal::EntryDenied.reason()), "{body}");
    assert_eq!(head.status(), StatusCode::FORBIDDEN);
  }

  #[tokio::test]
  async fn an_unlistable_directory_and_an_entry_under_it_are_403_pages() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).expect("the dir creates");
    fs::write(locked.join("child.txt"), "x").expect("the child writes");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("the mode sets");
    let (_home, features) = test_features(RuntimeHooks::new());
    let get = parts(Method::GET, &[]);
    let listing = answer_text(&features, &get, &below(&dir, "locked")).await;
    let entry = answer_text(&features, &get, &below(&dir, "locked/child.txt")).await;
    fs::set_permissions(&locked, Permissions::from_mode(0o755)).expect("the mode restores");
    assert_eq!(listing.0, StatusCode::FORBIDDEN);
    assert!(listing.1.contains(Refusal::DirectoryDenied.reason()), "{}", listing.1);
    assert_eq!(entry.0, StatusCode::FORBIDDEN);
    assert!(entry.1.contains(Refusal::EntryDenied.reason()), "{}", entry.1);
  }

  /// The parent link of a refusal below a directory named with `#`, `?`, a space and `%` decodes to that directory,
  /// and its href holds no raw `#` or `?`.
  #[tokio::test]
  async fn the_parent_link_of_a_refusal_decodes_to_the_special_named_parent() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let parent = dir.path().join("a#b?c d%e");
    let locked = parent.join("locked");
    fs::create_dir_all(&locked).expect("the dirs create");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("the mode sets");
    let (_home, features) = test_features(RuntimeHooks::new());
    let (status, body) =
      answer_text(&features, &parts(Method::GET, &[]), &below(&dir, "a#b?c d%e/locked")).await;
    fs::set_permissions(&locked, Permissions::from_mode(0o755)).expect("the mode restores");
    assert_eq!(status, StatusCode::FORBIDDEN);
    let href = body
      .split(r#"<a class="parent" href=""#)
      .nth(1)
      .and_then(|rest| rest.split('"').next())
      .unwrap_or_else(|| panic!("the refusal links its parent: {body}"));
    assert!(!href.contains(['#', '?']), "a raw # or ? in {href}");
    let decoded = percent_decode_str(href).decode_utf8().expect("the href decodes to UTF-8");
    assert_eq!(decoded, format!("{MOUNT}{}", parent.display()));
  }

  #[tokio::test]
  async fn a_fifo_is_a_403_page_with_a_parent_link_on_get_and_on_head() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let fifo = dir.path().join("pipe");
    nix::unistd::mkfifo(&fifo, Mode::S_IRWXU).expect("the fifo makes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let path = below(&dir, "pipe");
    let (status, body) = answer_text(&features, &parts(Method::GET, &[]), &path).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains(Refusal::NotRegularFile.reason()), "{body}");
    assert!(body.contains(r#"class="parent""#), "{body}");
    let head = answer(&features, &parts(Method::HEAD, &[]), &path).await;
    assert_eq!(head.status(), StatusCode::FORBIDDEN);
  }

  #[tokio::test]
  async fn a_conditional_header_that_would_send_304_for_a_static_file_gets_the_whole_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join("notes.txt");
    fs::write(&file, "plain bytes").expect("the file writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let far_future = "Wed, 01 Jan 2031 00:00:00 GMT";
    let (status, body) = answer_text(
      &features,
      &parts(Method::GET, &[("if-modified-since", far_future)]),
      &below(&dir, "notes.txt"),
    )
    .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "plain bytes"));
  }

  fn view_parts(method: Method, headers: &[(&str, &str)]) -> Parts {
    let mut parts = parts(method, headers);
    parts.uri = "/?view=lines".parse().expect("the URI parses");
    parts
  }

  #[tokio::test]
  async fn the_lines_view_numbers_a_text_file_and_escapes_its_text_and_name() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let name = r#"a "quoted" <img src=x>'.yaml"#;
    fs::write(dir.path().join(name), "size: 4\r\n\n</div><script>x()</script> & done\n")
      .expect("the file writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let path = below(&dir, name);
    let response = answer(&features, &view_parts(Method::GET, &[]), &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
    let policy = response.headers()[header::CONTENT_SECURITY_POLICY].to_str().expect("ASCII");
    assert!(policy.starts_with("default-src 'none';") && !policy.contains("script"), "{policy}");
    assert_eq!(cache_control(&response), Some("no-cache"));
    let tag = etag_of(&response);
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    let page = String::from_utf8_lossy(&body);
    assert!(
      page.contains(r#"<div id="L1">size: 4</div><div id="L2"></div><div id="L3">&lt;/div&gt;"#)
    );
    assert!(!page.contains("<script") && !page.contains("<img"), "{page}");
    assert!(page.contains("&quot;quoted&quot; &lt;img"), "{page}");

    let again =
      answer(&features, &view_parts(Method::GET, &[("if-none-match", tag.as_str())]), &path).await;
    assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(cache_control(&again), Some("no-cache"));
    let plain = answer_text(&features, &parts(Method::GET, &[]), &path).await;
    assert!(plain.1.starts_with("size: 4\r\n"), "{}", plain.1);
  }

  /// A file with no lines view, a directory and a refused path answer the same with and without the parameter.
  #[tokio::test]
  async fn the_lines_view_leaves_other_paths_their_answer() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let too_long = vec![b'a'; usize::try_from(lines::MAX_BYTES).expect("the limit fits") + 1];
    let files: [(&str, &[u8]); 5] = [
      ("blob.bin", b"\xff\xfe\x00"),
      ("nul.txt", b"a\0b"),
      ("page.html", b"<p>page</p>"),
      ("long.txt", &too_long),
      ("locked.txt", b"secret"),
    ];
    for (name, bytes) in files {
      fs::write(dir.path().join(name), bytes).expect("the file writes");
    }
    let locked = dir.path().join("locked.txt");
    fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("the mode sets");
    let (_home, features) = test_features(RuntimeHooks::new());
    for name in files.map(|(name, _)| name).into_iter().chain(["", "gone.txt"]) {
      let path = below(&dir, name);
      let plain = answer_text(&features, &parts(Method::GET, &[]), &path).await;
      let viewed = answer_text(&features, &view_parts(Method::GET, &[]), &path).await;
      assert!(plain == viewed, "{name}: {} and {}", plain.0, viewed.0);
    }
    fs::set_permissions(&locked, Permissions::from_mode(0o644)).expect("the mode restores");
  }

  fn cache_control(response: &Response) -> Option<&str> {
    response
      .headers()
      .get(header::CACHE_CONTROL)
      .map(|value| value.to_str().expect("the policy is ASCII"))
  }

  fn etag_of(response: &Response) -> String {
    response.headers()[header::ETAG].to_str().expect("the tag is ASCII").to_string()
  }

  /// Each kind of user file answers `Cache-Control: no-cache`, on GET and on HEAD, so a browser checks the file
  /// with the server before it reuses a stored copy.
  #[tokio::test]
  async fn every_user_file_kind_answers_no_cache_on_get_and_head() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let kinds: [(&str, &[u8]); 7] = [
      ("notes.txt", b"plain text\n"),
      ("page.html", b"<p>page</p>\n"),
      ("report.csv", b"id,value\n1,old\n"),
      ("picture.png", b"\x89PNG\r\n\x1a\n"),
      ("paper.pdf", b"%PDF-1.4\n"),
      ("bundle.zip", b"PK\x03\x04"),
      ("bundle.tar.gz", b"\x1f\x8b\x08"),
    ];
    let (_home, features) = test_features(RuntimeHooks::new());
    for (name, bytes) in kinds {
      fs::write(dir.path().join(name), bytes).expect("the file writes");
      let path = below(&dir, name);
      let get = answer(&features, &parts(Method::GET, &[]), &path).await;
      assert_eq!(get.status(), StatusCode::OK, "{name}");
      assert_eq!(cache_control(&get), Some("no-cache"), "{name} on GET");
      let head = answer(&features, &parts(Method::HEAD, &[]), &path).await;
      assert_eq!(cache_control(&head), Some("no-cache"), "{name} on HEAD");
    }
  }

  /// A rewritten file answers its new bytes to the tag the browser stored, and a 304 to the tag of the new bytes.
  #[tokio::test]
  async fn a_rewritten_file_answers_new_bytes_to_the_old_tag_and_304_to_the_new_one() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join("report.csv");
    fs::write(&file, "id,value\n1,old\n").expect("the file writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let path = below(&dir, "report.csv");
    let old_tag = etag_of(&answer(&features, &parts(Method::GET, &[]), &path).await);
    let new_bytes = "id,value\n1,new and longer\n";
    fs::write(&file, new_bytes).expect("the file rewrites");
    let new_tag = etag_of(&answer(&features, &parts(Method::GET, &[]), &path).await);
    assert_ne!(new_tag, old_tag);

    let (status, body) =
      answer_text(&features, &parts(Method::GET, &[("if-none-match", old_tag.as_str())]), &path)
        .await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, new_bytes));

    let revalidate =
      answer(&features, &parts(Method::GET, &[("if-none-match", new_tag.as_str())]), &path).await;
    assert_eq!(revalidate.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(cache_control(&revalidate), Some("no-cache"));
    let body = to_bytes(revalidate.into_body(), usize::MAX).await.expect("the body reads");
    assert!(body.is_empty(), "a 304 carries no body");
  }

  /// A `Range` request on a file answers the requested bytes with the same `no-cache` policy.
  #[tokio::test]
  async fn a_range_request_answers_its_bytes_with_no_cache() {
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("notes.txt"), "plain bytes").expect("the file writes");
    let (_home, features) = test_features(RuntimeHooks::new());
    let response =
      answer(&features, &parts(Method::GET, &[("range", "bytes=0-4")]), &below(&dir, "notes.txt"))
        .await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(cache_control(&response), Some("no-cache"));
    let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
    assert_eq!(body.as_ref(), b"plain");
  }

  /// Each kind of document answers its policy on GET, on HEAD, on 304 and on a byte range, with unchanged bytes;
  /// other files answer none.
  #[tokio::test]
  async fn documents_answer_a_script_policy_and_other_files_none() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let script = script_policy::ISOLATED_POLICY;
    let none = script_policy::NO_SCRIPT_POLICY;
    let kinds: [(&str, &[u8], Option<&str>); 9] = [
      ("plain.html", b"<img src=a.png>", Some(none)),
      ("steal.html", b"<script>x()</script>", Some(script)),
      ("steal.xhtml", b"<body onload='x()'/>", Some(script)),
      ("steal.svg", b"<a><script>x()</script></a>", Some(script)),
      ("plain.svg", b"<a/>", Some(none)),
      ("plain.xml", b"<a/>", Some(none)),
      ("notes.txt", b"<script>x()</script>", None),
      ("unknown", b"<script>x()</script>", None),
      ("paper.pdf", b"%PDF-1.4\n", None),
    ];
    let (_home, features) = test_features(RuntimeHooks::new());
    let policy_of = |response: &Response| {
      response
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .map(|value| value.to_str().expect("ASCII").to_string())
    };
    for (name, bytes, expected) in kinds {
      fs::write(dir.path().join(name), bytes).expect("the file writes");
      let path = below(&dir, name);
      let get = answer(&features, &parts(Method::GET, &[]), &path).await;
      assert_eq!(policy_of(&get).as_deref(), expected, "{name}");
      let tag = etag_of(&get);
      let body = to_bytes(get.into_body(), usize::MAX).await.expect("the body reads");
      assert_eq!(body.as_ref(), bytes, "{name}");
      for headers in [[("if-none-match", tag.as_str())], [("range", "bytes=0-1")]] {
        let again = answer(&features, &parts(Method::GET, &headers), &path).await;
        assert_eq!(policy_of(&again).as_deref(), expected, "{name} {headers:?}");
      }
      let head = answer(&features, &parts(Method::HEAD, &[]), &path).await;
      assert_eq!(policy_of(&head).as_deref(), expected, "{name} on HEAD");
    }
    let refusal = answer(&features, &parts(Method::GET, &[]), &below(&dir, "gone")).await;
    assert_eq!(policy_of(&refusal).as_deref(), Some(none));
  }

  /// A route's own cache policy is kept, and a failure answer gets none.
  #[test]
  fn revalidated_keeps_a_policy_the_route_sets_and_leaves_a_failure_alone() {
    let stricter = Response::builder()
      .status(StatusCode::OK)
      .header(header::CACHE_CONTROL, "no-store")
      .body(Body::empty())
      .expect("the response builds");
    assert_eq!(cache_control(&revalidated(stricter)), Some("no-store"));
    let failure = Response::builder()
      .status(StatusCode::NOT_FOUND)
      .body(Body::empty())
      .expect("the response builds");
    assert_eq!(cache_control(&revalidated(failure)), None);
  }
}
