use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use charliebot_agents::backend_pool::build_pool;
use charliebot_compat::host_auth_page::login_row_link;
use charliebot_core::config::{BackendOption, CONFIG_FILENAME, CharlieBotConfig};
use charliebot_services::backend::{
  AgentBackend, BackendFactory, BackendTraits, BackendTypeRegistration, LaunchArgs, ResumeStyle,
  ReviewImageReads,
};
use charliebot_services::child_env::Env;
use charliebot_services::{HookError, RuntimeHooks};
use charliebot_services::{Late, test_home};
use charliebot_session_api::build_handles;
use tempfile::TempDir;
use time::OffsetDateTime;
use tokio::time::Instant;
use tower::ServiceExt;

use super::*;
use crate::browser_login::Phase;
use crate::host_auth::AliasNotInConfig;
use crate::login_state::{self, LinkMatch, LoginStatus};
use crate::process_tree::is_running;

const LINK: &str = "https://device.sso.us-east-1.amazonaws.com/?user_code=7f3c9d21";
const SSH_CONFIG: &str = "Host host0\n  HostName host0.example.internal\n\nHost host1\n  HostName host1.example.internal\n";
/// A host in the test config's Tailscale check mode. No login is bound to it.
const TAILSCALE_HOST: &str = "tail-host";

fn repo_root() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(4).expect("the crate lies under the repo")
}

/// A stub the config's commands point at: one executable shell script under the home.
pub(crate) fn write_script(home: &Path, name: &str, body: &str) -> String {
  let path = home.join(name);
  charliebot_shell_harness::write_executable(&path, format!("#!/bin/sh\n{body}"));
  path.to_str().expect("the temp path is UTF-8").to_string()
}

/// A home whose `host_auth:` section names these logins, with the router's host and a fake `HOME` whose ssh config
/// names `host0` and `host1`. The names carry the test's prefix, so parallel tests share no record.
struct Home {
  dir: TempDir,
  prefix: String,
  router: Router,
  ok_name: String,
  failing_name: String,
  held_name: String,
  router_name: String,
  holder_name: String,
  tree_name: String,
  missing_name: String,
  input_name: String,
  link_name: String,
  live_name: String,
  signed_in_name: String,
}

fn home(prefix: &str) -> Home {
  let dir = tempfile::tempdir().expect("temporary directory exists");
  let names = |suffix: &str| format!("{prefix}-{suffix}");
  let (ok_name, failing_name, router_name) =
    (names("aws-sso"), names("failing-sso"), names("router-host1"));
  let (tree_name, missing_name, input_name, marked_name) =
    (names("tree"), names("missing"), names("input"), names("marked"));
  let link_name = names("needing-link");
  let live_name = names("live");
  let held_name = names("held-sso");
  let signed_in_name = names("signed-in-sso");
  let holder_name = names("holder-router");
  let missing_readback =
    dir.path().join(format!("{prefix}-no-such-readback")).display().to_string();
  // The login leaves a marker when it runs, so a test shows whether a request started it.
  let login = write_script(
    dir.path(),
    &format!("{prefix}-login"),
    &format!("touch \"$0.started\"\nprintf '%s\\n' '{LINK}'\n"),
  );
  let failing = write_script(dir.path(), &format!("{prefix}-failing"), "echo starting; exit 3\n");
  // A login that exits 0 without printing a link: it is signed in when its readback passes.
  let signed_in_login = write_script(dir.path(), &format!("{prefix}-signed-in"), "exit 0\n");
  let readback = write_script(dir.path(), &format!("{prefix}-readback"), "echo valid\n");
  let failing_readback =
    write_script(dir.path(), &format!("{prefix}-failing-readback"), "echo failed\nexit 1\n");
  // A router that another authorization holds: it prints the wait and exits with the router's refusal.
  let held = write_script(
    dir.path(),
    &format!("{prefix}-held"),
    concat!(
      "printf '%s\\n' 'A previous Okta authorization is still waiting for browser confirmation: ",
      "complete it, or wait up to 5 minutes, then reconnect.'\nexit 255\n"
    ),
  );
  // The shell records its pid and its background child's pid beside itself, then both wait. The background child holds
  // the output pipe, so only the timeout's tree kill ends the readback.
  let tree_readback = write_script(
    dir.path(),
    &format!("{prefix}-tree-readback"),
    "echo $$ > \"$0.root\"\nsleep 600 & echo $! > \"$0.child\"\nsleep 600\n",
  );
  // The login router's flow: a link with no code, the code on its own line, then an Enter prompt with no newline.
  let router_login = write_script(
    dir.path(),
    &format!("{prefix}-router-login"),
    r#"printf 'Open: https://example.invalid/activate\n'
printf 'Code: ABCD-EFGH\n'
printf 'Press Enter after approval: '
if read -r answer < /dev/tty; then :; else exit 7; fi
"#,
  );
  // The router's check runs only when the row is not host-bound, so a marker shows it ran.
  let router_marker =
    write_script(dir.path(), &format!("{prefix}-router-marker"), "touch \"$0.ran\"\nexit 1\n");
  let input_login = write_script(
    dir.path(),
    &format!("{prefix}-input-login"),
    &format!(
      "printf '%s\\n' '{LINK}'\nread -r typed\nprintf '%s' \"$typed\" > \"$0.got\"\nexit 0\n"
    ),
  );
  // A router row's Start that prints its link and waits: it holds the router until its process is ended.
  let holder = write_script(
    dir.path(),
    &format!("{prefix}-holder"),
    &format!("echo $$ > \"$0.root\"\nprintf '%s\\n' '{LINK}'\nsleep 600\n"),
  );
  // A readback that touches its marker, so a test shows whether a check ran it.
  let marked_readback =
    write_script(dir.path(), &format!("{prefix}-marked-readback"), "touch \"$0.ran\"\nexit 0\n");
  // A login that stays in progress until its release file appears, and a readback that appends a line for each run.
  let live_login = write_script(
    dir.path(),
    &format!("{prefix}-live-login"),
    &format!(
      "printf '%s\\n' '{LINK}'\nwhile [ ! -e \"$0.release\" ]; do sleep 0.001; done\nexit 0\n"
    ),
  );
  let live_readback = write_script(
    dir.path(),
    &format!("{prefix}-live-readback"),
    "echo ran >> \"$0.runs\"\nexit 0\n",
  );
  let config = format!(
    "\
backends:
  options:
    - {{id: page-test, label: Page test, type: page-test, model: m}}
  calls:
    new_session: page-test
host_auth:
  tailscale_check_hosts: [{TAILSCALE_HOST}]
  browser_logins:
    - name: {ok_name}
      label: AWS SSO
      login_command: [{login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{readback}]
    - name: {failing_name}
      label: Failing SSO
      login_command: [{failing}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{failing_readback}]
    - name: {router_name}
      label: host1 login router
      host: host1
      login_command: [{router_login}]
      approval_url_pattern: 'https://example\\.invalid/activate\\S*'
      readback_command: [{router_marker}]
      use_pty: true
      enter_after_pattern: 'Press Enter after approval'
      user_code_pattern: 'Code:\\s*(\\S+)'
      lifetime_sec: 86400
    - name: {held_name}
      label: Held SSO
      login_command: [{held}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{readback}]
    - name: {signed_in_name}
      label: Signed-in SSO
      login_command: [{signed_in_login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{readback}]
    - name: {tree_name}
      label: Tree SSO
      login_command: [{login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{tree_readback}]
    - name: {missing_name}
      label: Missing SSO
      login_command: [{login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{missing_readback}]
    - name: {input_name}
      label: Input SSO
      login_command: [{input_login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{readback}]
      input_prompt: Paste the code
    - name: {marked_name}
      label: Marked SSO
      login_command: [{login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{marked_readback}]
    - name: {live_name}
      label: Live SSO
      login_command: [{live_login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{live_readback}]
    - name: {holder_name}
      label: remote-host-b login router
      host: remote-host-b
      login_command: [{holder}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{readback}]
    - name: {link_name}
      label: Needing SSO with a link
      login_command: [{login}]
      approval_url_pattern: 'https://device\\.sso\\S*'
      readback_command: [{failing_readback}]
"
  );
  let router = router_at(dir.path(), &config);
  Home {
    dir,
    prefix: prefix.to_string(),
    router,
    ok_name,
    holder_name,
    failing_name,
    held_name,
    router_name,
    tree_name,
    missing_name,
    input_name,
    link_name,
    live_name,
    signed_in_name,
  }
}

/// The host-auth routes over a home at `dir` whose `config.yaml` is `config`, with the page test backend type.
fn router_at(dir: &Path, config: &str) -> Router {
  fs::write(dir.join(CONFIG_FILENAME), config).expect("the config writes");
  let tasks = Late::default();
  let mut registry = RuntimeHooks::new();
  registry
    .install_package("features.host_auth", |hooks| crate::register(hooks, &tasks))
    .expect("the package registers");
  registry
    .install_package("host_auth_page_test", register_page_backend_type)
    .expect("the page test backend type registers");
  let features = test_home::features_at(dir, repo_root(), Env::new(), Arc::new(registry));
  let handles =
    build_handles(Arc::clone(&features), build_pool(dir, Arc::clone(&features.hooks), false));
  tasks.set(Arc::clone(&handles.tasks));
  routes(&features, &handles.tasks.dispatch)
}

/// The two variables a test points at its home, as they were before the test. Dropping the guard puts them back, so no
/// later test reads a home this one has deleted.
struct HomeEnv {
  charliebot_home: Option<OsString>,
  home: Option<OsString>,
}

impl Drop for HomeEnv {
  fn drop(&mut self) {
    // SAFETY: the test holds the round-slot lock until this guard drops, so no other test touches these variables.
    unsafe {
      match self.charliebot_home.take() {
        Some(value) => std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, value),
        None => std::env::remove_var(charliebot_core::home::CHARLIEBOT_HOME_ENV),
      }
      match self.home.take() {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
      }
    }
  }
}

/// The backend type the home's `backends` section names. The server refuses a config without a new-session default, and
/// the page reads that default, so a home names one. No test in this file launches a backend.
const PAGE_BACKEND_TYPE: &str = "page-test";

struct PageBackendFactory;

impl BackendFactory for PageBackendFactory {
  fn build(
    &self,
    _option: Option<&BackendOption>,
    _cfg: &CharlieBotConfig,
    _launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    anyhow::bail!("the host-auth page test backend is not launched")
  }
}

fn register_page_backend_type(hooks: &mut RuntimeHooks) -> Result<(), HookError> {
  hooks.backend_type(BackendTypeRegistration {
    type_name: PAGE_BACKEND_TYPE,
    traits: BackendTraits {
      resume: ResumeStyle::CliFlag,
      restart_reattach: false,
      preassigned_session_id: false,
      family_prefix: None,
      manual_compact: false,
      compact_hint: None,
      resume_reloads_instructions: true,
      worker_resume_reloads_instructions: false,
      review_image_reads: ReviewImageReads::None,
    },
    option_model: |_| Ok(()),
    factory: Arc::new(PageBackendFactory),
    lifecycle: None,
    translate_fallback: false,
  })
}

/// The guard that points the process at the home: its state file through `CHARLIEBOT_HOME`, its ssh config through
/// `HOME`. The caller holds the round-slot lock, which every test that sets these variables takes, and keeps the
/// returned guard under it.
fn use_home(home: &Home) -> HomeEnv {
  let ssh = home.dir.path().join(".ssh");
  fs::create_dir_all(&ssh).expect("the ssh directory creates");
  fs::write(ssh.join("config"), SSH_CONFIG).expect("the ssh config writes");
  let before = HomeEnv {
    charliebot_home: std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV),
    home: std::env::var_os("HOME"),
  };
  // SAFETY: every test that sets these variables holds the round-slot lock, so no two of them write them at once.
  unsafe {
    std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, home.dir.path());
    std::env::set_var("HOME", home.dir.path());
  }
  before
}

/// One route call: its status, headers and body text.
async fn call(
  router: Router,
  method: Method,
  path: &str,
  body: &str,
) -> (StatusCode, HeaderMap, String) {
  let request = Request::builder()
    .method(method)
    .uri(path)
    .body(Body::from(body.to_string()))
    .expect("the request builds");
  let response = router.oneshot(request).await.expect("the route answers");
  let status = response.status();
  let headers = response.headers().clone();
  let body = to_bytes(response.into_body(), usize::MAX).await.expect("the body reads");
  (status, headers, String::from_utf8_lossy(&body).into_owned())
}

async fn get_json(router: Router, path: &str) -> (StatusCode, Value) {
  let (status, _, body) = call(router, Method::GET, path, "").await;
  (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// The row of `id`, polled until its login is no longer in progress.
async fn settle(router: &Router, id: &str) -> Value {
  let deadline = Instant::now() + Duration::from_secs(5);
  loop {
    let (_, row) = get_json(router.clone(), &format!("/api/host-auth/rows/{id}")).await;
    if row["busy"] == json!("") {
      return row;
    }
    assert!(Instant::now() < deadline, "the row {id} stayed busy");
    tokio::time::sleep(Duration::from_millis(5)).await;
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn the_start_route_redirects_to_the_approval_link() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("start-ok");
  let _home_env = use_home(&home);
  let (status, headers, body) =
    call(home.router, Method::POST, &format!("/api/host-auth/logins/{}/start", home.ok_name), "")
      .await;
  assert_eq!(status, StatusCode::SEE_OTHER);
  assert_eq!(
    headers.get(header::LOCATION),
    Some(&HeaderValue::from_str(LINK).expect("the link is header-safe"))
  );
  assert_eq!(body, "", "the redirect carries an empty body");
}

#[tokio::test]
#[ignore = "integration"]
async fn the_start_route_answers_502_with_the_exit_code_and_the_output_tail() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("start-fail");
  let _home_env = use_home(&home);
  let (status, headers, body) = call(
    home.router,
    Method::POST,
    &format!("/api/host-auth/logins/{}/start", home.failing_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::BAD_GATEWAY);
  assert_eq!(
    headers.get(header::CONTENT_TYPE).expect("a plain-text body names its type"),
    "text/plain; charset=utf-8"
  );
  assert_eq!(body, "exit 3\nstarting");
}

#[tokio::test]
#[ignore = "integration"]
async fn the_start_route_answers_200_html_when_the_login_is_already_signed_in() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("start-signed-in");
  let _home_env = use_home(&home);
  let (status, headers, body) = call(
    home.router,
    Method::POST,
    &format!("/api/host-auth/logins/{}/start", home.signed_in_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(
    headers.get(header::CONTENT_TYPE).expect("the answer page names its type"),
    "text/html; charset=utf-8"
  );
  assert!(
    body.contains(&format!("/host-auth#login:{}", home.signed_in_name)),
    "the answer links back to the login's row"
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn the_start_route_answers_409_html_while_another_authorization_holds_the_router() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("start-held");
  let _home_env = use_home(&home);
  let (status, headers, body) =
    call(home.router, Method::POST, &format!("/api/host-auth/logins/{}/start", home.held_name), "")
      .await;
  assert_eq!(status, StatusCode::CONFLICT);
  assert_eq!(
    headers.get(header::CONTENT_TYPE).expect("the page names its type"),
    "text/html; charset=utf-8"
  );
  // No Start or link check of this server holds the router, so the body names no holder and no link.
  assert!(body.contains("the login router refused this Start"), "{body}");
  assert!(!body.contains("<li>") && !body.contains("<a ") && !body.contains("<form"), "{body}");
}

#[tokio::test]
#[ignore = "integration"]
async fn the_409_lists_the_router_row_whose_start_holds_the_router_with_its_latest_end_time() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("start-holder");
  let _home_env = use_home(&home);
  let holder_start = format!("/api/host-auth/logins/{}/start", home.holder_name);
  let (status, _, _) = call(home.router.clone(), Method::POST, &holder_start, "").await;
  assert_eq!(status, StatusCode::SEE_OTHER, "the holder's Start gives its link");
  let held_start = format!("/api/host-auth/logins/{}/start", home.held_name);
  let (status, _, body) = call(home.router.clone(), Method::POST, &held_start, "").await;
  assert_eq!(status, StatusCode::CONFLICT);
  assert!(
    body.contains(
      "<li>the Start of &quot;remote-host-b login router&quot;, waiting for approval until "
    ),
    "{body}"
  );
  assert!(body.contains(" at the latest (approve it in that row to end it sooner)</li>"), "{body}");
  assert!(!body.contains("<form") && !body.contains("<a "), "{body}");
  // The holder's process is the start's own child; ending it ends the Start, so the test leaves no sleep behind.
  let root = home.dir.path().join(format!("{}-holder.root", home.prefix));
  let pid: u32 = fs::read_to_string(root)
    .expect("the holder recorded its pid")
    .trim()
    .parse()
    .expect("the pid parses");
  crate::process_tree::kill_tree(pid).expect("the holder ends");
}

#[tokio::test]
async fn an_unknown_login_name_answers_404_with_its_detail() {
  let home = home("start-unknown");
  let (status, _, body) =
    call(home.router, Method::POST, "/api/host-auth/logins/nope/start", "").await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  let detail: Value = serde_json::from_str(&body).expect("the detail is JSON");
  assert_eq!(detail["detail"], Value::String("no browser login named 'nope'".to_string()));
}

#[tokio::test]
async fn the_readback_route_is_gone() {
  let home = home("readback-gone");
  let (status, _, _) =
    call(home.router, Method::GET, &format!("/api/host-auth/logins/{}/readback", home.ok_name), "")
      .await;
  assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_row_check_persists_its_result_and_answers_the_row() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("row-check");
  let _home_env = use_home(&home);
  let check = |id: &str| format!("/api/host-auth/rows/{id}/check");

  let (status, _, body) =
    call(home.router.clone(), Method::POST, &check(&format!("login:{}", home.ok_name)), "").await;
  assert_eq!(status, StatusCode::OK);
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("ok"));
  assert_eq!(row["detail"], json!("valid"));

  let (_, row) =
    get_json(home.router.clone(), &format!("/api/host-auth/rows/login:{}", home.failing_name))
      .await;
  assert_eq!(row["state"], json!("unchecked"), "a row no check has answered reads unchecked");
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &check(&format!("login:{}", home.failing_name)), "")
      .await;
  assert_eq!(status, StatusCode::OK);
  let (_, row) =
    get_json(home.router.clone(), &format!("/api/host-auth/rows/login:{}", home.failing_name))
      .await;
  assert_eq!(row["state"], json!("needs_user"), "a failed check asks the user");

  let (_, _, body) =
    call(home.router.clone(), Method::POST, &check(&format!("login:{}", home.missing_name)), "")
      .await;
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("broken"), "a readback whose script is gone is broken");
  assert!(row["detail"].as_str().expect("the detail is text").starts_with("missing file: "));

  let (status, _, _) = call(home.router.clone(), Method::POST, &check("login:nope"), "").await;
  assert_eq!(status, StatusCode::NOT_FOUND, "an unknown row has no check");
  let (status, _) = get_json(home.router.clone(), "/api/host-auth/rows/host:nope").await;
  assert_eq!(status, StatusCode::NOT_FOUND);

  let state = host_auth::read_state(&host_auth::default_state_path().expect("the state path"))
    .expect("the state reads");
  assert_eq!(
    login_state::login_state(&state, &home.ok_name).expect("the record reads").status,
    Some(LoginStatus::Ok)
  );
}

#[tokio::test]
#[ignore = "integration"]
async fn a_row_check_during_a_start_runs_no_readback_and_a_check_after_it_runs_one() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("row-start");
  let _home_env = use_home(&home);
  let row = format!("login:{}", home.live_name);
  let check = format!("/api/host-auth/rows/{row}/check");
  let runs = home.dir.path().join(format!("{}-live-readback.runs", home.prefix));
  let runs_count = || {
    if runs.exists() {
      fs::read_to_string(&runs).expect("the runs read").lines().count()
    } else {
      0
    }
  };

  let (status, _, _) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/logins/{}/start", home.live_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::SEE_OTHER);
  assert!(
    browser_login::live_attempt(&home.live_name)
      .is_some_and(|attempt| attempt.phase == Phase::WaitingForApproval),
    "the Start is live while its login waits"
  );

  let (status, _, body) = call(home.router.clone(), Method::POST, &check, "").await;
  assert_eq!(status, StatusCode::OK);
  let during: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(
    during["state"],
    json!("unchecked"),
    "a check during a Start keeps the row's last state"
  );
  assert_eq!(runs_count(), 0, "a check during a Start runs no readback");

  fs::write(home.dir.path().join(format!("{}-live-login.release", home.prefix)), "")
    .expect("the login is released");
  let ended = settle(&home.router, &row).await;
  assert_eq!(ended["state"], json!("ok"), "the Start records its own outcome");
  assert_eq!(runs_count(), 1, "only the Start's own readback has run");

  let (status, _, _) = call(home.router.clone(), Method::POST, &check, "").await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(runs_count(), 2, "the check after the Start runs its readback");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_link_probe_runs_only_for_a_login_that_needs_approval() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("link-probe");
  let _home_env = use_home(&home);
  let started = home.dir.path().join(format!("{}-login.started", home.prefix));
  let check = |id: &str, query: &str| format!("/api/host-auth/rows/{id}/check{query}");
  let ok_id = format!("login:{}", home.ok_name);
  let failing_id = format!("login:{}", home.failing_name);
  let needing_id = format!("login:{}", home.link_name);
  let state_path = host_auth::default_state_path().expect("the state path");

  // The page's row refresh sends no query: it checks the readback and starts no login.
  let (status, _, _) = call(home.router.clone(), Method::POST, &check(&ok_id, ""), "").await;
  assert_eq!(status, StatusCode::OK);
  assert!(!started.exists(), "a row refresh starts no login process");

  // A row that shows as working has no approval to find a link for: its probe is skipped as a normal answer, so the
  // check answers the row, no login starts, and nothing is recorded.
  let (status, _, body) =
    call(home.router.clone(), Method::POST, &check(&ok_id, "?link_probe=true"), "").await;
  assert_eq!(status, StatusCode::OK, "a working login's link probe is skipped without an error");
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("ok"), "the skipped probe leaves the working row ok");
  assert!(!started.exists(), "a skipped probe starts no login");
  let state = host_auth::read_state(&state_path).expect("the state reads");
  assert_eq!(
    login_state::login_state(&state, &home.ok_name).expect("the record reads").link_match,
    None
  );

  // A login that needs approval and prints its link records a pass, and its row still asks the user. No answer or
  // state file holds the link.
  let (status, _, body) =
    call(home.router.clone(), Method::POST, &check(&needing_id, "?link_probe=true"), "").await;
  assert_eq!(status, StatusCode::OK);
  assert!(started.exists(), "the link probe starts the login");
  assert!(!body.contains(LINK), "the answer holds no link");
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(
    row["state"],
    json!("needs_user"),
    "a link that prints leaves the row asking the user"
  );
  assert!(
    !fs::read_to_string(&state_path).expect("the state reads").contains(LINK),
    "the state file holds no link"
  );
  let state = host_auth::read_state(&state_path).expect("the state reads");
  let record = login_state::login_state(&state, &home.link_name).expect("the record reads");
  assert_eq!(record.link_match, Some(LinkMatch::Pass));

  // A login that needs approval and prints no link breaks its row, and a readback refresh that still needs approval
  // keeps that.
  let (status, _, body) =
    call(home.router.clone(), Method::POST, &check(&failing_id, "?link_probe=true"), "").await;
  assert_eq!(status, StatusCode::OK);
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(
    row["state"],
    json!("broken"),
    "a link probe with no link breaks the row, whatever the readback said"
  );
  let (_, _, body) = call(home.router.clone(), Method::POST, &check(&failing_id, ""), "").await;
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("broken"), "a readback refresh keeps the link failure");
  let (_, status_body) = get_json(home.router.clone(), "/api/host-auth/status").await;
  let broken = status_body["summary"]["broken"].as_array().expect("the broken list");
  assert!(broken.contains(&json!(failing_id)), "the summary lists the broken row");

  // A stored link failure that outlived a passing check does not break the working row, and the next passing check
  // clears it.
  login_state::record_link_match(&state_path, &home.ok_name, LinkMatch::Fail)
    .await
    .expect("the link result records");
  let (_, row) = get_json(home.router.clone(), &format!("/api/host-auth/rows/{ok_id}")).await;
  assert_eq!(
    row["state"],
    json!("ok"),
    "a stored link failure does not break a row whose check passes"
  );
  let (status, _, _) = call(home.router.clone(), Method::POST, &check(&ok_id, ""), "").await;
  assert_eq!(status, StatusCode::OK);
  let state = host_auth::read_state(&state_path).expect("the state reads");
  let record = login_state::login_state(&state, &home.ok_name).expect("the record reads");
  assert_eq!(record.link_match, None, "a passing check clears the stored link result");

  // Only a login has a link to probe, and the route refuses a query key it does not know.
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &check("host:host0", "?link_probe=true"), "").await;
  assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "a host row has no link to probe");
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &check(&ok_id, "?link-probe=true"), "").await;
  assert_eq!(status, StatusCode::BAD_REQUEST, "an unknown query key is refused");
}

#[tokio::test]
async fn a_host_bound_row_check_runs_the_single_host_probe_and_no_readback() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("bound-check");
  let _home_env = use_home(&home);
  crate::test_support::set_bound_answer(0, "exit 0");
  let state_path = host_auth::default_state_path().expect("the state path");
  login_state::record_link_match(&state_path, &home.router_name, LinkMatch::Fail)
    .await
    .expect("the link result records");
  let (status, _, body) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/rows/login:{}/check", home.router_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("ok"), "the probe answered ok");
  assert!(
    !home.dir.path().join(format!("{}-router-marker.ran", home.prefix)).exists(),
    "no readback ran"
  );
  let state = host_auth::read_state(&state_path).expect("the state reads");
  let host = host_auth::host_entries(&state).expect("the hosts read");
  assert!(
    host.iter().any(|entry| entry["alias"] == json!("host1") && entry["status"] == json!("ok"))
  );
  let record = login_state::login_state(&state, &home.router_name).expect("the record reads");
  assert_eq!(
    record.link_match, None,
    "a passing host probe clears the bound login's stored link result"
  );
  assert!(row["expires_unix"].is_null(), "a row never approved has no expiry to sort by");
}

/// Writes the test home's ssh config as `text`.
fn write_ssh_config(home: &Home, text: &str) {
  let config = home.dir.path().join(".ssh").join("config");
  fs::write(config, text).expect("the ssh config rewrites");
}

/// The entry of `alias` in a status body's host list, or null when the list holds none.
fn host_entry(status: &Value, alias: &str) -> Value {
  status["hosts"]
    .as_array()
    .expect("the hosts read")
    .iter()
    .find(|entry| entry["alias"] == json!(alias))
    .cloned()
    .unwrap_or(Value::Null)
}

#[tokio::test]
async fn a_host_row_whose_alias_left_the_ssh_config_answers_404_and_leaves_the_list() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("gone-host");
  let _home_env = use_home(&home);
  crate::test_support::set_bound_answer(0, "exit 0");
  // host0 has a host row. host1 is bound to the router login, so its verdict is seeded through that login.
  let (status, _, _) =
    call(home.router.clone(), Method::POST, "/api/host-auth/rows/host:host0/check", "").await;
  assert_eq!(status, StatusCode::OK, "the check of host0 answers");
  let (status, _, _) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/rows/login:{}/check", home.router_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::OK, "the check of the router login answers");
  let (_, before) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_ne!(host_entry(&before, "host0"), Value::Null, "host0 holds a verdict");
  let host1_before = host_entry(&before, "host1");
  assert_ne!(host1_before, Value::Null, "host1 holds a verdict with its history");

  write_ssh_config(&home, "Host host1\n  HostName host1.example.internal\n");
  let probes = crate::test_support::bound_probe_calls();
  let (status, _, body) =
    call(home.router.clone(), Method::POST, "/api/host-auth/rows/host:host0/check", "").await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  let detail: Value = serde_json::from_str(&body).expect("the detail is JSON");
  assert_eq!(detail["detail"], json!("host alias \"host0\" is not in the ssh config"));
  assert_eq!(crate::test_support::bound_probe_calls(), probes, "no probe ran");

  let (_, after) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_eq!(host_entry(&after, "host0"), Value::Null, "the state drops host0");
  let rows = after["rows"].as_array().expect("the rows read");
  assert!(rows.iter().all(|row| row["id"] != json!("host:host0")), "the rows drop host0");
  let (status, _) = get_json(home.router.clone(), "/api/host-auth/rows/host:host0").await;
  assert_eq!(status, StatusCode::NOT_FOUND, "the next read finds no row for host0");
  assert_eq!(host_entry(&after, "host1"), host1_before, "host1 keeps its saved history");
}

#[tokio::test]
async fn a_login_row_whose_alias_left_the_ssh_config_answers_409_and_stays_listed() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("gone-login");
  let _home_env = use_home(&home);
  write_ssh_config(&home, "Host host0\n  HostName host0.example.internal\n");
  let probes = crate::test_support::bound_probe_calls();
  let (status, _, body) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/rows/login:{}/check", home.router_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::CONFLICT);
  let detail: Value = serde_json::from_str(&body).expect("the detail is JSON");
  assert_eq!(
    detail["detail"],
    json!(format!(
      "browser login {:?}: host alias \"host1\" is not in the ssh config",
      home.router_name
    ))
  );
  assert_eq!(crate::test_support::bound_probe_calls(), probes, "no probe ran");
  let id = json!(format!("login:{}", home.router_name));
  let listed = |status: &Value, list: &str| {
    status["summary"][list].as_array().expect("the list").iter().filter(|row| **row == id).count()
  };
  let (_, status_body) = get_json(home.router.clone(), "/api/host-auth/status").await;
  let rows = status_body["rows"].as_array().expect("the rows read");
  let row =
    rows.iter().find(|row| row["id"] == id).expect("the configured login's row stays listed");
  assert_eq!(row["state"], json!("broken"));
  let detail = row["detail"].as_str().expect("the reason");
  assert!(detail.contains(&home.router_name) && detail.contains("host1"), "{detail}");
  assert_eq!((listed(&status_body, "broken"), listed(&status_body, "needs_user")), (1, 0));

  write_ssh_config(&home, SSH_CONFIG);
  let (_, status_body) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_eq!(listed(&status_body, "broken"), 0, "the alias is back");
}

#[tokio::test]
async fn a_login_bound_to_a_second_name_of_a_host_line_is_checked_under_it_and_adds_no_row() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("second-name");
  let _home_env = use_home(&home);
  // The router login is bound to host1, which shares its line with the listed name.
  write_ssh_config(&home, "Host jump host1\n  HostName host1.example.internal\n");
  crate::test_support::set_bound_answer(0, "exit 0");
  let id = format!("login:{}", home.router_name);
  let (status, _, body) =
    call(home.router.clone(), Method::POST, &format!("/api/host-auth/rows/{id}/check"), "").await;
  assert_eq!(status, StatusCode::OK, "{body}");
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("ok"));

  // The round probes the host once, under the alias the login states.
  let (state_path, config_path) = host_auth::default_paths().expect("the paths resolve");
  let login: BrowserLoginConfig = serde_json::from_value(json!({
    "name": home.router_name,
    "label": "host1 login router",
    "host": "host1",
    "login_command": ["/nonexistent/login"],
    "approval_url_pattern": "https://device\\.example\\S*",
    "readback_command": ["/bin/true"],
  }))
  .expect("the login config parses");
  let logins = [login];
  let probed = Mutex::new(Vec::new());
  host_auth::run_round_with(true, &state_path, &config_path, &logins, &Borrow::new(&[]), |alias| {
    probed.lock().expect("the probe log").push(alias);
    async { Ok((0, String::new())) }
  })
  .await
  .expect("the round runs");
  assert_eq!(*probed.lock().expect("the probe log"), ["host1"]);

  let (_, status_body) = get_json(home.router.clone(), "/api/host-auth/status").await;
  let rows = status_body["rows"].as_array().expect("the rows read");
  assert!(
    rows.iter().all(|row| row["kind"] == json!("login")),
    "no name of the line has a host row"
  );
  let state = host_auth::read_state(&state_path).expect("the state reads");
  let ssh_hosts = host_auth::readable_ssh_hosts(&config_path);
  let records = host_auth::host_logins(&state, ssh_hosts.as_ref()).expect("the records read");
  assert!(records.iter().any(|record| record.alias == "host1" && record.status == "ok"));
}

#[tokio::test]
async fn a_tailscale_host_row_whose_alias_left_the_ssh_config_answers_404_and_leaves_the_list() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("gone-tailscale");
  let _home_env = use_home(&home);
  write_ssh_config(
    &home,
    &format!("{SSH_CONFIG}Host {TAILSCALE_HOST}\n  HostName {TAILSCALE_HOST}.example.internal\n"),
  );
  // A check of a Tailscale host writes no verdict, so the row is seeded by a probe of its alias, as a round writes it.
  let (state_path, config_path) = host_auth::default_paths().expect("the paths resolve");
  host_auth::probe_alias_with(
    &state_path,
    &config_path,
    TAILSCALE_HOST,
    &[],
    crate::test_support::bound_probe,
  )
  .await
  .expect("the seeding probe answers");
  let (_, before) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_ne!(host_entry(&before, TAILSCALE_HOST), Value::Null, "the Tailscale host holds a row");

  write_ssh_config(&home, SSH_CONFIG);
  let probes = crate::test_support::bound_probe_calls();
  let (status, _, body) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/rows/host:{TAILSCALE_HOST}/check"),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::NOT_FOUND, "the check answers 404, not the Tailscale 200");
  let detail: Value = serde_json::from_str(&body).expect("the detail is JSON");
  assert_eq!(
    detail["detail"],
    json!(format!("host alias {TAILSCALE_HOST:?} is not in the ssh config"))
  );
  assert_eq!(crate::test_support::bound_probe_calls(), probes, "no probe ran");

  let (_, after) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_eq!(host_entry(&after, TAILSCALE_HOST), Value::Null, "the state drops the Tailscale host");
  assert_ne!(host_entry(&after, "host1"), Value::Null, "host1 stays listed");
  let (status, _) =
    get_json(home.router.clone(), &format!("/api/host-auth/rows/host:{TAILSCALE_HOST}")).await;
  assert_eq!(status, StatusCode::NOT_FOUND, "the next read finds no row for the Tailscale host");
}

#[tokio::test]
async fn a_login_on_a_tailscale_host_whose_alias_left_the_ssh_config_fails_by_name() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("a temporary home");
  let state_path = dir.path().join("host_auth.json");
  let config_path = dir.path().join("ssh_config");
  std::fs::write(&config_path, "Host host1\n  HostName host1.example.internal\n")
    .expect("the ssh config writes");
  let login: BrowserLoginConfig = serde_json::from_value(json!({
    "name": "router-tail",
    "label": "tail router",
    "host": "tail-host",
    "login_command": ["/nonexistent/login"],
    "approval_url_pattern": "https://device\\.example\\S*",
    "readback_command": ["/bin/true"],
  }))
  .expect("the login config parses");

  let Err(error) = rows::check_row(
    &state_path,
    &config_path,
    std::slice::from_ref(&login),
    &["tail-host".to_string()],
    "login:router-tail",
    false,
    crate::test_support::bound_probe,
  )
  .await
  else {
    panic!("the alias is not in the config, so the check fails before the Tailscale answer");
  };
  assert_eq!(
    format!("{error:#}"),
    "browser login \"router-tail\": host alias \"tail-host\" is not in the ssh config"
  );
  assert!(error.downcast_ref::<AliasNotInConfig>().is_some(), "{error:#}");
  let state = crate::state_file::read_state(&state_path).expect("the state reads");
  let aliases: Vec<&str> = host_auth::host_entries(&state)
    .expect("the hosts read")
    .iter()
    .map(|entry| host_auth::alias_of(entry).expect("the alias reads"))
    .collect();
  assert_eq!(aliases, vec!["host1"], "the state lists the config's hosts only");
}

#[tokio::test]
#[ignore = "integration"]
async fn a_check_past_its_timeout_leaves_no_process_of_its_tree_and_answers_within_the_margin() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("tree");
  let _home_env = use_home(&home);
  let started = Instant::now();
  let (status, _, body) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/rows/login:{}/check", home.tree_name),
    "",
  )
  .await;
  let elapsed = started.elapsed();
  assert_eq!(status, StatusCode::OK);
  let row: Value = serde_json::from_str(&body).expect("the row is JSON");
  assert_eq!(row["state"], json!("needs_user"), "a check its timeout ended asks the user");
  assert!(
    elapsed <= Duration::from_secs(32),
    "the 30 s readback timeout ends the check by 32 s, took {elapsed:?}"
  );

  let script = home.dir.path().join(format!("{}-tree-readback", home.prefix));
  for pid_file in [script.with_extension("root"), script.with_extension("child")] {
    let pid: u32 = fs::read_to_string(&pid_file)
      .expect("the readback recorded its pid")
      .trim()
      .parse()
      .expect("the pid parses");
    let deadline = Instant::now() + Duration::from_secs(2);
    while is_running(pid) {
      assert!(Instant::now() < deadline, "process {pid} of the timed-out tree survived");
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }
}

#[tokio::test]
async fn the_input_route_answers_its_status_codes_and_gives_the_value_once() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("input-route");
  let _home_env = use_home(&home);
  let input = |name: &str| format!("/api/host-auth/logins/{name}/input");

  let (status, _, _) =
    call(home.router.clone(), Method::POST, &input("nope"), r#"{"value":"x"}"#).await;
  assert_eq!(status, StatusCode::NOT_FOUND);
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &input(&home.ok_name), r#"{"value":"x"}"#).await;
  assert_eq!(status, StatusCode::CONFLICT, "a login with no input_prompt takes no input");
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &input(&home.input_name), r#"{"value":"x"}"#).await;
  assert_eq!(
    status,
    StatusCode::CONFLICT,
    "a login with no attempt waiting for approval takes no input"
  );

  let (status, _, _) = call(
    home.router.clone(),
    Method::POST,
    &format!("/api/host-auth/logins/{}/start", home.input_name),
    "",
  )
  .await;
  assert_eq!(status, StatusCode::SEE_OTHER);
  let deadline = Instant::now() + Duration::from_secs(5);
  while !live_input_open(&home.input_name) {
    assert!(Instant::now() < deadline, "the attempt waits for its value");
    tokio::time::sleep(Duration::from_millis(10)).await;
  }
  for body in
    [r#"{"value":""}"#, r#"{"value":"   "}"#, "{\"value\":\"a\\nb\"}", r#"{"value":3}"#, "not json"]
  {
    let (status, _, _) =
      call(home.router.clone(), Method::POST, &input(&home.input_name), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
  }

  let value = "CODE-ROUTE-5A6B";
  let (status, _, answer) = call(
    home.router.clone(),
    Method::POST,
    &input(&home.input_name),
    &format!(r#"{{"value":"  {value}  "}}"#),
  )
  .await;
  assert_eq!(status, StatusCode::OK);
  assert_eq!(answer, r#"{"ok":true}"#, "the answer carries no part of the value");
  let (status, _, _) =
    call(home.router.clone(), Method::POST, &input(&home.input_name), r#"{"value":"again"}"#).await;
  assert_eq!(status, StatusCode::CONFLICT, "a second value finds no sink");

  let row = settle(&home.router, &format!("login:{}", home.input_name)).await;
  assert_eq!(row["state"], json!("ok"));
  let got = fs::read_to_string(home.dir.path().join(format!("{}-input-login.got", home.prefix)))
    .expect("the login read it");
  assert_eq!(got, value);
  let state = fs::read_to_string(host_auth::default_state_path().expect("the state path"))
    .expect("the state reads");
  assert!(!state.contains(value), "the value is in no state file");
}

fn live_input_open(name: &str) -> bool {
  browser_login::live_attempt(name)
    .is_some_and(|attempt| attempt.input_open && attempt.phase == Phase::WaitingForApproval)
}

#[tokio::test]
async fn the_status_route_lists_every_row_once_and_its_summary_lists_are_disjoint() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("status-route");
  let _home_env = use_home(&home);
  let mut state = host_auth::empty_state();
  state.insert(
    "hosts".to_string(),
    json!([
      {"alias": "host0", "hostname": "host0.example.internal", "status": "unreachable", "detail": "exit 255"},
      {"alias": "host1", "hostname": "host1.example.internal", "status": "router-rejected", "detail": ""},
    ]),
  );
  crate::state_file::save_state(&state, &host_auth::default_state_path().expect("the state path"))
    .expect("the state writes");
  let (status, body) = get_json(home.router.clone(), "/api/host-auth/status").await;
  assert_eq!(status, StatusCode::OK);
  let rows = body["rows"].as_array().expect("the rows are a list");
  // Twelve logins, and the one ssh host without a login: host0. host1 is renewed by a login, so it has no row.
  assert_eq!(rows.len(), 13);
  assert!(rows.iter().any(|row| row["id"] == json!("host:host0")));
  let needs = body["summary"]["needs_user"].as_array().expect("the needs-user list");
  let broken = body["summary"]["broken"].as_array().expect("the broken list");
  let due = body["summary"]["due_for_renewal"].as_array().expect("the due list");
  for id in needs.iter().chain(broken.iter()) {
    assert!(!due.contains(id), "no row is in two lists");
  }
  assert!(needs.iter().all(|id| !broken.contains(id)), "no row is in both lists");
}

#[tokio::test]
#[ignore = "integration"]
async fn the_page_renders_from_the_persisted_state_and_runs_no_check() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let home = home("page-persisted");
  let _home_env = use_home(&home);
  let state_path = host_auth::default_state_path().expect("the state path");
  fs::write(
    &state_path,
    format!(
      "{}\n",
      json!({
        "probed_at": "2026-11-18T08:19:00.676000+00:00",
        "probe_running": false,
        "interval_sec": 1620,
        "hosts": [{
          "alias": "host0",
          "hostname": "host0.example.internal",
          "status": "ok",
          "detail": "",
          "last_probe_at": "2026-11-18T08:19:00+00:00",
          "last_change_at": null,
          "last_ok_at": null,
        }, {
          "alias": "host1",
          "hostname": "host1.example.internal",
          "status": "router-rejected",
          "detail": "Permission denied (keyboard-interactive).",
          "last_probe_at": "2026-11-18T08:19:00+00:00",
          "last_change_at": null,
          "last_ok_at": null,
        }],
        "logins": {
          (home.router_name.clone()): {"last_approved_at": "2026-11-18T08:16:29.928976+00:00"},
        },
      })
    ),
  )
  .expect("the fixture writes");
  let started = Instant::now();
  let (status, _, body) = call(home.router.clone(), Method::GET, "/host-auth", "").await;
  assert_eq!(status, StatusCode::OK);
  assert!(started.elapsed() < Duration::from_secs(1), "the page answers at once");
  assert!(
    body.contains(&format!("data-row=\"login:{}\"", home.router_name)),
    "the login has a row"
  );
  assert!(body.contains("data-row=\"host:host0\""), "the host without a login has a row");
  // The home configures twelve logins. Each login row has one id, and the router login's id is
  // the fragment that its row link names, so `/host-auth#login:<name>` opens that row.
  let login_rows = body.matches("data-kind=\"login\"").count();
  assert_eq!(login_rows, 12, "every configured login has a row");
  assert_eq!(
    body.matches(" id=\"login:").count(),
    login_rows,
    "each login row carries one login id"
  );
  let fragment = login_row_link(&home.router_name);
  let id = fragment.split_once('#').expect("the row link has a fragment").1;
  assert_eq!(
    body.matches(&format!(" id=\"{id}\"")).count(),
    1,
    "the router login's row has its id once"
  );
  assert!(
    !home.dir.path().join(format!("{}-marked-readback.ran", home.prefix)).exists(),
    "no check ran"
  );
}

#[tokio::test]
async fn the_page_and_the_row_routes_claim_their_slashed_forms_for_the_redirect() {
  assert!(!matches("/host-auth/logins"), "the removed logins page is no longer a route");
  assert!(
    !matches("/api/host-auth/logins/aws-sso/readback"),
    "the removed readback route is not claimed"
  );
  assert!(matches("/api/host-auth/logins/aws-sso/start"));
  assert!(matches("/api/host-auth/logins/aws-sso/input"));
  assert!(matches("/api/host-auth/rows/login:aws-sso/check"));
  assert!(matches("/api/host-auth/rows/login:aws-sso/"));
  for path in [
    "/host-auth/logins/",
    "/api/host-auth/logins//start",
    "/api/host-auth/logins/a/b/start",
    "/api/host-auth/rows//check",
    "/api/host-auth/rows/a/b/check",
  ] {
    assert!(!matches(path), "{path} should not be claimed");
  }
}

#[tokio::test]
#[ignore = "integration"]
async fn the_routes_state_each_claude_login_from_its_credentials_and_write_nothing() {
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let dir = tempfile::tempdir().expect("temporary directory exists");
  let now = OffsetDateTime::now_utc().unix_timestamp();
  let token = |expires: i64| {
    format!(r#"{{"claudeAiOauth":{{"accessToken":"synthetic","expiresAt":{}}}}}"#, expires * 1000)
  };
  let logins = [
    ("main", token(now + 3600), "ok"),
    ("second", token(now - 3600), "needs_user"),
    ("third", "{\"claudeAiOauth\":".to_string(), "broken"),
  ];
  let mut config = "backends:
  options:
    - {id: page-test, label: Page test, type: page-test, model: m}
  calls:
    new_session: page-test
accounts:
  claude:
"
  .to_string();
  for (label, credentials, _) in &logins {
    let login_dir = dir.path().join(label);
    fs::create_dir(&login_dir).expect("the login directory creates");
    fs::write(login_dir.join(".credentials.json"), credentials).expect("the file writes");
    config.push_str(&format!("    - {{label: {label}, config_dir: '{}'}}\n", login_dir.display()));
  }
  let router = router_at(dir.path(), &config);
  let _home_env = HomeEnv {
    charliebot_home: std::env::var_os(charliebot_core::home::CHARLIEBOT_HOME_ENV),
    home: std::env::var_os("HOME"),
  };
  // SAFETY: the test holds the round-slot lock, so no other test writes these variables.
  unsafe {
    std::env::set_var(charliebot_core::home::CHARLIEBOT_HOME_ENV, dir.path());
    std::env::set_var("HOME", dir.path());
  }

  let (status, _, page) = call(router.clone(), Method::GET, "/host-auth", "").await;
  assert_eq!(status, StatusCode::OK);
  for (label, credentials, state) in &logins {
    let id = format!("login:claude-{label}");
    assert!(page.contains(&format!("id=\"{id}\"")), "the page lists {id}");
    let (status, _, body) =
      call(router.clone(), Method::POST, &format!("/api/host-auth/rows/{id}/check"), "").await;
    assert_eq!(status, StatusCode::OK);
    let row: Value = serde_json::from_str(&body).expect("the row is JSON");
    assert_eq!(row["state"], json!(state), "{id}");
    let file = dir.path().join(label).join(".credentials.json");
    assert_eq!(&fs::read_to_string(file).expect("the file reads"), credentials);
  }
}
