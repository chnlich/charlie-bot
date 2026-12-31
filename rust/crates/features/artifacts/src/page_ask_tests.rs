use std::fs;
use std::path::Path;

use axum::body::{Body, to_bytes};
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::test_scripted::{
  ScriptRecord, TOOL_LESS_TYPE, register_scripted_types, scripted_config,
};
use charliebot_services::child_env::Env;
use charliebot_services::{RuntimeHooks, test_home};
use http::{Request, header};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;
use crate::test_support::repo_root;

fn files_under(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
  let mut files = Vec::new();
  for entry in fs::read_dir(dir).unwrap() {
    let path = entry.unwrap().path();
    if path.is_dir() {
      files.extend(files_under(&path));
    } else {
      files.push((path.clone(), fs::read(path).unwrap()));
    }
  }
  files.sort();
  files
}

#[tokio::test]
async fn a_question_reads_only_a_page_that_the_view_serves_and_writes_nothing() {
  let home = TempDir::new().unwrap();
  let cfg = scripted_config(
    home.path(),
    &[("small", TOOL_LESS_TYPE)],
    &[("cold", &["small"])],
    &[(CallClass::ColdRead, "cold")],
  );
  let sessions = cfg.sessions_dir();
  let artifacts = sessions.join("s1").join("artifacts");
  fs::create_dir_all(&artifacts).unwrap();
  let page = artifacts.join("page.html");
  fs::write(
    &page,
    "<p>Shown.</p><details><summary>More</summary><p>Folded.</p></details><script>code()</script>",
  )
  .unwrap();
  fs::write(artifacts.join("notes.txt"), "text").unwrap();
  let outside = home.path().join("secret.html");
  fs::write(&outside, "<p>secret</p>").unwrap();
  std::os::unix::fs::symlink(&outside, artifacts.join("link.html")).unwrap();

  let record = Arc::new(ScriptRecord::default());
  let mut hooks = RuntimeHooks::new();
  register_scripted_types(
    &mut hooks,
    Arc::new(|_| Ok("the answer".to_string())),
    Arc::clone(&record),
  )
  .unwrap();
  let hooks = Arc::new(hooks);
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&hooks),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ));
  let env = Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]);
  let features = test_home::features_with_config(home.path(), &repo_root(), env, cfg, hooks);
  let router = routes(&features, &pool);
  let ask = async |path: &Path, question: &str| {
    let body = json!({"page": format!("{}{}", file_urls::FILE_SERVER_MOUNT, path.display()),
      "quote": "Shown.", "context": "A section", "question": question});
    let request = Request::builder()
      .method("POST")
      .uri(PAGE_ASK_PATH)
      .header(header::CONTENT_TYPE, "application/json")
      .body(Body::from(body.to_string()))
      .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice::<Value>(&bytes).unwrap())
  };

  for refused in [outside, artifacts.join("link.html"), artifacts.join("notes.txt")] {
    assert_eq!(ask(&refused, "why?").await.0, StatusCode::BAD_REQUEST, "{}", refused.display());
  }
  assert_eq!(ask(&page, "  ").await.0, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(record.calls(), []);

  let before = files_under(&sessions);
  assert_eq!(ask(&page, "why?").await, (StatusCode::OK, json!({"answer": "the answer"})));
  assert_eq!(files_under(&sessions), before);
  let prompt = &record.calls()[0].prompt;
  assert!(prompt.contains("Shown.") && prompt.contains("Folded."), "{prompt}");
  assert!(!prompt.contains("code()"), "{prompt}");
}
