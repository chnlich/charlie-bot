//! The viewer and the merged route through the router the trace package registers. Each documented trace link form
//! loads its trace, and a missing trace answers 404.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use charliebot_compat::file_urls::FILE_SERVER_MOUNT;
use charliebot_core::config::CONFIG_FILENAME;
use charliebot_services::backend::Env;
use charliebot_services::test_home::features_at;
use charliebot_services::{FeatureContext, RuntimeHooks};
use flate2::read::GzDecoder;
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use tower::ServiceExt;

use super::*;

const TRACE_A: &str =
  r#"{"traceEvents":[{"ph":"X","pid":1,"tid":1,"ts":0,"dur":5,"name":"span_a"}]}"#;
const TRACE_B: &str =
  r#"{"traceEvents":[{"ph":"X","pid":1,"tid":1,"ts":0,"dur":7,"name":"span_b"}]}"#;

#[test]
fn query_and_path_helpers_keep_order_and_encoding() {
  let query = query_pairs(Some("trace=one&trace=two+words&slim=No&slim=yes"));
  assert_eq!(
    query
      .iter()
      .filter(|(name, _)| name == "trace")
      .map(|(_, value)| value.as_str())
      .collect::<Vec<_>>(),
    vec!["one", "two words"]
  );
  assert_eq!(last_value(&query, "slim"), Some("yes"));
  assert!(GlobMatcher::new("trace_rank[0-9].json").is_match("trace_rank2.json"));
  assert!(GlobMatcher::new("*.json").is_match("trace.json"));
  assert!(!GlobMatcher::new("*.json").is_match("trace.JSON"));
}

#[test]
fn trace_input_preserves_mount_and_absolute_file_urls() {
  assert_eq!(
    trace_input("/absolute_filepath/tmp/a.json"),
    ("/absolute_filepath/tmp/a.json".to_string(), Some(PathBuf::from("/tmp/a.json")))
  );
  assert_eq!(
    trace_input("/tmp/a.json"),
    ("/absolute_filepath/tmp/a.json".to_string(), Some(PathBuf::from("/tmp/a.json")))
  );
  assert_eq!(
    trace_input("https://example.invalid/a.json"),
    ("https://example.invalid/a.json".to_string(), None)
  );
}

/// The checkout, which holds the web templates the viewer renders.
fn repo_root() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
}

/// A home whose traces directory holds two traces and one file that is not a trace, served through the router.
struct Harness {
  _home: TempDir,
  router: Router,
  traces: PathBuf,
}

impl Harness {
  fn new() -> Harness {
    let home = tempdir().unwrap();
    let traces = home.path().join("traces");
    fs::create_dir_all(&traces).unwrap();
    fs::write(traces.join("trace_a.json"), TRACE_A).unwrap();
    fs::write(traces.join("trace_b.json"), TRACE_B).unwrap();
    fs::write(traces.join("notes.txt"), "not a trace").unwrap();
    fs::write(home.path().join(CONFIG_FILENAME), "backends:\n  options: []\n").unwrap();
    let mut registry = RuntimeHooks::new();
    registry.add_page_package("features.trace").expect("the trace page package lists once");
    let features: Arc<FeatureContext> =
      features_at(home.path(), repo_root(), Env::new(), Arc::new(registry));
    Harness { _home: home, router: router(&features), traces }
  }

  fn trace(&self, name: &str) -> PathBuf {
    self.traces.join(name)
  }

  async fn get(&self, uri: &str) -> Response {
    let request = Request::builder().method(Method::GET).uri(uri).body(Body::empty()).unwrap();
    self.router.clone().oneshot(request).await.unwrap()
  }

  /// Opens the viewer at `uri`, fetches the trace URL its page names, and returns the gunzipped bytes that answer.
  async fn load_through_viewer(&self, uri: &str) -> Vec<u8> {
    let page = self.get(uri).await;
    assert_eq!(page.status(), StatusCode::OK, "the viewer opens {uri}");
    let page = to_bytes(page.into_body(), usize::MAX).await.unwrap();
    let trace_url = trace_url_of(std::str::from_utf8(&page).unwrap());
    let trace = self.get(&trace_url).await;
    assert_eq!(trace.status(), StatusCode::OK, "the page's trace URL {trace_url} loads");
    let trace = to_bytes(trace.into_body(), usize::MAX).await.unwrap();
    let mut bytes = Vec::new();
    GzDecoder::new(trace.as_ref()).read_to_end(&mut bytes).unwrap();
    bytes
  }
}

/// The `traceUrl` the viewer page hands its script.
fn trace_url_of(page: &str) -> String {
  let line = page
    .lines()
    .find_map(|line| line.trim().strip_prefix("const traceUrl = "))
    .expect("the viewer page names its trace URL");
  serde_json::from_str(line.trim_end_matches(';')).expect("the trace URL is a JSON string")
}

/// The event names of a merged trace's JSON.
fn event_names(merged: &[u8]) -> Vec<String> {
  let document: Value = serde_json::from_slice(merged).expect("the merged trace is JSON");
  document["traceEvents"]
    .as_array()
    .expect("the merged trace has events")
    .iter()
    .filter_map(|event| event["name"].as_str().map(str::to_string))
    .collect()
}

#[tokio::test]
async fn the_viewer_loads_one_trace_named_by_the_file_server_mount() {
  let harness = Harness::new();
  let uri =
    format!("/perfetto?trace={FILE_SERVER_MOUNT}{}", harness.trace("trace_a.json").display());
  assert_eq!(harness.load_through_viewer(&uri).await, TRACE_A.as_bytes());
}

#[tokio::test]
async fn the_viewer_loads_one_trace_named_by_its_disk_path() {
  let harness = Harness::new();
  let uri = format!("/perfetto?trace={}", harness.trace("trace_a.json").display());
  assert_eq!(harness.load_through_viewer(&uri).await, TRACE_A.as_bytes());
}

#[tokio::test]
async fn the_viewer_merges_two_traces_named_by_the_file_server_mount() {
  let harness = Harness::new();
  let uri = format!(
    "/perfetto?trace={FILE_SERVER_MOUNT}{}&trace={FILE_SERVER_MOUNT}{}",
    harness.trace("trace_a.json").display(),
    harness.trace("trace_b.json").display(),
  );
  let names = event_names(&harness.load_through_viewer(&uri).await);
  assert!(
    names.iter().any(|name| name == "span_a") && names.iter().any(|name| name == "span_b"),
    "{names:?}"
  );
}

#[tokio::test]
async fn the_viewer_merges_a_directory_named_by_the_file_server_mount() {
  let harness = Harness::new();
  let uri = format!("/perfetto?dir={FILE_SERVER_MOUNT}{}", harness.traces.display());
  let names = event_names(&harness.load_through_viewer(&uri).await);
  assert!(
    names.iter().any(|name| name == "span_a") && names.iter().any(|name| name == "span_b"),
    "{names:?}"
  );
}

#[tokio::test]
async fn the_viewer_titles_a_local_trace_by_its_file_name_not_its_encoded_url() {
  let harness = Harness::new();
  let spaced = harness.traces.join("trace (1).json");
  fs::write(&spaced, TRACE_A).unwrap();
  let uri = format!("/perfetto?trace={}", spaced.display().to_string().replace(' ', "%20"));
  let page = harness.get(&uri).await;
  let page = to_bytes(page.into_body(), usize::MAX).await.unwrap();
  let page = std::str::from_utf8(&page).unwrap();
  assert!(page.contains(r#"<span class="trace-name">trace (1).json</span>"#), "{page}");
}

#[tokio::test]
async fn only_an_explicit_viewer_fetch_can_merge_with_a_cookie() {
  let harness = Harness::new();
  let uri = format!("/perfetto/merged?trace={}", harness.trace("trace_a.json").display());
  for (viewer, expected) in [(false, StatusCode::FORBIDDEN), (true, StatusCode::OK)] {
    let mut request = Request::builder().uri(&uri).header("cookie", "session=test");
    if viewer {
      request = request.header("x-trace-viewer", "1");
    }
    let response =
      harness.router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), expected);
  }
}

#[tokio::test]
async fn the_merged_route_resolves_trace_and_dir_in_both_forms() {
  let harness = Harness::new();
  let trace_a = harness.trace("trace_a.json").display().to_string();
  let traces = harness.traces.display().to_string();
  for uri in [
    format!("/perfetto/merged?trace={FILE_SERVER_MOUNT}{trace_a}"),
    format!("/perfetto/merged?trace={trace_a}"),
    format!("/perfetto/merged?dir={FILE_SERVER_MOUNT}{traces}"),
    format!("/perfetto/merged?dir={traces}"),
  ] {
    assert_eq!(harness.get(&uri).await.status(), StatusCode::OK, "{uri}");
  }
}

#[tokio::test]
async fn a_missing_trace_answers_404_in_either_form() {
  let harness = Harness::new();
  let missing = harness.trace("missing.json").display().to_string();
  let mounted = format!("/perfetto/merged?trace={FILE_SERVER_MOUNT}{missing}");
  let disk = format!("/perfetto/merged?trace={missing}");
  for uri in [mounted, disk] {
    assert_eq!(harness.get(&uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
  }
}
