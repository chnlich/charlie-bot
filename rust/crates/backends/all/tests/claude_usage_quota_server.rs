//! The Claude quota account against a loopback fake of the usage endpoint. The fake serves its scripted responses in
//! order and records every request. A fake `claude` on `PATH` answers the version probe, and a stub `claude` renews the
//! login's token, so no real CLI runs and no real login directory is read.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, Permissions};
use std::future::Future;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use charliebot_agents::quota_ledger::{CooldownReason, QuotaLedger};
use charliebot_backends::drivers::claude_code::ClaudeHost;
use charliebot_backends::drivers::claude_code::claude_accounts::ClaudeAccountState;
use charliebot_backends::drivers::claude_code::test_support::fake_program_bin;
use charliebot_backends::drivers::claude_code::token_renewal::CliRenewal;
use charliebot_backends::drivers::claude_code::usage_logs::ClaudeLogs;
use charliebot_backends::drivers::claude_code::usage_quota::{
  ClaudeQuotaAccount, QuotaAccounts, QuotaHttp,
};
use charliebot_backends::shared::quota::PanelAccount;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::slot::QuotaBucketKey;
use charliebot_core::test_support::{RecordedEvents, install_events};
use charliebot_services::RuntimeHooks;
use charliebot_services::account_usage::ALL_MODELS;
use charliebot_services::usage::{QuotaAccount, UsageSourceImpl};
use charliebot_store::metadata::UtcDateTime;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use time::Duration;
use tokio::runtime::Builder;

const FRESH: &str = r#"{"claudeAiOauth":{"accessToken":"tok-fresh","refreshToken":"ref-fresh","expiresAt":4102444800000}}"#;
const STALE: &str = r#"{"claudeAiOauth":{"accessToken":"tok-stored","refreshToken":"ref-stored","expiresAt":1000,"scopes":["user:inference"]}}"#;
const PANEL: &str = r#"{"fiveHour":{"utilization":12,"resetsAt":"2026-10-18T15:00:00Z"},"sevenDay":{"utilization":34,"resetsAt":"2026-10-20T00:00:00Z"}}"#;

/// How the stub `claude` answers a renewal: it publishes a renewed token, or exits 1 as a refused refresh does.
#[derive(Clone, Copy)]
enum StubCli {
  Publishes,
  Refuses,
}

/// Serializes the tests that run a process: `PATH` is process-wide, so one test at a time names the fake `claude`.
static PATH_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
struct Recorded {
  headers: HashMap<String, String>,
}

type Routes = HashMap<&'static str, VecDeque<(u16, String)>>;

/// The fake server and its files for one test. Every test gets its own root, login directory and bin directory.
struct Fixture {
  root: TempDir,
  base: String,
  recorded: Arc<Mutex<Vec<(String, Recorded)>>>,
  state: Arc<ClaudeAccountState>,
  ledger: Arc<QuotaLedger>,
  login_dir: PathBuf,
  credentials: PathBuf,
  bin: PathBuf,
  claude_runs: PathBuf,
  stub: PathBuf,
  stub_runs: PathBuf,
}

impl Fixture {
  fn new(credentials: &str, usage: Vec<(u16, &str)>, stub_cli: StubCli) -> Self {
    let root = TempDir::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let routes: Routes = HashMap::from([("/usage", scripted(usage))]);
    let routes = Arc::new(Mutex::new(routes));
    let recorded = Arc::new(Mutex::new(Vec::new()));
    {
      let routes = Arc::clone(&routes);
      let recorded = Arc::clone(&recorded);
      thread::spawn(move || {
        for stream in listener.incoming() {
          serve(stream.expect("the fake server accepts"), &routes, &recorded);
        }
      });
    }

    let login_dir = root.path().join("login");
    fs::create_dir_all(&login_dir).unwrap();
    let credentials_path = login_dir.join(".credentials.json");
    fs::write(&credentials_path, credentials).unwrap();

    let bin = root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude_runs = root.path().join("claude-runs");
    symlink(fake_program_bin(), bin.join("claude")).unwrap();
    let probe = json!({"claude": [
      {"append": {"path": claude_runs, "text": "run\n"}},
      {"stdout": "2.1.300 (Claude Code)\n"},
      {"exit": 0},
    ]});
    fs::write(bin.join(charliebot_core::paths::PROBE_FILE_NAME), probe.to_string()).unwrap();

    let stub = root.path().join("stub-claude");
    let stub_runs = root.path().join("renewal-runs");
    let answer = match stub_cli {
      // Shell builtins only: `with_claude` narrows PATH to the fake claude, which holds no coreutils. The renewal
      // wrote the file at 0600 already, and an in-place write keeps that mode.
      StubCli::Publishes => {
        format!(
          "printf '%s' '{}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\nexit 0\n",
          renewed_credentials()
        )
      }
      StubCli::Refuses => {
        "echo 'Error: refresh token rejected for chao@example.com (invalid_grant)' >&2\nexit 1\n"
          .to_string()
      }
    };
    fs::write(&stub, format!("#!/bin/sh\necho run >> '{}'\n{answer}", stub_runs.display()))
      .unwrap();
    fs::set_permissions(&stub, Permissions::from_mode(0o755)).unwrap();

    let ledger = Arc::new(QuotaLedger::open(&root.path().join("home")));
    Self {
      root,
      base,
      recorded,
      state: Arc::new(ClaudeAccountState::default()),
      ledger,
      login_dir,
      credentials: credentials_path,
      bin,
      claude_runs,
      stub,
      stub_runs,
    }
  }

  fn http(&self) -> Arc<QuotaHttp> {
    let client = http_client::client(&Settings::default()).unwrap();
    let renewal = CliRenewal::with_program(self.stub.clone().into_os_string());
    Arc::new(QuotaHttp::new(client, &format!("{}/usage", self.base), renewal))
  }

  fn account(&self, label: &str) -> PanelAccount<ClaudeQuotaAccount> {
    self.account_with(label, self.http())
  }

  /// A login on a shared client, as the pool's accounts share one, so one endpoint outage is seen by all of them.
  fn account_with(&self, label: &str, http: Arc<QuotaHttp>) -> PanelAccount<ClaudeQuotaAccount> {
    PanelAccount(ClaudeQuotaAccount::new(
      label,
      self.credentials.clone(),
      Arc::clone(&self.state),
      Arc::clone(&self.ledger),
      http,
    ))
  }

  /// Runs `body` with `PATH` naming only the fake `claude`, so the version probe never starts a real CLI.
  fn with_claude<T>(&self, body: impl FnOnce() -> T) -> T {
    let _guard: MutexGuard<'_, ()> = PATH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = env::var_os("PATH");
    // SAFETY: PATH_LOCK serializes the tests that run a process, and nothing else in this binary reads PATH.
    unsafe { env::set_var("PATH", &self.bin) };
    let result = body();
    // SAFETY: as above. The lock is still held.
    unsafe {
      match previous {
        Some(path) => env::set_var("PATH", path),
        None => env::remove_var("PATH"),
      }
    }
    result
  }

  fn requests(&self, route: &str) -> Vec<Recorded> {
    self
      .recorded
      .lock()
      .unwrap()
      .iter()
      .filter(|(path, _)| path == route)
      .map(|(_, request)| request.clone())
      .collect()
  }

  /// The renewals the stub `claude` has run.
  fn renewal_runs(&self) -> usize {
    fs::read_to_string(&self.stub_runs).map_or(0, |text| text.lines().count())
  }

  fn claude_runs(&self) -> usize {
    fs::read_to_string(&self.claude_runs).map_or(0, |text| text.lines().count())
  }

  fn credentials_text(&self) -> String {
    fs::read_to_string(&self.credentials).unwrap()
  }

  fn credentials_mode(&self) -> u32 {
    fs::metadata(&self.credentials).unwrap().permissions().mode() & 0o777
  }

  /// A config with one pool login whose directory is this fixture's login directory.
  fn config_with_pool_dir(&self, config_dir: &str) -> CharlieBotConfig {
    let home = self.root.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
      home.join("config.yaml"),
      format!(
        "paths:\n  worktree_dir: '{}'\naccounts:\n  claude:\n    - label: invite-1\n      config_dir: '{config_dir}'\n",
        self.root.path().join("worktrees").display(),
      ),
    )
    .unwrap();
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("backends.claude_code", |hooks| {
        charliebot_backends::drivers::claude_code::register(hooks).map(|_| ())
      })
      .unwrap();
    registry.load_config(&home).unwrap()
  }

  fn pool_config(&self) -> CharlieBotConfig {
    self.config_with_pool_dir(&self.login_dir.display().to_string())
  }

  fn host(&self) -> ClaudeHost {
    ClaudeHost {
      home: self.root.path().to_path_buf(),
      claude_config_dir: self.root.path().join("claude-home"),
    }
  }
}

struct WorkingDirectoryRestore(PathBuf);

impl Drop for WorkingDirectoryRestore {
  fn drop(&mut self) {
    env::set_current_dir(&self.0).expect("the original working directory is restored");
  }
}

fn scripted(responses: Vec<(u16, &str)>) -> VecDeque<(u16, String)> {
  responses.into_iter().map(|(status, body)| (status, body.to_string())).collect()
}

fn serve(mut stream: TcpStream, routes: &Mutex<Routes>, recorded: &Mutex<Vec<(String, Recorded)>>) {
  let mut reader = BufReader::new(stream.try_clone().unwrap());
  let mut request_line = String::new();
  reader.read_line(&mut request_line).unwrap();
  let path = request_line.split_whitespace().nth(1).unwrap_or_default().to_string();
  let mut headers = HashMap::new();
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let line = line.trim_end();
    if line.is_empty() {
      break;
    }
    if let Some((name, value)) = line.split_once(':') {
      headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
  }
  let length: usize = headers.get("content-length").map_or(0, |length| length.parse().unwrap());
  // The body is read so the connection is left at the next request; no test reads it.
  let mut body = vec![0; length];
  reader.read_exact(&mut body).unwrap();
  recorded.lock().unwrap().push((path.clone(), Recorded { headers }));

  let (status, payload) = routes
    .lock()
    .unwrap()
    .get_mut(path.as_str())
    .and_then(VecDeque::pop_front)
    .unwrap_or_else(|| (599, format!("no scripted response for {path}")));
  let response = format!(
    "HTTP/1.1 {status} scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
    payload.len()
  );
  stream.write_all(response.as_bytes()).unwrap();
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
  Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
}

fn now_ms() -> i64 {
  SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

#[ignore = "integration"]
#[test]
fn a_fresh_token_fetches_the_panel_without_renewal_and_probes_the_cli_once() {
  let fixture = Fixture::new(FRESH, vec![(200, PANEL), (200, PANEL)], StubCli::Refuses);
  let account = fixture.account("work (default)");

  let (first, second) =
    fixture.with_claude(|| block_on(async { (account.fetch().await, account.fetch().await) }));

  let first = first.expect("the usage request succeeds").expect("a fresh token fetches the panel");
  assert!(second.expect("the second usage request succeeds").is_some());
  assert_eq!(first["windows"][0]["utilization"], json!(12.0));
  let usage = fixture.requests("/usage");
  assert_eq!(usage.len(), 2);
  assert_eq!(usage[0].headers["authorization"], "Bearer tok-fresh");
  assert_eq!(usage[0].headers["anthropic-beta"], "oauth-2025-04-20");
  assert_eq!(usage[0].headers["user-agent"], "claude-code/2.1.300");
  assert_eq!(fixture.renewal_runs(), 0, "a fresh token is not renewed");
  assert_eq!(fixture.claude_runs(), 1, "the version probe runs once per state");
  assert_eq!(fixture.credentials_text(), FRESH);
}

#[ignore = "integration"]
#[test]
fn an_expired_token_renews_once_and_rewrites_the_credentials_file() {
  let fixture = Fixture::new(STALE, vec![(401, "{}"), (200, PANEL)], StubCli::Publishes);
  let account = fixture.account("work (default)");
  let before = now_ms();

  let result = fixture.with_claude(|| block_on(account.fetch()));

  assert!(result.expect("the usage request succeeds").is_some());
  let usage = fixture.requests("/usage");
  assert_eq!(usage.len(), 2);
  assert_eq!(usage[0].headers["authorization"], "Bearer tok-stored");
  assert_eq!(usage[1].headers["authorization"], "Bearer tok-new");
  assert_eq!(fixture.renewal_runs(), 1, "the Claude CLI renews the expired token once");

  let file: Value = serde_json::from_str(&fixture.credentials_text()).unwrap();
  let oauth = &file["claudeAiOauth"];
  assert_eq!(oauth["accessToken"], "tok-new");
  assert_eq!(oauth["refreshToken"], "ref-new");
  let expires = oauth["expiresAt"].as_i64().unwrap();
  assert!(
    (expires - before - 28_800_000).abs() < 5_000,
    "expiresAt is the renewal's span from now, got {expires}"
  );
  let keys: Vec<&str> = oauth.as_object().unwrap().keys().map(String::as_str).collect();
  assert_eq!(keys, ["accessToken", "refreshToken", "expiresAt", "scopes"]);
  assert_eq!(fixture.credentials_mode(), 0o600);
}

#[ignore = "integration"]
#[test]
fn a_refused_renewal_leaves_the_credentials_and_reports_a_failed_refresh() {
  let fixture = Fixture::new(STALE, vec![(401, "{}")], StubCli::Refuses);
  let account = fixture.account("work (default)");

  let result = fixture.with_claude(|| block_on(account.fetch()));

  assert!(result.expect("a refused renewal returns no reading").is_none());
  assert_eq!(account.last_error(), "token refresh failed");
  assert_eq!(fixture.requests("/usage").len(), 1);
  assert_eq!(fixture.renewal_runs(), 1);
  assert_eq!(fixture.credentials_text(), STALE);
}

#[ignore = "integration"]
#[test]
fn a_refused_renewal_keeps_the_reading_under_a_fixed_reason_and_logs_the_cli_reason() {
  let fixture = Fixture::new(FRESH, vec![(200, PANEL), (401, "{}")], StubCli::Refuses);
  let account = fixture.account("work (default)");
  let events = RecordedEvents::default();
  let _capture = install_events(Arc::new(events.clone()));

  let reading =
    fixture.with_claude(|| block_on(account.fetch())).expect("the first reading succeeds");
  let mut entry = reading.expect("the first reading holds the windows");
  let refused =
    fixture.with_claude(|| block_on(account.fetch())).expect("a refused renewal returns no error");
  assert!(refused.is_none());
  assert_eq!(fixture.renewal_runs(), 1);

  // The panel keeps the reading's windows and says only that the renewal failed.
  account.annotate(&mut entry, UtcDateTime::now()).unwrap();
  assert_eq!(entry["stale_reason"], json!("login renewal failed"));

  // The CLI's reason, with the e-mail address redacted, goes to the server log under the login's label.
  let warnings: Vec<_> = events
    .events()
    .into_iter()
    .filter(|event| {
      event.get("message").is_some_and(|message| message == "ext_usage_token_renewal_failed")
    })
    .collect();
  assert_eq!(warnings.len(), 1, "one refused renewal logs one warning");
  assert_eq!(warnings[0]["account"], "work (default)");
  let cause = &warnings[0]["cause"];
  assert!(
    cause.starts_with("Error: refresh token rejected for <email> (invalid_grant)"),
    "{cause}"
  );
  assert!(!cause.contains("chao@example.com"), "{cause}");
}

#[ignore = "integration"]
#[test]
fn a_pool_login_whose_renewal_was_refused_is_marked_only_after_an_auth_failure_is_recorded() {
  let fixture = Fixture::new(STALE, vec![(401, "{}")], StubCli::Refuses);
  let config = fixture.pool_config();
  let accounts = QuotaAccounts::new(Arc::clone(&fixture.state), fixture.http());
  let logins = accounts.derive(&fixture.host(), &config).unwrap();
  let invite = logins.iter().find(|login| login.label() == "invite-1").unwrap();

  let result = fixture.with_claude(|| block_on(invite.fetch()));
  assert!(result.expect("a refused renewal returns no reading").is_none());
  assert_eq!(invite.last_error(), "token refresh failed");

  // The refused login keeps its access token on disk, so the pool still judges it healthy.
  let mut entry = Map::new();
  invite.annotate(&mut entry, UtcDateTime::now()).unwrap();
  assert!(!entry.contains_key("login_required"));

  fixture
    .ledger
    .record(
      QuotaBucketKey::Account {
        provider: "claude".to_string(),
        account: "invite-1".to_string(),
        scope: ALL_MODELS.to_string(),
      },
      CooldownReason::AuthRefused,
      "authentication refused",
      None,
      UtcDateTime::now(),
    )
    .unwrap();
  invite.annotate(&mut entry, UtcDateTime::now()).unwrap();
  assert_eq!(entry["login_required"], json!(fixture.login_dir.display().to_string()));
}

#[ignore = "integration"]
#[test]
fn a_rate_limited_account_backs_off_without_a_second_request() {
  let fixture = Fixture::new(STALE, vec![(429, "{}")], StubCli::Refuses);
  let account = fixture.account("work (default)");

  let (first, second) =
    fixture.with_claude(|| block_on(async { (account.fetch().await, account.fetch().await) }));

  assert!(first.expect("a rate limit returns no reading").is_none());
  assert!(second.expect("backoff returns no reading").is_none());
  assert_eq!(account.last_error(), "rate limited");
  assert_eq!(fixture.requests("/usage").len(), 1, "the backoff holds the second round back");
}

#[ignore = "integration"]
#[test]
fn a_server_error_backs_off_and_one_outage_returns_one_error() {
  let fixture =
    Fixture::new(STALE, vec![(503, "{}"), (503, "{}"), (429, "{}"), (503, "{}")], StubCli::Refuses);
  let http = fixture.http();
  let work = fixture.account_with("work (default)", Arc::clone(&http));
  let invite = fixture.account_with("invite-1", Arc::clone(&http));
  let third = fixture.account_with("third", Arc::clone(&http));
  let fourth = fixture.account_with("fourth", Arc::clone(&http));

  let (first, second, held, requests_after_hold, limited, next_outage) =
    fixture.with_claude(|| {
      block_on(async {
        let first = work.fetch().await;
        let second = invite.fetch().await;
        let held = work.fetch().await;
        let requests_after_hold = fixture.requests("/usage").len();
        let limited = third.fetch().await;
        let next_outage = fourth.fetch().await;
        (first, second, held, requests_after_hold, limited, next_outage)
      })
    });

  let error = first.unwrap_err();
  assert_eq!(
    error.to_string(),
    format!(
      "Server error '503 Service Unavailable' for url '{}/usage'\nFor more information check: \
       https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/503",
      fixture.base
    )
  );
  assert!(second.expect("a 5xx of the same outage returns no error").is_none());
  assert_eq!(invite.last_error(), "usage endpoint 503");
  assert!(held.expect("backoff returns no reading").is_none());
  assert_eq!(requests_after_hold, 2, "the backoff holds the first login's round back");
  assert!(limited.expect("a rate limit returns no reading").is_none());
  assert!(
    next_outage.is_err(),
    "an answer without a 5xx ends the outage, so the next 5xx is reported"
  );
  assert_eq!(fixture.requests("/usage").len(), 4);
}

#[ignore = "integration"]
#[test]
fn an_http_error_returns_the_status_error_text() {
  let fixture = Fixture::new(FRESH, vec![(500, "{}")], StubCli::Refuses);
  let account = fixture.account("work (default)");

  let error = fixture.with_claude(|| block_on(account.fetch())).unwrap_err();

  assert_eq!(
    error.to_string(),
    format!(
      "Server error '500 Internal Server Error' for url '{}/usage'\nFor more information check: \
       https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/500",
      fixture.base
    )
  );
}

#[test]
fn quota_accounts_returns_the_config_derivation_error() {
  let _path_guard: MutexGuard<'_, ()> = PATH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
  let fixture = Fixture::new(FRESH, vec![], StubCli::Refuses);
  let config = fixture.config_with_pool_dir("relative-login");
  let source = ClaudeLogs::new(fixture.host(), Arc::clone(&fixture.state), fixture.http());
  let original_dir = env::current_dir().unwrap();
  let deleted_dir = fixture.root.path().join("deleted-working-directory");
  fs::create_dir(&deleted_dir).unwrap();
  env::set_current_dir(&deleted_dir).unwrap();
  let restore = WorkingDirectoryRestore(original_dir);
  fs::remove_dir(&deleted_dir).unwrap();

  let error = source.quota_accounts(&config).err().unwrap();

  drop(restore);
  assert!(error.to_string().contains("reading the working directory"));
}

/// The credentials a publishing stub writes: a renewed token that lives eight hours from the fixture's start.
fn renewed_credentials() -> String {
  format!(
    r#"{{"claudeAiOauth":{{"accessToken":"tok-new","refreshToken":"ref-new","expiresAt":{},"scopes":["user:inference"]}}}}"#,
    now_ms() + 28_800_000
  )
}

#[test]
fn a_reading_newer_than_a_quota_hold_takes_the_hold_off_the_panel() {
  let fixture = Fixture::new(FRESH, vec![], StubCli::Refuses);
  let account = fixture.account("invite-1");
  let now = UtcDateTime::now();
  let ago = |minutes| UtcDateTime::from(now.into_inner() - Duration::minutes(minutes));
  let hold = QuotaBucketKey::Account {
    provider: "claude".into(),
    account: "invite-1".into(),
    scope: ALL_MODELS.into(),
  };
  fixture.ledger.record(hold, CooldownReason::QuotaError, "synthetic", None, ago(2)).unwrap();
  let listed = |sampled: UtcDateTime| {
    charliebot_backends::drivers::claude_code::claude_accounts::observe_usage_panel(
      &fixture.state,
      "invite-1",
      &json!({"fetched_at": sampled.to_str(), "windows": [{"utilization": 0.0, "window_minutes": 10080}]}),
    );
    let mut entry = Map::new();
    account.annotate(&mut entry, now).unwrap();
    entry.contains_key("cooldowns")
  };

  assert!(listed(ago(3)), "a reading from before the refusal leaves the hold");
  assert!(!listed(ago(1)), "a newer reading with use left lifts it");
}

#[ignore = "integration"]
#[test]
fn the_provider_reads_a_logins_usage_on_demand_with_one_request() {
  let fixture = Fixture::new(FRESH, vec![(200, PANEL)], StubCli::Refuses);
  let cfg = fixture.pool_config();
  let mut registry = RuntimeHooks::new();
  let host = fixture.host();
  let http = Arc::try_unwrap(fixture.http()).ok().unwrap();
  registry
    .install_package("backends.claude_code", |hooks| {
      charliebot_backends::drivers::claude_code::register_with_host(hooks, host, http).map(|_| ())
    })
    .unwrap();
  let provider = registry.account_provider_for("cc-claude").unwrap();

  let read = provider.refresh_usage(&cfg, "invite-1").expect("claude logins are read on demand");
  fixture.with_claude(|| block_on(read)).unwrap();

  assert_eq!(fixture.requests("/usage").len(), 1);
  let option = BackendOption {
    id: "claude".to_string(),
    label: "claude".to_string(),
    model: "claude-fable-5-1".to_string(),
    prompt_overlay: None,
    billing: None,
    backend_type: "cc-claude".to_string(),
    type_fields: Default::default(),
    visible: true,
  };
  let stored = provider.read_usage(&cfg, &option, "invite-1", UtcDateTime::now()).unwrap().unwrap();
  let used = stored.windows.iter().map(|window| window.utilization).collect::<Vec<_>>();
  assert_eq!(
    used,
    [0.12, 0.34],
    "the read is stored where the provider's reading comes from: {stored:?}"
  );
}
