use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use charliebot_services::{Late, RuntimeHooks, test_home};
use futures_util::future::BoxFuture;
use tempfile::TempDir;

use super::*;
use crate::poller::poller_round_with_now;

const HOST_SSH_CONFIG: &str = "Host login-a\n  HostName login-a.example.internal\n";
const AWAITS: &str = "# Tailscale SSH requires an additional check.\nTo authenticate, visit: https://login.example.net/a\n";

/// What the stubs of one home answer and record.
#[derive(Default)]
struct Stubs {
  waits: Vec<LoginWait>,
  sent: Vec<String>,
  /// A send whose text holds this fails.
  fail_on: Option<String>,
}

type StubMap = Mutex<HashMap<PathBuf, Arc<Mutex<Stubs>>>>;

fn stub_map() -> &'static StubMap {
  static STUBS: OnceLock<StubMap> = OnceLock::new();
  STUBS.get_or_init(StubMap::default)
}

fn stubs_of(features: &FeatureContext) -> Arc<Mutex<Stubs>> {
  let home = features.config.get().expect("the config reads").charliebot_home.clone();
  Arc::clone(&stub_map().lock().expect("stub map lock")[&home])
}

fn stub_waits(features: &FeatureContext) -> BoxFuture<'_, anyhow::Result<Vec<LoginWait>>> {
  Box::pin(async move { Ok(stubs_of(features).lock().expect("stubs lock").waits.clone()) })
}

fn stub_dm<'a>(
  features: &'a FeatureContext,
  _user: &'a str,
  text: &'a str,
) -> BoxFuture<'a, anyhow::Result<String>> {
  Box::pin(async move {
    let stubs = stubs_of(features);
    let mut stubs = stubs.lock().expect("stubs lock");
    if stubs.fail_on.as_deref().is_some_and(|marker| text.contains(marker)) {
      anyhow::bail!("synthetic Slack API error");
    }
    stubs.sent.push(text.to_string());
    Ok("1700000000.000100".to_string())
  })
}

/// A synthetic home with its stubs, and the clock that its rounds read.
struct Home {
  dir: TempDir,
  stubs: Arc<Mutex<Stubs>>,
  now: OffsetDateTime,
}

impl Home {
  /// A home whose config holds `logins`, each a YAML list item.
  fn new(enable_slack_dm: bool, logins: &[String]) -> Home {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = format!(
      "server:\n  public_url: https://charlie.example.test\nhost_auth:\n  enable_slack_dm: {enable_slack_dm}\n  \
       slack_dm_user: U_SYNTHETIC\n  browser_logins:\n{}",
      logins.concat()
    );
    std::fs::write(dir.path().join("config.yaml"), config).expect("config.yaml writes");
    std::fs::write(dir.path().join("ssh_config"), "").expect("ssh config writes");
    let stubs = Arc::new(Mutex::new(Stubs::default()));
    stub_map().lock().expect("stub map lock").insert(dir.path().to_path_buf(), Arc::clone(&stubs));
    let now = timestamps::parse("2026-09-15T08:00:00+00:00").expect("the fixture time parses");
    Home { dir, stubs, now }
  }

  /// A context as a server start builds it: nothing of an earlier one is kept in memory.
  fn features(&self) -> Arc<FeatureContext> {
    let mut registry = RuntimeHooks::new();
    registry
      .install_package("features.host_auth", |hooks| crate::register(hooks, &Late::default()))
      .expect("host_auth registers");
    registry.install_package("features.slack", |reg| reg.user_dm(stub_dm)).expect("slack");
    registry.install_package("triggers", |reg| reg.login_waits(stub_waits)).expect("triggers");
    test_home::features_over(self.dir.path(), Arc::new(registry))
  }

  fn state_path(&self) -> PathBuf {
    self.dir.path().join("host_auth.json")
  }

  /// The stored check result of a login with no host.
  fn set_row(&self, name: &str, status: &str) {
    host_auth::update_state(&self.state_path(), |state| {
      login_state::change_login(state, name, |record| {
        record.status = serde_json::from_value(json!(status)).expect("a login status word");
      })?;
      Ok((true, ()))
    })
    .expect("the row writes");
  }

  /// The stored ok check of a login whose approval was recorded at `approved_at`.
  fn approve(&self, name: &str, approved_at: &str) {
    host_auth::update_state(&self.state_path(), |state| {
      login_state::change_login(state, name, |record| {
        record.status = serde_json::from_value(json!("ok")).expect("a login status word");
        record.last_approved_at = Some(approved_at.to_string());
      })?;
      Ok((true, ()))
    })
    .expect("the approval writes");
  }

  /// The ask mark of a login's record, as the state file holds it now.
  fn ask_waited_at(&self, name: &str) -> Option<String> {
    let state = host_auth::read_state(&self.state_path()).expect("the state reads");
    login_state::login_state(&state, name).expect("the record reads").ask_waited_at
  }

  /// A host entry that reads ok, last probed at the home's current time.
  fn seed_ok_host(&self, alias: &str, hostname: &str) {
    let probed = isoformat(self.now);
    host_auth::update_state(&self.state_path(), |state| {
      let mut hosts = state.get("hosts").and_then(Value::as_array).cloned().unwrap_or_default();
      hosts.push(json!({
        "alias": alias,
        "hostname": hostname,
        "status": "ok",
        "detail": "",
        "last_probe_at": probed,
        "last_change_at": probed,
        "last_ok_at": probed,
      }));
      state.insert("hosts".to_string(), Value::Array(hosts));
      Ok((true, ()))
    })
    .expect("the host entry writes");
  }

  fn watch(&self, waits: &[(&str, &str, &str, &str)]) {
    self.stubs.lock().expect("stubs lock").waits = waits
      .iter()
      .map(|(login, session_id, session_name, message)| LoginWait {
        login: login.to_string(),
        session_id: session_id.to_string(),
        session_name: session_name.to_string(),
        message: message.to_string(),
      })
      .collect();
  }

  /// One poller round `minutes` after the last one, where the ssh host answers with `probe`. Returns every message so far.
  async fn round_probing(&mut self, minutes: i64, probe: (i32, &str)) -> Vec<String> {
    self.now += Duration::minutes(minutes);
    let (returncode, output) = (probe.0, probe.1.to_string());
    poller_round_with_now(
      &self.features(),
      &self.state_path(),
      &self.dir.path().join("ssh_config"),
      self.now,
      |_alias| {
        let output = output.clone();
        async move { Ok((returncode, output)) }
      },
    )
    .await
    .expect("the round runs");
    self.stubs.lock().expect("stubs lock").sent.clone()
  }

  async fn round(&mut self, minutes: i64) -> usize {
    self.round_probing(minutes, (0, "")).await.len()
  }
}

fn login(name: &str, label: &str, host: Option<&str>) -> String {
  let host = host.map(|alias| format!("      host: {alias}\n")).unwrap_or_default();
  format!(
    "    - name: {name}\n      label: {}\n      login_command: [\"login-tool\"]\n      approval_url_pattern: x\n      \
     readback_command: [\"readback-tool\"]\n{host}",
    json!(label)
  )
}

/// A login config item with a lifetime, so its approval end computes, and `on_demand` when asked.
fn login_lived(
  name: &str,
  label: &str,
  lifetime_sec: u64,
  host: Option<&str>,
  on_demand: bool,
) -> String {
  let host = host.map(|alias| format!("      host: {alias}\n")).unwrap_or_default();
  let on_demand = if on_demand { "      on_demand: true\n" } else { "" };
  format!(
    "    - name: {name}\n      label: {label}\n      login_command: [\"login-tool\"]\n      approval_url_pattern: x\n      \
     readback_command: [\"readback-tool\"]\n      lifetime_sec: {lifetime_sec}\n{host}{on_demand}"
  )
}

const WAIT: (&str, &str, &str, &str) = ("okta", "s-1", "Session One", "Unblocks the sync");
const OTHER_WAIT: (&str, &str, &str, &str) = ("okta", "s-2", "Session Two", "Unblocks the report");

#[tokio::test]
async fn an_ask_brings_one_message_until_it_ends() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  // A login on demand brings the message too once a session watches it.
  let on_demand = format!("{}      on_demand: true\n", login("okta", "Okta", None));
  let mut home = Home::new(true, &[on_demand]);
  home.set_row("okta", "needs_user");
  home.watch(&[WAIT]);

  let sent = home.round_probing(1, (0, "")).await;
  assert_eq!(
    sent,
    [
      "<@U_SYNTHETIC> <https://charlie.example.test/?session=s-1|Session One> is waiting for your login.\n\
      Unblocks the sync\nLog in: <https://charlie.example.test/host-auth#login:okta|Okta>"
    ]
  );
  assert_eq!(home.round(1).await, 1, "a later round");
  home.watch(&[OTHER_WAIT]);
  assert_eq!(home.round(1).await, 1, "another holder, after a restart");
  // A failed attempt and a replaced watch, both within ten minutes.
  home.set_row("okta", "broken");
  assert_eq!(home.round(30).await, 1);
  home.watch(&[]);
  assert_eq!(home.round(9).await, 1);
  home.set_row("okta", "needs_user");
  home.watch(&[WAIT]);
  assert_eq!(home.round(0).await, 1, "a watch registered again within ten minutes");

  home.set_row("okta", "ok");
  // Both checks finish between poller rounds.
  home.set_row("okta", "needs_user");
  assert_eq!(home.round(1).await, 2, "the row read ok, so this is a new ask under the same watch");

  home.watch(&[]);
  assert_eq!(home.round(11).await, 2);
  home.watch(&[WAIT]);
  assert_eq!(home.round(1).await, 3, "no session waited for more than ten minutes");
}

#[tokio::test]
async fn a_bound_login_and_its_host_bring_one_message() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  let logins = [login("okta", "Okta", Some("login-a"))];
  let bound = |home: &Home| {
    std::fs::write(home.dir.path().join("ssh_config"), HOST_SSH_CONFIG).expect("ssh config writes");
  };

  // Both due in one round: the ask's message goes out, also when its first send fails.
  let mut home = Home::new(true, &logins);
  bound(&home);
  home.watch(&[WAIT]);
  home.stubs.lock().expect("stubs lock").fail_on = Some("waiting for your login".to_string());
  assert_eq!(home.round_probing(1, (1, AWAITS)).await.len(), 0, "the host message waits too");
  home.stubs.lock().expect("stubs lock").fail_on = None;
  let sent = home.round_probing(1, (1, AWAITS)).await;
  assert_eq!(sent.len(), 1);
  assert!(sent[0].contains("#login:okta"), "{sent:?}");
  // The host still waits after the ask ends: the ask's message stood for it.
  home.watch(&[]);
  assert_eq!(home.round_probing(30, (1, AWAITS)).await.len(), 1);
  assert_eq!(home.round_probing(30, (1, AWAITS)).await.len(), 1);

  // The login first, the host's verdict changing under it.
  let mut home = Home::new(true, &logins);
  bound(&home);
  home.watch(&[WAIT]);
  assert_eq!(home.round_probing(1, (1, AWAITS)).await.len(), 1);
  home.watch(&[]);
  assert_eq!(home.round_probing(400, (124, "Okta verification required")).await.len(), 1);

  // The host first: its message stands for the ask that starts later. The ask after that one is new.
  let mut home = Home::new(true, &logins);
  bound(&home);
  let sent = home.round_probing(1, (1, AWAITS)).await;
  assert_eq!(sent.len(), 1, "no waiting session covers the host");
  assert!(sent[0].contains("SSH login approval needed"), "{sent:?}");
  home.watch(&[WAIT]);
  assert_eq!(home.round_probing(1, (1, AWAITS)).await.len(), 1);
  home.watch(&[]);
  assert_eq!(home.round_probing(11, (1, AWAITS)).await.len(), 1);
  home.watch(&[WAIT]);
  assert_eq!(home.round_probing(1, (1, AWAITS)).await.len(), 2);
}

#[tokio::test]
async fn a_message_needs_a_watch_and_the_switch_and_a_failed_send_holds_back_no_other() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  let logins = [login("okta", "Okta", None), login("vault", "Vault", None)];

  let mut off = Home::new(false, &logins);
  off.set_row("okta", "needs_user");
  off.watch(&[WAIT]);
  assert_eq!(off.round(1).await, 0, "the switch is off");

  let mut home = Home::new(true, &logins);
  home.set_row("okta", "needs_user");
  home.set_row("vault", "needs_user");
  assert_eq!(home.round(1).await, 0, "no session waits");

  home.watch(&[WAIT, ("vault", "s-2", "Session Two", "Unblocks the deploy")]);
  home.stubs.lock().expect("stubs lock").fail_on = Some("|Okta>".to_string());
  let sent = home.round_probing(1, (0, "")).await;
  assert_eq!(sent.len(), 1);
  assert!(sent[0].contains("|Vault>"), "{sent:?}");
  home.stubs.lock().expect("stubs lock").fail_on = None;
  let sent = home.round_probing(1, (0, "")).await;
  assert_eq!(sent.len(), 2);
  assert!(sent[1].contains("|Okta>"), "{sent:?}");
}

#[tokio::test]
async fn control_characters_and_long_text_give_a_short_well_formed_message() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  let label = format!("Vault <prod> & | co\nstep two: {}", "x".repeat(500));
  let mut home = Home::new(true, &[login("okta", &label, None)]);
  home.set_row("okta", "needs_user");
  let message = format!("<!channel> a|b &\n{}", "y".repeat(2000));
  home.watch(&[("okta", "s-1", "<A|B>", &message)]);

  let sent = home.round_probing(1, (0, "")).await;
  let lines: Vec<&str> = sent[0].lines().collect();
  assert_eq!(lines.len(), 3, "{sent:?}");
  assert!(lines[0].contains("|&lt;A¦B&gt;> is waiting"), "{}", lines[0]);
  assert!(lines[1].starts_with("&lt;!channel&gt; a|b &amp; y"), "{}", lines[1]);
  assert!(lines[2].contains("|Vault &lt;prod&gt; &amp; ¦ co step two: x"), "{}", lines[2]);
  assert!(lines[2].ends_with("...>"), "{}", lines[2]);
  assert!(sent[0].chars().count() < 700, "{}", sent[0].chars().count());
}

#[tokio::test]
async fn a_login_due_for_renewal_brings_one_message_that_names_its_end() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  let mut home = Home::new(true, &[login_lived("okta", "Okta", 7 * 86400, None, false)]);
  // The end sits half an hour past two days from the first round's clock.
  let ends = home.now + Duration::days(2) + Duration::minutes(30);
  home.approve("okta", &isoformat(ends - Duration::seconds(7 * 86400)));
  home.watch(&[WAIT]);

  let sent = home.round_probing(1, (0, "")).await;
  assert_eq!(sent.len(), 1, "{sent:?}");
  assert!(sent[0].contains("still works"), "{sent:?}");
  assert!(sent[0].contains("Ends "), "{sent:?}");
  assert!(sent[0].contains("in 48 h."), "{sent:?}");
  assert!(sent[0].contains("#login:okta"), "{sent:?}");
  assert!(!sent[0].contains("waiting for your login"), "{sent:?}");

  // Still due on later rounds: no second message.
  assert_eq!(home.round(120).await, 1);
  assert!(home.ask_waited_at("okta").is_some());

  // The end passes unrenewed under the cached ok: the ask stays and sends nothing new.
  home.round_probing(53 * 60, (0, "")).await;
  assert_eq!(home.stubs.lock().expect("stubs lock").sent.len(), 1);
  assert!(home.ask_waited_at("okta").is_some());

  // A renewal moves the end a week out: the ask ends.
  home.approve("okta", &isoformat(home.now));
  home.round(1).await;
  assert_eq!(home.ask_waited_at("okta"), None);
  home.watch(&[WAIT]);
  assert_eq!(home.round(1).await, 1, "a renewed login asks nothing");
}

#[tokio::test]
async fn an_on_demand_login_and_a_check_mode_one_due_for_renewal_bring_no_message() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  // An on-demand login that reads ok never asks, even inside the renew limit and watched.
  let mut home = Home::new(true, &[login_lived("vault", "Vault", 7 * 86400, None, true)]);
  let ends = home.now + Duration::days(2);
  home.approve("vault", &isoformat(ends - Duration::seconds(7 * 86400)));
  home.watch(&[("vault", "s-1", "Session One", "Unblocks the sync")]);
  assert_eq!(home.round(1).await, 0, "an on-demand ok login asks nothing");

  // A Tailscale check-mode login inside the limit is held: Tailscale gives a new link only after the approval ends.
  let mut home = Home::new(true, &[login_lived("okta", "Okta", 7 * 86400, Some("login-a"), false)]);
  std::fs::write(home.dir.path().join("ssh_config"), HOST_SSH_CONFIG).expect("ssh config writes");
  let config_path = home.dir.path().join("config.yaml");
  let config = std::fs::read_to_string(&config_path).expect("config reads");
  std::fs::write(&config_path, format!("{config}  tailscale_check_hosts:\n    - login-a\n"))
    .expect("config writes");
  home.seed_ok_host("login-a", "login-a.example.internal");
  let ends = home.now + Duration::days(2);
  home.approve("okta", &isoformat(ends - Duration::seconds(7 * 86400)));
  home.watch(&[WAIT]);

  let sent = home.round_probing(1, (0, "")).await;
  assert!(sent.is_empty(), "{sent:?}");
  // The catalog names the held verdict the page's `renewable_after` shares.
  let features = home.features();
  let cfg = features.config.get().expect("the config reads");
  let state = host_auth::read_state(&home.state_path()).expect("the state reads");
  let row = rows::catalog(
    &state,
    host_auth::readable_ssh_hosts(&home.dir.path().join("ssh_config")).as_ref(),
    &browser_logins(&cfg).expect("the logins parse"),
    &tailscale_check_hosts(&cfg),
    home.now,
  )
  .expect("the catalog builds")
  .remove(0);
  assert_eq!(row.renewal, Some(LoginRenewal::Held), "{row:?}");
}

#[tokio::test]
async fn a_host_bound_login_inside_the_limit_brings_no_message() {
  let _lock = crate::test_support::round_slot_lock().lock().await;
  // An ssh login router is in no check-mode list. Its host accepts connections, so a Start would renew nothing.
  let mut home = Home::new(true, &[login_lived("okta", "Okta", 7 * 86400, Some("login-a"), false)]);
  std::fs::write(home.dir.path().join("ssh_config"), HOST_SSH_CONFIG).expect("ssh config writes");
  home.seed_ok_host("login-a", "login-a.example.internal");
  let ends = home.now + Duration::days(2);
  home.approve("okta", &isoformat(ends - Duration::seconds(7 * 86400)));
  home.watch(&[WAIT]);

  assert!(home.round_probing(1, (0, "")).await.is_empty());
  assert_eq!(home.ask_waited_at("okta"), None);
}
