use std::path::Path;
use std::process::Command;

use axum::body::Body;
use charliebot_services::templating::Templating;
use http::{Method, Request};
use http_body_util::BodyExt;
use tower::ServiceExt;

use super::*;
use crate::composition::composed_app_at_with_mounts;
use crate::routes::asset_version::{ASSET_VERSION_HEADER, stamp_asset_version};
use crate::state::StaticMount;

/// A static answer names the version the server's templating computes, the one a page's own version matches.
#[test]
fn a_static_answer_names_the_static_asset_version() {
  let repo_root = tempfile::tempdir().expect("temporary repo root");
  let templating = Templating::new(repo_root.path(), repo_root.path(), &[], None);
  let mut response = Response::new(Body::empty());
  stamp_asset_version(&mut response, &templating);
  let expected = templating.static_asset_version().expect("the version reads the empty tree");
  assert_eq!(response.headers()[ASSET_VERSION_HEADER], expected.as_str());
}

fn git(repo: &Path, args: &[&str]) {
  let identity = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
  let status = Command::new("git").arg("-C").arg(repo).args(identity).args(args).status();
  assert!(status.expect("git runs").success(), "git {args:?}");
}

/// Commits `script` as `web/static/a.js` and answers the asset version of that checkout.
fn release(repo: &Path, script: &str) -> String {
  std::fs::write(repo.join("web/static/a.js"), script).unwrap();
  git(repo, &["add", "-A"]);
  git(repo, &["commit", "-q", "--allow-empty", "-m", "release"]);
  Templating::new(repo, repo, &[], None).static_asset_version().unwrap()
}

/// The route needs no login, so what it reads from git is a served static file of the release's own history and
/// nothing else.
#[tokio::test]
async fn a_page_of_an_earlier_release_gets_that_releases_file_and_no_request_reaches_another_file()
{
  let home = tempfile::tempdir().unwrap();
  let repo = tempfile::tempdir().unwrap();
  let root = repo.path();
  std::fs::create_dir_all(root.join("web/static")).unwrap();
  std::fs::write(root.join("secret.js"), "secret").unwrap();
  git(root, &["init", "-q", "-b", "main"]);
  std::fs::write(root.join("web/static/a.js.br"), "one, coded").unwrap();
  let old = release(root, "one");
  git(root, &["checkout", "-q", "-b", "side"]);
  let outside = release(root, "side");
  git(root, &["checkout", "-q", "main"]);
  std::fs::remove_file(root.join("web/static/a.js.br")).unwrap();
  std::fs::write(root.join("web/static/b.js"), "new file").unwrap();
  let same = release(root, "two");
  let current = release(root, "two");
  let (app, _features) =
    composed_app_at_with_mounts(home.path(), root, StaticMount::app_mounts(root, &[]));
  let send = async |method: Method, uri: String, header: Option<(&str, &str)>| {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some((name, value)) = header {
      request = request.header(name, value);
    }
    let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    let (parts, body) = response.into_parts();
    let text = String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned();
    (parts, text)
  };
  let get = async |uri: String| {
    let (parts, text) = send(Method::GET, uri, None).await;
    let version = parts.headers.get(ASSET_VERSION_HEADER).map(|v| v.to_str().unwrap().to_string());
    (parts.status.as_u16(), version, text)
  };
  let todays = (200, Some(current.clone()), "two".to_string());

  let asked = format!("/static/a.js?v={old}");
  assert_eq!(get(asked.clone()).await, (200, Some(old.clone()), "one".to_string()));
  let (parts, text) = send(Method::GET, asked.clone(), Some(("accept-encoding", "br"))).await;
  assert_eq!(
    (parts.headers["content-encoding"].to_str().unwrap(), text.as_str()),
    ("br", "one, coded")
  );
  assert!(parts.headers["content-type"].to_str().unwrap().contains("javascript"));
  let etag = parts.headers["etag"].to_str().unwrap().to_string();
  let revalidation = Some(("if-none-match", etag.as_str()));
  let (parts, _) = send(Method::GET, asked.clone(), revalidation).await;
  assert_eq!(parts.status.as_u16(), 200, "the brotli tag does not answer for the plain body");
  let (parts, text) = send(Method::HEAD, asked.clone(), None).await;
  assert_eq!((parts.headers["content-length"].to_str().unwrap(), text.as_str()), ("3", ""));
  let plain_tag = parts.headers["etag"].to_str().unwrap().to_string();
  let (parts, _) = send(Method::GET, asked, Some(("if-none-match", plain_tag.as_str()))).await;
  assert_eq!(parts.status.as_u16(), 304);

  // The same static files under another commit: the current file, under the asked version.
  let digest = current.rsplit('-').next().unwrap();
  assert_eq!(get(format!("/static/a.js?v=0000000-01-02-{digest}")).await, todays);
  assert_eq!(get(format!("/static/a.js?v={same}")).await, (200, Some(same), "two".to_string()));

  let old_digest = old.rsplit('-').next().unwrap();
  for refused in [
    format!("0000000-01-02-{old_digest}"),
    outside,
    "--output=x-01-02-000000000000".to_string(),
    "HEAD".to_string(),
    format!("{old}-x"),
  ] {
    assert_eq!(get(format!("/static/a.js?v={refused}")).await, todays, "{refused}");
  }
  // A file the asked commit does not hold.
  assert_eq!(get(format!("/static/b.js?v={old}")).await.1, Some(current.clone()));
  for path in ["../../secret.js", "%2e%2e/%2e%2e/secret.js", "js/../../../secret.js"] {
    let (status, _, text) = get(format!("/static/{path}?v={old}")).await;
    assert_eq!(status, 404, "{path}: {text}");
  }
}
