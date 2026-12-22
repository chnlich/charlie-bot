use std::path::PathBuf;

use tempfile::TempDir;

use charliebot_agents::slot_reservation::ReservationTable;
use charliebot_services::account_usage::ALL_MODELS;

use super::*;
use crate::drivers::claude_code::account_provider::account_bucket;
use crate::drivers::claude_code::claude_accounts::ShortTokenLogin;
use crate::drivers::claude_code::claude_pool;
use crate::drivers::claude_code::cli_lock::{
  CLI_LOCK_DIR, CLI_LOCK_OWNER, LOCK_HELD, owner_record, process_start_of,
};
use crate::drivers::claude_code::test_support::load_config;

/// Seconds of access-token life under the round minimum, and over it.
const UNDER_FLOOR: i64 = 600;
const ABOVE_FLOOR: i64 = 20_000;

fn expires_ms(now: UtcDateTime, seconds: i64) -> i64 {
  now.into_inner().unix_timestamp() * 1000 + seconds * 1000
}

fn credentials_json(access: &str, refresh: &str, expires_at_ms: i64) -> String {
  json!({"claudeAiOauth": {
    "accessToken": access,
    "refreshToken": refresh,
    "expiresAt": expires_at_ms,
    "scopes": ["user:inference"],
  }})
  .to_string()
}

/// The shell script a publishing stub runs after it records itself: it writes a renewed token eight hours out.
fn publishing(now: UtcDateTime) -> String {
  format!(
    "printf '%s' '{}' > \"$CLAUDE_CONFIG_DIR/.credentials.json.stub\"\n\
     chmod 600 \"$CLAUDE_CONFIG_DIR/.credentials.json.stub\"\n\
     mv \"$CLAUDE_CONFIG_DIR/.credentials.json.stub\" \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n\
     exit 0\n",
    credentials_json("tok-new", "ref-new", expires_ms(now, 28_800))
  )
}

/// One login `ext-test` under `accounts.claude`, whose credentials expire `expires_in` seconds after `now`, and a stub
/// `claude`. The stub records its arguments, its config directory and whether the CLI lock is held, and copies the
/// credentials it sees to `seen.json`. Then it runs `answer`.
struct Fixture {
  _root: TempDir,
  login: PathBuf,
  credentials: PathBuf,
  program: PathBuf,
  runs: PathBuf,
  seen: PathBuf,
  cfg: CharlieBotConfig,
}

impl Fixture {
  fn new(expires_in: i64, now: UtcDateTime, answer: &str) -> Self {
    let root = TempDir::new().unwrap();
    let login = root.path().join("ext-test");
    fs::create_dir(&login).unwrap();
    let credentials = login.join(CLAUDE_CREDENTIALS_FILE_NAME);
    fs::write(&credentials, credentials_json("tok-old", "ref-old", expires_ms(now, expires_in)))
      .unwrap();

    let program = root.path().join("stub-claude");
    let runs = root.path().join("runs");
    let seen = root.path().join("seen.json");
    let script = format!(
      "#!/bin/sh\n\
       echo \"$* $CLAUDE_CONFIG_DIR\" >> '{runs}'\n\
       if [ -d \"$CLAUDE_CONFIG_DIR/.oauth_refresh.lock\" ]; then echo locked >> '{runs}'; fi\n\
       cp \"$CLAUDE_CONFIG_DIR/.credentials.json\" '{seen}'\n\
       {answer}",
      runs = runs.display(),
      seen = seen.display(),
    );
    charliebot_shell_harness::write_executable(&program, script);

    let worktree = root.path().join("worktree");
    fs::create_dir(&worktree).unwrap();
    let cfg = load_config(&root.path().join("home"), &[("ext-test", login.as_path())], &worktree);
    Self { _root: root, login, credentials, program, runs, seen, cfg }
  }

  fn renew(&self, now: UtcDateTime) -> Vec<(String, Renewal)> {
    self.renew_leaving_out(now, &BTreeSet::new())
  }

  fn renew_leaving_out(
    &self,
    now: UtcDateTime,
    in_use: &BTreeSet<String>,
  ) -> Vec<(String, Renewal)> {
    let renewal = CliRenewal::with_program(self.program.clone().into_os_string());
    renew_short_logins(&self.cfg, now, &renewal, in_use).unwrap()
  }

  fn short_logins(&self, now: UtcDateTime) -> Vec<ShortTokenLogin> {
    claude_accounts::short_token_logins(&self.cfg, Some(now)).unwrap()
  }

  fn seen_expires_at(&self) -> i64 {
    let seen: Value = serde_json::from_slice(&fs::read(&self.seen).unwrap()).unwrap();
    seen["claudeAiOauth"]["expiresAt"].as_i64().unwrap()
  }

  /// Adds the login `ext-free` under the same root, whose credentials expire `expires_in` seconds
  /// after `now`.
  fn with_second_login(mut self, expires_in: i64, now: UtcDateTime) -> Self {
    let free = self.login.parent().unwrap().join("ext-free");
    fs::create_dir(&free).unwrap();
    fs::write(
      free.join(CLAUDE_CREDENTIALS_FILE_NAME),
      credentials_json("tok-free", "ref-free", expires_ms(now, expires_in)),
    )
    .unwrap();
    let worktree = self._root.path().join("worktree");
    let home = self._root.path().join("home");
    self.cfg = load_config(
      &home,
      &[("ext-test", self.login.as_path()), ("ext-free", free.as_path())],
      &worktree,
    );
    self
  }

  /// Records `end_ms`, Unix milliseconds, as the login's refresh-token expiry in the credentials file.
  fn with_login_end(self, end_ms: i64) -> Self {
    let mut data: Value = serde_json::from_slice(&fs::read(&self.credentials).unwrap()).unwrap();
    data["claudeAiOauth"]["refreshTokenExpiresAt"] = json!(end_ms);
    fs::write(&self.credentials, data.to_string()).unwrap();
    self
  }
}

fn refused_cause(outcome: &Renewal) -> &str {
  match outcome {
    Renewal::Refused(cause) => cause,
    Renewal::Renewed(_) => panic!("the renewal was published"),
  }
}

#[test]
fn a_login_under_the_floor_is_renewed_by_the_cli_and_no_longer_short() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));

  let outcomes = fixture.renew(now);

  assert_eq!(outcomes.len(), 1);
  assert_eq!(outcomes[0].0, "ext-test");
  assert!(matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"));
  assert!(fixture.short_logins(now).is_empty(), "the renewed login is above the floor");
  let file: Value = serde_json::from_slice(&fs::read(&fixture.credentials).unwrap()).unwrap();
  assert_eq!(file["claudeAiOauth"]["accessToken"], "tok-new");
  assert_eq!(file["claudeAiOauth"]["refreshToken"], "ref-new");
  // The request ran once, for this login's directory, and it found the token marked expired with no lock held.
  assert_eq!(
    fs::read_to_string(&fixture.runs).unwrap(),
    format!("{} {}\n", CLI_ARGS.join(" "), fixture.login.display())
  );
  assert!(
    fixture.seen_expires_at() < expires_ms(now, 0),
    "the token was marked expired before the request"
  );
  assert!(!fixture.login.join(CLI_LOCK_DIR).exists(), "the renewal releases the CLI lock");
}

#[test]
fn a_failed_renewal_skips_the_login_and_names_its_cause() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(
    UNDER_FLOOR,
    now,
    "echo 'Failed to authenticate: OAuth session expired'\nexit 1\n",
  );
  let before = fs::read(&fixture.credentials).unwrap();

  let outcomes = fixture.renew(now);

  assert_eq!(outcomes[0].0, "ext-test");
  assert_eq!(
    refused_cause(&outcomes[0].1),
    "Failed to authenticate: OAuth session expired; the credentials were restored"
  );
  assert_eq!(
    fs::read(&fixture.credentials).unwrap(),
    before,
    "the file returns to the bytes it held"
  );
  assert!(!fixture.login.join(CLI_LOCK_DIR).exists(), "the renewal releases the CLI lock");
  let short = fixture.short_logins(now);
  assert_eq!(short.len(), 1);
  assert_eq!(short[0].reason, LESS_THAN_ROUND_MINIMUM);
}

#[test]
fn a_cli_that_cannot_start_is_a_failed_renewal_that_restores_the_file() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, "exit 0\n");
  fs::remove_file(&fixture.program).unwrap();
  let before = fs::read(&fixture.credentials).unwrap();

  let outcomes = fixture.renew(now);

  let cause = refused_cause(&outcomes[0].1);
  assert!(cause.starts_with("starting "), "{cause}");
  assert_eq!(fs::read(&fixture.credentials).unwrap(), before);
}

#[test]
fn a_login_above_the_floor_starts_no_renewal() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(ABOVE_FLOOR, now, &publishing(now));
  let before = fs::read(&fixture.credentials).unwrap();

  assert!(fixture.renew(now).is_empty());

  assert!(!fixture.runs.exists(), "the CLI never runs for a login above the floor");
  assert_eq!(fs::read(&fixture.credentials).unwrap(), before);
}

#[test]
fn a_login_past_its_stated_end_gets_no_cli_request_and_stays_short() {
  let now = UtcDateTime::now();
  let fixture =
    Fixture::new(UNDER_FLOOR, now, &publishing(now)).with_login_end(expires_ms(now, -3600));
  let before = fs::read(&fixture.credentials).unwrap();

  let outcomes = fixture.renew(now);

  refused_cause(&outcomes[0].1);
  assert!(!fixture.runs.exists(), "the CLI does not run for a login whose period has ended");
  assert_eq!(fs::read(&fixture.credentials).unwrap(), before, "the file is not written");
  assert_eq!(fixture.short_logins(now).len(), 1, "the login stays short");
}

#[ignore = "integration"]
#[test]
fn a_login_whose_stated_end_is_ahead_is_renewed_by_the_cli() {
  let now = UtcDateTime::now();
  let fixture =
    Fixture::new(UNDER_FLOOR, now, &publishing(now)).with_login_end(expires_ms(now, 30 * 86_400));

  let outcomes = fixture.renew(now);

  assert!(matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"));
  assert!(fixture.runs.exists(), "the CLI runs for a login whose period still runs");
}

#[test]
fn a_login_whose_file_states_no_end_is_renewed_by_the_cli() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));

  let outcomes = fixture.renew(now);

  assert!(matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"));
  assert!(fixture.runs.exists(), "the CLI runs when the file states no end");
}

/// An owner record for a process that has exited: it was started, its pid and start time recorded, then killed and reaped.
fn dead_owner_record() -> String {
  let mut child = Command::new("sleep").arg("30").spawn().unwrap();
  let pid = child.id();
  let start = process_start_of(pid).unwrap();
  child.kill().unwrap();
  child.wait().unwrap();
  owner_record(pid, &start).unwrap()
}

#[test]
fn a_renewal_reclaims_the_lock_a_dead_owner_left_and_succeeds() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));
  let lock = fixture.login.join(CLI_LOCK_DIR);
  let owner = fixture.login.join(CLI_LOCK_OWNER);
  fs::create_dir(&lock).unwrap();
  fs::write(&owner, dead_owner_record()).unwrap();

  let outcomes = fixture.renew(now);

  match &outcomes[0].1 {
    Renewal::Renewed(access) => assert_eq!(access, "tok-new"),
    Renewal::Refused(cause) => {
      panic!("the renewal was refused after the dead owner's lock: {cause}")
    }
  }
  assert!(!lock.exists(), "the renewal released the reclaimed lock");
  assert!(!owner.exists(), "the renewal removed the dead owner's record");
}

#[test]
fn a_lock_with_a_live_owner_stays_in_place_and_the_renewal_reports_it() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));
  let lock = fixture.login.join(CLI_LOCK_DIR);
  let owner = fixture.login.join(CLI_LOCK_OWNER);
  let pid = std::process::id();
  let record = owner_record(pid, &process_start_of(pid).unwrap()).unwrap();
  fs::create_dir(&lock).unwrap();
  fs::write(&owner, &record).unwrap();
  let before = fs::read(&fixture.credentials).unwrap();

  let outcomes = fixture.renew(now);

  assert_eq!(refused_cause(&outcomes[0].1), LOCK_HELD);
  assert!(!fixture.runs.exists(), "the CLI does not run while a live owner holds its lock");
  assert!(lock.is_dir(), "the live owner's lock stays in place");
  assert_eq!(fs::read_to_string(&owner).unwrap(), record, "the live owner's record is untouched");
  assert_eq!(fs::read(&fixture.credentials).unwrap(), before);
}

#[test]
fn a_held_cli_lock_refuses_the_renewal_without_running_the_cli() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));
  fs::create_dir(fixture.login.join(CLI_LOCK_DIR)).unwrap();

  let outcomes = fixture.renew(now);

  assert_eq!(refused_cause(&outcomes[0].1), LOCK_HELD);
  assert!(!fixture.runs.exists(), "the CLI does not run while another process holds its lock");
  assert!(fixture.login.join(CLI_LOCK_DIR).is_dir(), "the other process's lock stays in place");
}

#[ignore = "integration"]
#[test]
fn a_failed_renewal_that_prints_nothing_names_the_exit_status() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, "exit 1\n");

  let outcomes = fixture.renew(now);

  let cause = refused_cause(&outcomes[0].1);
  assert!(cause.starts_with("the claude request ended with"), "{cause}");
  assert!(cause.ends_with("; the credentials were restored"), "{cause}");
}

#[test]
fn a_login_a_live_keyed_round_uses_is_left_out_and_the_other_short_login_is_renewed() {
  let now = UtcDateTime::now();
  let fixture =
    Fixture::new(UNDER_FLOOR, now, &publishing(now)).with_second_login(UNDER_FLOOR, now);
  let held_before = fs::read(&fixture.credentials).unwrap();
  let reservations = ReservationTable::new(true);
  let _round = reservations.reserve_promoting(
    &account_bucket("ext-test", ALL_MODELS),
    "round",
    true,
    None,
    now,
  );

  let outcomes =
    fixture.renew_leaving_out(now, &claude_pool::keyed_logins_in_use(&reservations).unwrap());

  assert_eq!(outcomes.len(), 1, "only the login no round uses is renewed");
  assert_eq!(outcomes[0].0, "ext-free");
  assert!(matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"));
  assert_eq!(
    fs::read(&fixture.credentials).unwrap(),
    held_before,
    "the held login's credentials are untouched"
  );
  let runs = fs::read_to_string(&fixture.runs).unwrap();
  assert_eq!(runs.lines().count(), 1, "the CLI runs once, for the login no round uses");
  assert!(
    !runs.contains(&format!("{}\n", fixture.login.display())),
    "the CLI never runs for the held login"
  );
}

#[test]
fn a_keyed_round_that_ended_does_not_hold_its_login_back() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));
  let reservations = ReservationTable::new(true);
  let round = reservations.reserve_promoting(
    &account_bucket("ext-test", ALL_MODELS),
    "round",
    true,
    None,
    now,
  );
  let while_live = claude_pool::keyed_logins_in_use(&reservations).unwrap();
  assert_eq!(while_live, BTreeSet::from(["ext-test".to_string()]));
  assert!(fixture.renew_leaving_out(now, &while_live).is_empty(), "the live round holds the login");
  drop(round);

  let outcomes =
    fixture.renew_leaving_out(now, &claude_pool::keyed_logins_in_use(&reservations).unwrap());

  assert!(
    matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"),
    "the ended round's login is renewed"
  );
}

#[test]
fn a_local_run_on_a_login_does_not_hold_it_back() {
  let now = UtcDateTime::now();
  let fixture = Fixture::new(UNDER_FLOOR, now, &publishing(now));
  let reservations = ReservationTable::new(true);
  let _local = reservations.reserve_promoting(
    &account_bucket("ext-test", ALL_MODELS),
    "local-run",
    false,
    None,
    now,
  );

  let outcomes =
    fixture.renew_leaving_out(now, &claude_pool::keyed_logins_in_use(&reservations).unwrap());

  assert!(
    matches!(&outcomes[0].1, Renewal::Renewed(access) if access == "tok-new"),
    "a local run's login is renewed"
  );
}
