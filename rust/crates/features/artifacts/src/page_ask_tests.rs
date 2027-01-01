use std::fs;
use std::path::Path;
use std::sync::Barrier;

use axum::body::{Body, to_bytes};
use charliebot_agents::quota_ledger::QuotaLedger;
use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_agents::test_scripted::{
  ScriptRecord, ScriptedCall, TOOL_LESS_TYPE, register_scripted_types, scripted_config,
};
use charliebot_core::run_token::CALLER_SESSION_HEADER;
use charliebot_services::child_env::Env;
use charliebot_services::{RuntimeHooks, test_home};
use http::{Request, header};
use serde_json::Value;
use tempfile::TempDir;
use tower::ServiceExt;

use super::*;
use crate::test_support::repo_root;

const SECRET: &str = "synthetic-secret-value-0123456789";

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

/// The routes' boundary: who may ask and read, which page is read, what the answer may show, and what is written.
#[tokio::test]
async fn a_question_reads_only_a_served_page_for_the_operator_and_shows_no_secret_or_dead_link() {
  let home = TempDir::new().unwrap();
  let cfg = scripted_config(
    home.path(),
    &[("small", TOOL_LESS_TYPE)],
    &[("cold", &["small"])],
    &[(CallClass::ColdRead, "cold")],
  );
  fs::write(home.path().join(CREDENTIALS_FILENAME), format!("synthetic:\n  api_key: {SECRET}\n"))
    .unwrap();
  let sessions = cfg.sessions_dir();
  let artifacts = sessions.join("s1").join("artifacts");
  fs::create_dir_all(&artifacts).unwrap();
  let other = sessions.join("s2").join("artifacts");
  fs::create_dir_all(&other).unwrap();
  fs::write(other.join("page.html"), "<p>Other.</p>").unwrap();
  let page = artifacts.join("page.html");
  fs::write(
    &page,
    "<p>Shown <a href=\"tool.py\">tool</a>.</p><details><summary>More</summary><p>Folded.</p></details>\
     <script>code()</script>",
  )
  .unwrap();
  fs::write(artifacts.join("notes.txt"), "text").unwrap();
  let outside = home.path().join("secret.html");
  fs::write(&outside, "<p>secret</p>").unwrap();
  std::os::unix::fs::symlink(&outside, artifacts.join("link.html")).unwrap();

  let mount = file_urls::FILE_SERVER_MOUNT;
  let live = format!("[notes]({mount}{})", artifacts.join("notes.txt").display());
  let reply = format!(
    "{live} [gone]({mount}/no/such/file) [old]({mount}/no/such/file 'title') [run](javascript:alert(1)) key {SECRET}"
  );
  let record = Arc::new(ScriptRecord::default());
  let mut hooks = RuntimeHooks::new();
  let responder = move |call: &ScriptedCall| {
    if call.prompt.contains("break the run") {
      anyhow::bail!("scripted failure");
    }
    Ok(reply.clone())
  };
  register_scripted_types(&mut hooks, Arc::new(responder), Arc::clone(&record)).unwrap();
  let hooks = Arc::new(hooks);
  let pool = Arc::new(BackendPool::new(
    Arc::clone(&hooks),
    Arc::new(QuotaLedger::open(home.path())),
    Arc::new(ReservationTable::new(true)),
  ));
  let env = Env::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]);
  let features = test_home::features_with_config(home.path(), &repo_root(), env, cfg, hooks);
  let router = routes(&features, &pool);
  let send = async |request: Request<Body>| {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice::<Value>(&bytes).unwrap())
  };
  let ask = |path: &Path, question: &str, session: Option<&str>, before: Option<&str>| {
    let mut body = json!({"page": format!("{mount}{}", path.display()),
      "quote": "Shown.", "context": "A section", "question": question});
    if let Some(before) = before {
      body["before"] = json!(before);
    }
    let mut request = Request::builder()
      .method("POST")
      .uri(PAGE_ASK_PATH)
      .header(header::CONTENT_TYPE, "application/json");
    if let Some(session) = session {
      request = request.header(CALLER_SESSION_HEADER, session);
    }
    request.body(Body::from(body.to_string())).unwrap()
  };

  let get = |session: Option<&str>, uri: &str| {
    let mut request = Request::builder().uri(uri);
    if let Some(session) = session {
      request = request.header(CALLER_SESSION_HEADER, session);
    }
    request.body(Body::empty()).unwrap()
  };
  let kept = |path: &Path| format!("{PAGE_ASK_PATH}?page={mount}{}", path.display());

  for refused in [outside, artifacts.join("link.html"), artifacts.join("notes.txt")] {
    let status = send(ask(&refused, "why?", None, None)).await.0;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", refused.display());
    let status = send(get(None, &kept(&refused))).await.0;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", refused.display());
  }
  assert_eq!(send(get(Some("s1"), &kept(&page))).await.0, StatusCode::FORBIDDEN);
  assert_eq!(
    send(get(None, &kept(&page))).await,
    (StatusCode::OK, json!({"records": [], "open": []}))
  );
  assert_eq!(send(ask(&page, "  ", None, None)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
  assert_eq!(send(ask(&page, "why?", Some("s1"), None)).await.0, StatusCode::FORBIDDEN);
  assert_eq!(record.calls(), []);

  let before = files_under(&sessions);
  let question = format!("why {SECRET}?");
  let (status, started) = send(ask(&page, &question, None, None)).await;
  assert_eq!(status, StatusCode::OK);
  let read = format!("{PAGE_ASK_PATH}/{}", started["id"].as_str().unwrap());
  assert_eq!(send(get(Some("s1"), &read)).await.0, StatusCode::FORBIDDEN);
  assert_eq!(send(get(None, &format!("{PAGE_ASK_PATH}/unknown"))).await.0, StatusCode::NOT_FOUND);
  let finished = async |read: &str| loop {
    let body = send(get(None, read)).await.1;
    if body["state"] != "working" {
      break body;
    }
    tokio::task::yield_now().await;
  };
  let done = finished(&read).await;
  assert_eq!(
    done["answer"],
    json!(format!("{live} gone old run key <masked: credentials.yaml synthetic.api_key>"))
  );
  // The refused call of the run is not listed.
  assert_eq!(
    done["lookups"],
    json!([{"text": "reading the history of tool.py"}, {"text": "linear AB-12"}])
  );
  // The answer adds one file: the record of the page's session.
  let file = sessions.join("s1").join("data").join("page_asks.jsonl");
  let mut after = files_under(&sessions);
  after.retain(|(path, _)| path != &file);
  assert_eq!(after, before);
  let records = send(get(None, &kept(&page))).await.1["records"].clone();
  assert_eq!(
    records,
    json!([{"page": "artifacts/page.html", "quote": "Shown.", "context": "A section", "occurrence": 0,
      "question": "why <masked: credentials.yaml synthetic.api_key>?", "answer": done["answer"],
      "seconds": done["seconds"], "lookups": done["lookups"], "answered_at": done["answered_at"]}])
  );
  assert!(!fs::read_to_string(&file).unwrap().contains(SECRET));
  let elsewhere = send(get(None, &kept(&other.join("page.html")))).await.1;
  assert_eq!(elsewhere, json!({"records": [], "open": []}));

  // A question with no answer is listed on its own page alone, until it is asked again.
  let started = send(ask(&page, "break the run", None, None)).await.1;
  finished(&format!("{PAGE_ASK_PATH}/{}", started["id"].as_str().unwrap())).await;
  let open = send(get(None, &kept(&page))).await.1["open"].clone();
  assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
  assert_eq!(open[0]["id"], started["id"]);
  assert_eq!(
    (&open[0]["question"], &open[0]["quote"], &open[0]["state"]),
    (&json!("break the run"), &json!("Shown."), &json!("failed"))
  );
  assert_eq!(send(get(None, &kept(&other.join("page.html")))).await.1["open"], json!([]));
  assert_eq!(send(get(Some("s1"), &kept(&page))).await.0, StatusCode::FORBIDDEN);
  let again = send(ask(&page, "break the run", None, None)).await.1;
  let open = send(get(None, &kept(&page))).await.1["open"].clone();
  assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
  assert_eq!(open[0]["id"], again["id"]);
  finished(&format!("{PAGE_ASK_PATH}/{}", again["id"].as_str().unwrap())).await;

  // A record that cannot be written still leaves the reader the answer.
  fs::remove_dir_all(sessions.join("s1").join("data")).unwrap();
  fs::write(sessions.join("s1").join("data"), "not a directory").unwrap();
  let started = send(ask(&page, "again?", None, Some("the words before it"))).await.1;
  let unkept = finished(&format!("{PAGE_ASK_PATH}/{}", started["id"].as_str().unwrap())).await;
  assert_eq!(unkept["answer"], done["answer"]);
  assert_eq!(unkept.get("answered_at"), None);
  let prompt = &record.calls()[0].prompt;
  assert!(prompt.contains("tool [tool.py]") && prompt.contains("Folded."), "{prompt}");
  assert!(!prompt.contains("code()"), "{prompt}");

  let prompts = record.calls();
  assert!(prompts[0].prompt.contains("PASSAGE\nShown.\n\nEARLIER"), "{}", prompts[0].prompt);
  let with_before = prompts
    .iter()
    .find(|call| call.prompt.contains("QUESTION\nagain?"))
    .expect("the again ask ran");
  assert!(
    with_before
      .prompt
      .contains("PASSAGE\nShown.\n\nWORDS BEFORE THE PASSAGE\nthe words before it\n\nEARLIER"),
    "{}",
    with_before.prompt
  );
}

/// What a read of a running question answers as the run writes: each text takes the place of the one before it, leaves
/// masked and with no dead link, and stays on the server when the mask cannot load.
#[test]
fn a_running_question_shows_its_newest_text_masked_until_the_answer_replaces_it() {
  let home = TempDir::new().unwrap();
  let cfg = scripted_config(home.path(), &[], &[], &[]);
  let secrets = home.path().join(CREDENTIALS_FILENAME);
  fs::write(&secrets, format!("synthetic:\n  api_key: {SECRET}\n")).unwrap();
  let question = Question {
    cfg: Arc::new(cfg),
    page: home.path().join("page.html"),
    prompt: String::new(),
    system: String::new(),
    records: PageRecords::new(home.path(), "artifacts/page.html".to_string()),
    passage: Passage {
      quote: "Shown.".into(),
      context: String::new(),
      before: None,
      occurrence: 0,
    },
    question: "why?".into(),
  };
  let jobs: Arc<Jobs> = Arc::default();
  let id = jobs.start(question.asked()).unwrap();
  let on_step = question.follow(Arc::default(), Arc::clone(&jobs), id.clone());
  let so_far = || serde_json::to_value(jobs.read(&id).unwrap()).unwrap()["so_far"].clone();
  let read_file = || LookupStep::Started {
    id: "t1".into(),
    tool: "Read".into(),
    input: json!({"file_path": "/repo/tool.py"}),
  };

  assert_eq!(so_far(), Value::Null);
  on_step(LookupStep::Wrote("Off by default.".into()));
  on_step(read_file());
  assert_eq!(so_far(), json!("Off by default."));
  let mount = file_urls::FILE_SERVER_MOUNT;
  on_step(LookupStep::Wrote(format!("See [gone]({mount}/no/such/file), key {SECRET}.")));
  on_step(read_file());
  assert_eq!(so_far(), json!("See gone, key <masked: credentials.yaml synthetic.api_key>."));

  fs::write(&secrets, "synthetic: [").unwrap();
  on_step(LookupStep::Wrote(format!("key {SECRET}")));
  assert_eq!(so_far(), Value::Null);

  let done = JobState::Done { answer: "It is off.".into(), lookups: Vec::new(), answered_at: None };
  jobs.end(&id, 3, done);
  assert_eq!(
    serde_json::to_value(jobs.read(&id).unwrap()).unwrap(),
    json!({"state": "done", "seconds": 3, "answer": "It is off.", "lookups": []})
  );
}

#[test]
fn records_written_together_stay_readable_past_a_cut_line() {
  let home = TempDir::new().unwrap();
  let records = PageRecords::new(home.path(), "artifacts/page.html".to_string());
  let record = |question: &str| Record {
    page: records.page().to_string(),
    passage: Passage {
      quote: "Shown.".into(),
      context: String::new(),
      before: None,
      occurrence: 0,
    },
    question: question.to_string(),
    answer: "x".repeat(100_000),
    seconds: 1,
    lookups: Vec::new(),
    answered_at: "2027-01-01T00:00:00Z".into(),
  };
  let together = Barrier::new(2);
  std::thread::scope(|scope| {
    for question in ["one", "two"] {
      let (records, together, record) = (&records, &together, record(question));
      scope.spawn(move || {
        together.wait();
        records.append(&record).unwrap();
      });
    }
  });
  // A server that stops during a write leaves a line with no end.
  let file = home.path().join("data").join("page_asks.jsonl");
  let mut bytes = fs::read(&file).unwrap();
  bytes.extend_from_slice(br#"{"page":"artifacts/page.html","quote":"Sh"#);
  fs::write(&file, bytes).unwrap();
  records.append(&record("three")).unwrap();
  let mut questions: Vec<_> =
    records.read().unwrap().into_iter().map(|record| record.question).collect();
  questions.sort();
  assert_eq!(questions, ["one", "three", "two"]);
}

#[test]
fn history_keeps_the_newest_complete_exchanges() {
  let mut body = json!({"page":"p","quote":"q","context":"c","question":"why?"});
  let parse = |value| serde_json::from_value::<AskBody>(value).unwrap();
  assert!(parse(body.clone()).history().is_empty());
  body["earlier"] = json!([]);
  assert!(parse(body.clone()).history().is_empty());
  body["earlier"] = json!([
    {"question":"old","answer":"x".repeat(32768)},
    {"question":"new","answer":"yes"}
  ]);
  let request = parse(body);
  assert_eq!(request.history().len(), 1);
  assert_eq!(request.history()[0].question, "new");
}

#[test]
fn a_versioned_page_reads_the_answers_of_its_older_versions_alone() {
  let home = TempDir::new().unwrap();
  let pages = [
    "artifacts/plan_01_v9.html",
    "artifacts/plan_01_v10.html",
    "artifacts/plan_01_v11.html",
    "artifacts/plan_02_v1.html",
    "artifacts/old/plan_01_v1.html",
  ];
  for page in pages {
    let record = Record {
      page: page.to_string(),
      passage: Passage {
        quote: "Shown.".into(),
        context: String::new(),
        before: None,
        occurrence: 0,
      },
      question: "why?".into(),
      answer: "so.".into(),
      seconds: 1,
      lookups: Vec::new(),
      answered_at: "2027-01-01T00:00:00Z".into(),
    };
    PageRecords::new(home.path(), page.to_string()).append(&record).unwrap();
  }
  let read = |page: &str| -> Vec<String> {
    let records = PageRecords::new(home.path(), page.to_string()).read().unwrap();
    records.into_iter().map(|record| record.page).collect()
  };
  assert_eq!(read(pages[1]), pages[..2]);
  assert_eq!(read(pages[0]), pages[..1]);
}
