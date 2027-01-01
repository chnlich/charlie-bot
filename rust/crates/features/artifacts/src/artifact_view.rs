//! The file server's session artifact view: comment UI injection, the script policy and the `?diff=` plan comparison.
//!
//! The default view runs the server's scripts only, each tagged with the answer's nonce. `?scripts=isolated` runs the
//! page's own scripts with no origin and adds none of the server's.
//!
//! HEAD answers GET's status, type and cache policy without building the page. It sends no policy, because the default
//! view's carries a one-time nonce and depends on the parsed page, and no length, because only the build knows it.

use std::convert::Infallible;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_compat::mimetypes;
use charliebot_compat::mimetypes_table::TEXT_HTML;
use charliebot_compat::responses;
use charliebot_compat::urlquote::query_value;
use charliebot_core::paths;
use charliebot_core::text_repr;
use charliebot_html::script_policy::{self, ISOLATED_POLICY};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::FileView;
use charliebot_services::pages::STATIC_URL_PREFIX;
use charliebot_store::layout::ARTIFACTS_DIR_NAME;
use charliebot_store::metadata::{SessionMetadata, TaskProfile};
use futures_util::future::BoxFuture;
use http::{HeaderValue, Method, StatusCode, header};

use crate::{draft_card_page, plan_diff, view_policy};

const DIFF_TARGET_DETAIL: &str = "diff target is not a session artifact page: ";
const DIFF_BASE_NOT_FOUND_DETAIL: &str = "diff base not found: ";
/// The comment before the server's tags. A start tag, quote or comment that the page leaves open ends inside it, so the
/// page cannot take the nonce of the first tag.
const TAG_GUARD: &str = "<!--\x22\x27>-->";
const DIFF_BASE_INVALID_DETAIL: &str = "diff base is not a session artifact page: ";
type ViewError = Box<Response>;
type ViewResult<T> = Result<T, ViewError>;

pub(crate) struct ArtifactView;

impl FileView for ArtifactView {
  fn view<'a>(
    &'a self,
    features: &'a FeatureContext,
    request: &'a Parts,
    path: &'a str,
  ) -> BoxFuture<'a, Result<Option<Response>, Response>> {
    Box::pin(async move { serve(features, request, path).await.map_err(|response| *response) })
  }
}

async fn serve(
  features: &FeatureContext,
  request: &Parts,
  path: &str,
) -> ViewResult<Option<Response>> {
  let diff_param = request.uri.query().and_then(|query| query_value(query, "diff"));
  if diff_param.is_none() && !path.to_lowercase().ends_with(".html") {
    return Ok(None);
  }

  let config = features
    .config
    .get()
    .map_err(|error| internal_error(responses::CONFIG_ERROR_CLASS, error.to_string()))?;
  let sessions_dir = config.sessions_dir();
  let target_path = path.to_owned();
  let target_diff = diff_param.clone();
  let resolved = tokio::task::spawn_blocking(move || {
    resolve_target(&sessions_dir, &target_path, target_diff.as_deref())
  })
  .await
  .map_err(|error| internal_error("RuntimeError", error.to_string()))??;
  let Some((target_path, session_id)) = resolved else {
    return Ok(None);
  };

  // HEAD reads the same files as GET, so a missing diff base or an unreadable page keeps its status.
  let base_text = if let Some(base_param) = diff_param {
    let base_sessions_dir = config.sessions_dir();
    let base_session = session_id.clone();
    let base_text = tokio::task::spawn_blocking(move || {
      read_diff_base(&base_sessions_dir, &base_session, &base_param)
    })
    .await
    .map_err(|error| internal_error("RuntimeError", error.to_string()))??;
    Some(base_text)
  } else {
    None
  };
  let page_text = read_target_text(target_path).await?;
  if request.method == Method::HEAD {
    return Ok(Some(head_response()));
  }
  let html = match base_text {
    Some(base_text) => plan_diff::annotate(&base_text, &page_text)
      .map_err(|error| internal_error("ValueError", error))?,
    None => page_text,
  };
  if request.uri.query().and_then(|query| query_value(query, "scripts")).as_deref()
    == Some("isolated")
  {
    return Ok(Some(html_response(html, ISOLATED_POLICY)));
  }
  // A page that does not parse goes out as it is, with the strip.
  let (html, own_scripts) = match script_policy::read_scripts(&html, view_policy::math_scripts())
    .map(|page| (page.html.into_owned(), !page.own.is_empty()))
  {
    Ok(read) => read,
    Err(_) => (html, true),
  };
  let (comment_version, artifact_version) = asset_versions(features)?;
  let icon_script = artifact_icon_script(features)?;
  let metadata = features
    .store
    .get_session(&session_id)
    .await
    .map_err(|error| internal_error("RuntimeError", error.to_string()))?;
  // A page can outlive its session metadata. The comment endpoint reports the missing session on send.
  let comment_session_id =
    metadata.as_ref().map_or(session_id.as_str(), |meta| comment_target(&session_id, meta));
  let nonce = view_policy::new_nonce();
  let has_card = draft_card_page::has_card(&html);
  let extra = if has_card { draft_card_page::CARD_DIRECTIVES } else { "" };
  let body = inject_artifact_ui(
    &html,
    comment_session_id,
    &comment_version,
    &artifact_version,
    &icon_script,
    &nonce,
    PageTags { own_scripts, has_card },
  );
  Ok(Some(html_response(body, &view_policy::nonce_policy(&nonce, extra))))
}

fn comment_target<'a>(session_id: &'a str, metadata: &'a SessionMetadata) -> &'a str {
  match metadata.profile {
    TaskProfile::Worker => metadata.task_parent_id.as_deref().unwrap_or(session_id),
    TaskProfile::Manager => session_id,
  }
}

pub(crate) fn resolve_target(
  sessions_dir: &Path,
  path: &str,
  diff_param: Option<&str>,
) -> ViewResult<Option<(PathBuf, String)>> {
  let fs_path = paths::realpath(&Path::new("/").join(path));
  let session_id =
    if is_html_path(&fs_path) { artifact_session_id(sessions_dir, &fs_path) } else { None };

  let Some(_diff_param) = diff_param else {
    let Some(session_id) = session_id else { return Ok(None) };
    return Ok(
      fs::metadata(&fs_path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|_| (fs_path, session_id)),
    );
  };

  let metadata = match fs::metadata(&fs_path) {
    Ok(metadata) => Some(metadata),
    Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
      return Ok(None);
    }
    Err(error) if error.kind() == ErrorKind::PermissionDenied => None,
    Err(error) => {
      return Err(internal_error("OSError", format!("{}: {error}", fs_path.display())));
    }
  };
  let Some(session_id) =
    session_id.filter(|_| metadata.as_ref().is_some_and(|value| !value.is_dir()))
  else {
    return Err(http_error(
      StatusCode::BAD_REQUEST,
      format!("{DIFF_TARGET_DETAIL}{}", fs_path.display()),
    ));
  };
  Ok(Some((fs_path, session_id)))
}

pub(crate) fn artifact_session_id(sessions_dir: &Path, fs_path: &Path) -> Option<String> {
  let root = paths::realpath(sessions_dir);
  let relative = fs_path.strip_prefix(root).ok()?;
  if fs_path.parent()?.file_name()?.to_str()? != ARTIFACTS_DIR_NAME {
    return None;
  }
  let mut parts = relative.components();
  let session_id = parts.next()?.as_os_str().to_str()?;
  if parts.count() < 2 {
    return None;
  }
  Some(session_id.to_owned())
}

fn is_html_path(path: &Path) -> bool {
  path
    .extension()
    .and_then(|extension| extension.to_str())
    .is_some_and(|extension| extension.eq_ignore_ascii_case("html"))
}

fn resolve_diff_base(
  sessions_dir: &Path,
  session_id: &str,
  diff_param: &str,
) -> ViewResult<PathBuf> {
  let candidate = paths::realpath(&sessions_dir.join(session_id).join(diff_param));
  if !is_html_path(&candidate) || artifact_session_id(sessions_dir, &candidate).is_none() {
    return Err(http_error(
      StatusCode::BAD_REQUEST,
      format!("{DIFF_BASE_INVALID_DETAIL}{diff_param}"),
    ));
  }
  Ok(candidate)
}

fn read_diff_base(sessions_dir: &Path, session_id: &str, diff_param: &str) -> ViewResult<String> {
  let candidate = resolve_diff_base(sessions_dir, session_id, diff_param)?;
  match fs::read_to_string(&candidate) {
    Ok(text) => Ok(text),
    Err(error) if error.kind() == ErrorKind::InvalidData => {
      Err(internal_error("UnicodeDecodeError", error.to_string()))
    }
    Err(_) => Err(http_error(
      StatusCode::NOT_FOUND,
      format!("{DIFF_BASE_NOT_FOUND_DETAIL}{}", candidate.display()),
    )),
  }
}

async fn read_target_text(path: PathBuf) -> ViewResult<String> {
  tokio::task::spawn_blocking(move || match fs::read_to_string(&path) {
    Ok(text) => Ok(text),
    Err(error) if error.kind() == ErrorKind::InvalidData => {
      Err(internal_error("UnicodeDecodeError", error.to_string()))
    }
    Err(error) => Err(internal_error("OSError", format!("{}: {error}", path.display()))),
  })
  .await
  .map_err(|error| internal_error("RuntimeError", error.to_string()))?
}

fn asset_versions(features: &FeatureContext) -> ViewResult<(String, String)> {
  let templating = &features.services.templating;
  let comment_version = templating
    .static_asset_version()
    .map_err(|error| internal_error("OSError", error.to_string()))?;
  let artifact_version = templating
    .static_asset_version()
    .map_err(|error| internal_error("OSError", error.to_string()))?;
  Ok((comment_version, artifact_version))
}

fn artifact_icon_script(features: &FeatureContext) -> ViewResult<String> {
  let templating = &features.services.templating;
  let icons =
    templating.icons().map_err(|error| internal_error("ValueError", error.to_string()))?;
  icons
    .script(Some(&[
      "comment",
      "close",
      "done",
      "send",
      "expand-down",
      "expand-up",
      "disclosure",
      "disclosure-open",
      "more",
      "waiting-on-you",
    ]))
    .map_err(|error| internal_error("ValueError", error.to_string()))
}

/// What the page holds that changes its injected tags.
#[derive(Clone, Copy, Default)]
struct PageTags {
  /// The policy stops scripts of the page's own.
  own_scripts: bool,
  /// The page holds a draft card link.
  has_card: bool,
}

fn inject_artifact_ui(
  html: &str,
  session_id: &str,
  comment_version: &str,
  artifact_version: &str,
  icon_script: &str,
  nonce: &str,
  page: PageTags,
) -> String {
  let mut encoded_session_id = String::with_capacity(session_id.len() + 2);
  text_repr::write_ascii_json_str(&mut encoded_session_id, session_id);
  let inline = |code: &str| format!("<script nonce=\"{nonce}\">{code}</script>");
  let file = |path: &str, version: &str| {
    format!("<script nonce=\"{nonce}\" src={STATIC_URL_PREFIX}{path}?v={version}></script>")
  };
  // The off-line flag tells the comment layer that the policy stops this page's own scripts.
  let scripts_off = if page.own_scripts { "window.__cbcScriptsOff=true;" } else { "" };
  let mut tags = Vec::new();
  if page.has_card {
    tags.push(file("features/drafts/draft-card.js", artifact_version));
  }
  tags.extend([
    inline(icon_script),
    file("js/icons.js", comment_version),
    inline(&format!("window.__cbcServerSessionId={encoded_session_id};{scripts_off}")),
  ]);
  for path in ["js/chat/pending-send.js", "js/comment_post.js", "js/reply_shortcuts.js"] {
    tags.push(file(path, comment_version));
  }
  for name in [
    "fork-counts",
    "copy-control",
    "artifact-comments",
    "artifact-comments-objects",
    "artifact-comments-blocks",
    "artifact-linked-section",
    "artifact-comments-tray",
    "artifact-comments-notice",
    "artifact-comments-ask",
    "artifact-comments-changed",
    "artifact-comments-marks",
    "artifact-comments-selection",
    "artifact-comments-install",
  ] {
    tags.push(file(&format!("features/artifacts/{name}.js"), artifact_version));
  }
  let tags = format!("{TAG_GUARD}{}", tags.join("\n"));
  match html.rfind("</body>") {
    Some(index) => format!("{}{}\n{}", &html[..index], tags, &html[index..]),
    None => format!("{html}\n{tags}\n"),
  }
}

fn internal_error(error_type: &str, detail: String) -> ViewError {
  Box::new(responses::internal_error(error_type, detail))
}

fn http_error(status: StatusCode, detail: String) -> ViewError {
  Box::new(responses::http_exception_with_detail(status, &detail))
}

fn html_response(body: String, policy: &str) -> Response {
  let mut response = no_store(responses::html(body));
  response.headers_mut().insert(
    header::CONTENT_SECURITY_POLICY,
    HeaderValue::from_str(policy).expect("a script policy is ASCII"),
  );
  response
}

/// The body is an empty stream of unknown size, so no layer above declares `Content-Length: 0` for the page.
fn head_response() -> Response {
  let body = Body::from_stream(futures_util::stream::empty::<Result<Vec<u8>, Infallible>>());
  let mut response = Response::new(body);
  let content_type = mimetypes::with_utf8_charset(TEXT_HTML);
  response.headers_mut().insert(
    header::CONTENT_TYPE,
    HeaderValue::from_str(&content_type).expect("a media type is ASCII"),
  );
  no_store(response)
}

fn no_store(mut response: Response) -> Response {
  response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
  response
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::Path;

  use axum::body::{Body, to_bytes};
  use axum::http::Request;

  use super::*;
  use crate::test_support::features;

  fn request(uri: &str) -> Parts {
    Request::builder().uri(uri).body(Body::empty()).expect("the request builds").into_parts().0
  }

  fn route_path(path: &Path) -> String {
    path.strip_prefix("/").expect("temporary paths are absolute").to_string_lossy().into_owned()
  }

  fn write_page(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("a page has a parent"))
      .expect("the page directory is created");
    fs::write(path, text).expect("the page writes");
  }

  async fn response_body(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("the response body reads");
    String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8")
  }

  async fn invoke(
    features: &FeatureContext,
    path: &str,
    uri: &str,
  ) -> Result<Option<Response>, Box<Response>> {
    ArtifactView.view(features, &request(uri), path).await.map_err(Box::new)
  }

  #[test]
  fn comment_icons_are_in_the_artifact_table() {
    let (_home, features) = features();
    let script = artifact_icon_script(&features).unwrap();
    let table: serde_json::Value = serde_json::from_str(
      script.strip_prefix("window.CB_ICON_TABLE = ").unwrap().trim_end_matches(";\n"),
    )
    .unwrap();
    let dir = crate::test_support::repo_root().join("web/features/artifacts/static");
    let call = regex::Regex::new(r"\b(?:setIcon\s*\([^,]+,|cbIcon\s*\()([^,)]*)").unwrap();
    let literal = regex::Regex::new(r#"^['"]([^'"]+)['"]$"#).unwrap();
    let mut used = std::collections::BTreeSet::new();
    for entry in fs::read_dir(dir).unwrap() {
      let path = entry.unwrap().path();
      let name = path.file_name().unwrap().to_str().unwrap();
      if !name.starts_with("artifact-comments") || !name.ends_with(".js") {
        continue;
      }
      let source = fs::read_to_string(&path).unwrap();
      for args in call.captures_iter(&source) {
        let key = args[1].trim();
        if key == "meaning" {
          continue;
        }
        let choices = key.split_once('?').map_or(key, |(_, choices)| choices);
        for choice in choices.split(':').map(str::trim).filter(|s| *s != "null") {
          let key = literal.captures(choice).unwrap_or_else(|| panic!("{name}: {choice}"));
          used.insert(key[1].to_owned());
        }
      }
    }
    assert!(!used.is_empty());
    used.retain(|key| table.get(key).is_none());
    assert!(used.is_empty(), "missing artifact icons: {used:?}");
  }

  #[test]
  fn comments_target_a_workers_parent_and_a_managers_own_session() {
    let mut worker = SessionMetadata::new("worker", "Worker", TaskProfile::Worker);
    worker.task_parent_id = Some("parent".to_string());
    assert_eq!(comment_target("worker", &worker), "parent");

    let mut manager = SessionMetadata::new("manager", "Manager", TaskProfile::Manager);
    manager.task_parent_id = Some("parent".to_string());
    assert_eq!(comment_target("manager", &manager), "manager");

    worker.task_parent_id = None;
    assert_eq!(comment_target("worker", &worker), "worker");
  }

  #[test]
  fn ui_injection_puts_the_guard_before_the_nonce_tags_and_flags_own_scripts() {
    let inject = |html: &str, own_scripts| {
      let page = PageTags { own_scripts, has_card: false };
      inject_artifact_ui(html, "S", "v1", "v2", "icons();", "N", page)
    };
    let spliced = inject("<body>one</body>tail</body>", false);
    assert!(spliced.starts_with(&format!("<body>one</body>tail{TAG_GUARD}<script nonce=\"N\">")));
    assert!(spliced.ends_with("\n</body>"));
    let appended = inject("<p>page</p>", true);
    assert!(appended.starts_with(&format!("<p>page</p>\n{TAG_GUARD}<script")));
    assert_eq!(
      appended.matches("<script").count(),
      appended.matches("<script nonce=\"N\"").count()
    );
    assert!(appended.contains("window.__cbcScriptsOff=true;"));
    assert!(!spliced.contains("__cbcScriptsOff"));
  }

  #[test]
  fn injected_script_keeps_json_ascii_escapes_for_unicode_session_ids() {
    let html = inject_artifact_ui(
      "<body>page</body>",
      "计划😀",
      "v1",
      "v2",
      "x();",
      "N",
      PageTags::default(),
    );

    assert!(html.contains(r#"window.__cbcServerSessionId="\u8ba1\u5212\ud83d\ude00";"#));
  }

  fn policy_of(response: &Response) -> String {
    response.headers()[header::CONTENT_SECURITY_POLICY].to_str().expect("ASCII").to_string()
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn the_default_view_has_a_fresh_nonce_and_the_isolated_view_a_sandbox_without_server_scripts()
   {
    let (home, features) = features();
    let page = home.path().join("sessions/S/artifacts/plan.html");
    write_page(&page, "<body><script>go()</script></body>");
    let path = route_path(&page);
    let mut policies = Vec::new();
    for _ in 0..2 {
      let response = invoke(&features, &path, "/").await.expect("answers").unwrap();
      let policy = policy_of(&response);
      assert!(!policy.contains("'self'") && !policy.contains("'unsafe-inline'"), "{policy}");
      assert!(policy.contains("base-uri 'none'; form-action 'none'; object-src 'none'"));
      let nonce = policy.split("'nonce-").nth(1).and_then(|rest| rest.split('\'').next()).unwrap();
      assert!(response_body(response).await.contains(&format!("<script nonce=\"{nonce}\">")));
      policies.push(policy);
    }
    assert_ne!(policies[0], policies[1]);
    let isolated = invoke(&features, &path, "/?scripts=isolated").await.expect("answers").unwrap();
    assert_eq!(policy_of(&isolated), ISOLATED_POLICY);
    assert!(!ISOLATED_POLICY.contains("allow-same-origin"));
    assert_eq!(response_body(isolated).await, "<body><script>go()</script></body>");
  }

  #[test]
  fn a_repeated_diff_parameter_takes_its_last_value_like_starlette() {
    let parts = request("/?diff=a&diff=b");
    let query = parts.uri.query().expect("the request has a query");
    assert_eq!(query_value(query, "diff").as_deref(), Some("b"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_session_artifact_page_gets_ui_and_no_store_headers() {
    let (home, features) = features();
    let page = home.path().join("sessions/S/artifacts/plan.html");
    let source = "<html><body><h1>Plan</h1></body></html>";
    write_page(&page, source);
    let result = invoke(&features, &route_path(&page), "/").await.expect("the view answers");
    let response = result.expect("the artifact page is handled");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!response.headers().contains_key(header::LAST_MODIFIED));
    let body = response_body(response).await;
    assert!(body.starts_with("<html><body><h1>Plan</h1>"));
    assert!(body.contains("features/artifacts/artifact-comments-install.js"));
  }

  #[tokio::test]
  async fn a_page_with_a_draft_card_runs_only_the_nonced_server_scripts() {
    let (home, features) = features();
    let page = home.path().join("sessions/S/artifacts/waiting_a.html");
    write_page(
      &page,
      r#"<body><p><a class="draft-card" href="/?session=S#draft-d1">x</a></p></body>"#,
    );
    let mut nonces = Vec::new();
    for _ in 0..2 {
      let response =
        invoke(&features, &route_path(&page), "/").await.expect("the view answers").unwrap();
      let policy =
        response.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_string();
      let nonce = policy.split("'nonce-").nth(1).unwrap().split('\'').next().unwrap().to_string();
      let body = response_body(response).await;
      assert_eq!(
        body.matches("<script").count(),
        body.matches(&format!("nonce=\"{nonce}\"")).count()
      );
      assert!(body.contains("features/drafts/draft-card.js"));
      nonces.push(nonce);
    }
    assert_ne!(nonces[0], nonces[1]);
    // The isolated view runs no script of the server's, so the card stays the plain link.
    let isolated =
      invoke(&features, &route_path(&page), "/?scripts=isolated").await.expect("answers").unwrap();
    assert_eq!(policy_of(&isolated), ISOLATED_POLICY);
    assert!(!response_body(isolated).await.contains("<script"));

    let plain = home.path().join("sessions/S/artifacts/waiting_b.html");
    write_page(&plain, r#"<body><p><a href="/?session=S#draft-d1">x</a></p></body>"#);
    let response =
      invoke(&features, &route_path(&plain), "/").await.expect("the view answers").unwrap();
    assert!(!policy_of(&response).contains("frame-src"));
  }

  #[tokio::test]
  async fn head_answers_the_status_type_and_cache_policy_of_get_with_no_length() {
    let (home, features) = features();
    let page = home.path().join("sessions/S/artifacts/plan.html");
    write_page(&page, "<body>Plan</body>");
    let binary = home.path().join("sessions/S/artifacts/binary.html");
    fs::write(&binary, [0xff]).expect("the page writes");
    let missing_base = "/?diff=artifacts%2Fmissing.html";
    for (path, uri) in [(&page, "/"), (&page, missing_base), (&binary, "/")] {
      let path = route_path(path);
      let mut parts = request(uri);
      let mut answers = Vec::new();
      for method in [Method::GET, Method::HEAD] {
        parts.method = method;
        let response = match ArtifactView.view(&features, &parts, &path).await {
          Ok(response) => response.expect("the artifact page is handled"),
          Err(response) => response,
        };
        answers.push(response);
      }
      let [get, head] = <[Response; 2]>::try_from(answers).expect("two answers");
      assert_eq!(head.status(), get.status(), "{uri}");
      for name in [header::CONTENT_TYPE, header::CACHE_CONTROL] {
        assert_eq!(head.headers().get(&name), get.headers().get(&name), "{uri} {name}");
      }
      if head.status() == StatusCode::OK {
        assert!(!head.headers().contains_key(header::CONTENT_LENGTH));
        assert_eq!(axum::body::HttpBody::size_hint(head.body()).exact(), None);
        assert_eq!(response_body(head).await, "");
      }
    }
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_nested_artifact_uses_the_first_session_directory() {
    let (home, features) = features();
    let page = home.path().join("sessions/S/threads/T/sub/artifacts/plan.html");
    write_page(&page, "<body>Plan</body>");
    let response =
      invoke(&features, &route_path(&page), "/").await.expect("the view answers").unwrap();
    assert!(response_body(response).await.contains("window.__cbcServerSessionId=\"S\";"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn paths_outside_session_artifacts_and_non_html_paths_pass_through() {
    let (home, features) = features();
    let outside = home.path().join("workspace/artifacts/outside.html");
    write_page(&outside, "<body>Outside</body>");
    let plain = home.path().join("sessions/S/artifacts/notes.txt");
    write_page(&plain, "plain text");
    assert!(
      invoke(&features, &route_path(&outside), "/")
        .await
        .expect("the view checks the path")
        .is_none()
    );
    assert!(
      invoke(&features, &route_path(&plain), "/")
        .await
        .expect("the view checks the path")
        .is_none()
    );
    assert!(invoke(&features, "", "/").await.expect("the view checks the path").is_none());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn diff_answers_annotated_html_with_the_comment_layer() {
    let (home, features) = features();
    let base = home.path().join("sessions/S/artifacts/plan_01.html");
    let target = home.path().join("sessions/S/artifacts/plan_02.html");
    write_page(&base, "<html><body><p>hello world</p></body></html>");
    let target_text = "<html><body><p>hello brave world</p></body></html>";
    write_page(&target, target_text);
    let response = invoke(&features, &route_path(&target), "/?diff=artifacts%2Fplan_01.html")
      .await
      .expect("the view answers")
      .unwrap();
    let body = response_body(response).await;
    assert!(body.contains("<ins class=\"cbd-ins\">brave</ins>"));
    assert!(body.contains("data-cbd-header=\"This version · vs previous\""));
    assert!(body.contains("window.__cbcServerSessionId=\"S\";"));
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn missing_diff_target_passes_to_the_file_server_before_diff_validation() {
    let (home, features) = features();
    let missing = home.path().join("sessions/S/artifacts/missing.html");
    let result =
      invoke(&features, &route_path(&missing), "/?diff=notes.txt").await.expect("the view passes");
    assert!(result.is_none());
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn diff_target_directories_and_outside_pages_are_bad_requests() {
    let (home, features) = features();
    let directory = home.path().join("sessions/S/artifacts/directory.html");
    fs::create_dir_all(&directory).expect("the target directory is created");
    let result = invoke(&features, &route_path(&directory), "/?diff=artifacts%2Fbase.html").await;
    let response = result.expect_err("a directory target is rejected");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response_body(*response).await.contains("diff target is not a session artifact page:"));

    let outside = home.path().join("workspace/artifacts/outside.html");
    write_page(&outside, "<body>Outside</body>");
    let response = invoke(&features, &route_path(&outside), "/?diff=artifacts%2Fbase.html")
      .await
      .expect_err("an outside target is rejected");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn invalid_and_missing_diff_bases_keep_their_status_and_details() {
    let (home, features) = features();
    let target = home.path().join("sessions/S/artifacts/plan.html");
    write_page(&target, "<body>Plan</body>");
    let invalid = invoke(&features, &route_path(&target), "/?diff=notes%2Fbase.html")
      .await
      .expect_err("a non-artifact base is rejected");
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(
      response_body(*invalid)
        .await
        .contains("diff base is not a session artifact page: notes/base.html")
    );

    let missing = invoke(&features, &route_path(&target), "/?diff=artifacts%2Fmissing.html")
      .await
      .expect_err("a missing base is a 404");
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(response_body(*missing).await.contains("diff base not found:"));
  }
}
