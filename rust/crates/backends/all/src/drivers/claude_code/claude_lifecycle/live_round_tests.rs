// A keyed placement leaves out the short logins that live keyed rounds use, and its refusal names
// them. While it renews, other starts are placed, except on the login being renewed.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::process::Command;
use std::time::Duration;

use super::*;
use crate::drivers::claude_code::test_support::accounts_yaml;
use charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN;

#[tokio::test]
async fn a_keyed_task_whose_short_logins_are_all_in_use_is_refused_and_names_them() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
  token_credentials(&short_a, expires_at * 1000);
  token_credentials(&short_b, expires_at * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let now = claude_accounts::now_or(None);
  let option = option_of(&fixture);
  // Both short logins are held by live keyed rounds, so the renewal runs no CLI and the placement
  // has no login.
  let _round_a = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-a"),
    "round-a",
    true,
    None,
    now,
  )
  .unwrap();
  let _round_b = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-b"),
    "round-b",
    true,
    None,
    now,
  )
  .unwrap();
  let cfg = Arc::clone(&fixture.cfg);

  let refusal = match bound(&fixture).place(&keyed_task_context(cfg)).await {
    Err(refusal) => refusal,
    Ok(_) => panic!("the task started on a login that a live keyed round uses"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert!(
    refusal.message.contains("no login of the pool has"),
    "the refusal does not state the token-life condition: {}",
    refusal.message
  );
  assert!(
    refusal.message.contains("a live keyed round uses them: short-a, short-b"),
    "the refusal does not name the logins that live rounds use: {}",
    refusal.message
  );
}

#[tokio::test]
async fn a_second_keyed_placement_waits_for_the_first_and_leaves_out_the_login_it_reserved() {
  let root = tempfile::tempdir().unwrap();
  let home = root.path().join("home");
  let short_a = root.path().join("short-a");
  let short_b = root.path().join("short-b");
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
  token_credentials(&short_a, expires_at * 1000);
  token_credentials(&short_b, expires_at * 1000);
  let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
  let now = claude_accounts::now_or(None);
  let option = option_of(&fixture);
  let lifecycle = bound(&fixture);
  let cfg = Arc::clone(&fixture.cfg);

  // The first placement holds `keyed_placement` while it reserves short-a, so the second one waits.
  let first = fixture.state.keyed_placement.lock().await;
  let second = tokio::spawn(async move { lifecycle.place(&keyed_task_context(cfg)).await });
  tokio::time::sleep(Duration::from_millis(50)).await;
  assert!(!second.is_finished(), "the second placement ran while the first holds keyed_placement");
  let _first_round = claude_pool::reserve(
    &fixture.pool,
    &fixture.cfg,
    &claude_pool::login_slot(&option, "short-a"),
    "round-a",
    true,
    None,
    now,
  )
  .unwrap();
  drop(first);

  let refusal = match second.await.unwrap() {
    Err(refusal) => refusal,
    Ok(_) => panic!("the second placement started on a login that the first round reserved"),
  };

  assert_eq!(refusal.failure, MemberFailure::TokenShort);
  assert!(
    refusal.message.contains("a live keyed round uses them: short-a"),
    "the refusal does not name the login that the first round reserved: {}",
    refusal.message
  );
}

/// A stub `claude` whose first run lasts until the test releases it, then publishes a long-lived
/// token, or fails when `publishes` is false. Later runs end at once. `runs` gets one line per run.
struct HeldCli {
  runs: PathBuf,
  started: PathBuf,
  /// The release pipe, open for reading and writing, so a release never blocks, also when the
  /// stub has ended.
  release: File,
  renewal: Arc<CliRenewal>,
}

impl HeldCli {
  fn new(root: &Path) -> Self {
    Self::answering(root, true)
  }

  fn answering(root: &Path, publishes: bool) -> Self {
    let [runs, started, release, program] =
      ["runs", "started", "release", "stub-claude"].map(|name| root.join(name));
    assert!(
      Command::new("mkfifo").args([&started, &release]).status().unwrap().success()
    );
    let expires_at = (UtcDateTime::now().into_inner().unix_timestamp() + 28_800) * 1000;
    let script = format!(
      "#!/bin/sh\n\
       echo run >> '{runs}'\n\
       [ \"$(wc -l < '{runs}')\" -eq 1 ] || exit 0\n\
       : > '{started}'\n\
       read -r _ < '{release}'\n\
       {publishes} || exit 1\n\
       printf '{{\"claudeAiOauth\":{{\"accessToken\":\"new\",\"expiresAt\":{expires_at}}}}}' \
       > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n",
      runs = runs.display(),
      started = started.display(),
      release = release.display(),
    );
    charliebot_shell_harness::write_executable(&program, script);
    let renewal = Arc::new(CliRenewal::with_program(program.into_os_string()));
    let release = OpenOptions::new().read(true).write(true).open(release).unwrap();
    Self { runs, started, release, renewal }
  }

  fn lifecycle(&self, fixture: &PoolFixture) -> ClaudeCodeLifecycle {
    let mut lifecycle = bound(fixture);
    lifecycle.renewal = Arc::clone(&self.renewal);
    lifecycle
  }

  /// Returns once the first run has started.
  async fn started(&self) {
    let started = self.started.clone();
    tokio::task::spawn_blocking(move || fs::read(started).unwrap()).await.unwrap();
  }

  fn release(&self) {
    (&self.release).write_all(b"go\n").unwrap();
  }

  fn run_count(&self) -> usize {
    fs::read_to_string(&self.runs).unwrap().lines().count()
  }
}

/// A login whose token a renewal can refresh and whose life is over.
fn renewable_short_credentials(path: &Path) {
  fs::create_dir_all(path).unwrap();
  let expires_at = UtcDateTime::now().into_inner().unix_timestamp() * 1000;
  fs::write(
    path.join(login_dirs::CREDENTIALS_FILE),
    json!({"claudeAiOauth": {"accessToken": "old", "refreshToken": "ref", "expiresAt": expires_at}})
      .to_string(),
  )
  .unwrap();
}

/// `ctx` as the run `run_id` of its own session, so its reservation and pending hold are its own.
fn as_run(mut ctx: LaunchContext, run_id: &str) -> LaunchContext {
  ctx.run_id = Some(run_id.to_string());
  ctx.session_meta.lock().unwrap().id = run_id.to_string();
  ctx
}

#[tokio::test]
async fn starts_that_renew_nothing_are_placed_while_a_keyed_placement_renews() {
  let root = tempfile::tempdir().unwrap();
  let best = root.path().join("best");
  let short = root.path().join("short");
  long_lived_credentials(&best);
  renewable_short_credentials(&short);
  write_copy(&best.join("projects/cwd/held.jsonl"), "row\n", SystemTime::now());
  let fixture = owners(&root.path().join("home"), &[("best", &best), ("short", &short)]);
  let cli = HeldCli::new(root.path());
  let lifecycle = cli.lifecycle(&fixture);
  let cfg = || Arc::clone(&fixture.cfg);
  let turn = |run_id: &str| {
    let running: RunningTurnsFn = Arc::new(Vec::new);
    as_run(context(cfg(), LaunchKind::Turn, Some("best"), Some("held"), Some(running)), run_id)
  };
  let manager = turn("manager");
  let mut resumed = turn("resumed");
  resumed.resumed = true;
  let task = as_run(context(cfg(), LaunchKind::Task, None, None, None), "task");
  let keyed = as_run(keyed_task_context(cfg()), "keyed");

  let mut renewing = lifecycle.place(&keyed);
  assert!(futures_util::poll!(&mut renewing).is_pending());
  cli.started().await;
  let _manager = lifecycle.place(&manager).await.unwrap();
  let _resumed = lifecycle.place(&resumed).await.unwrap();
  let task_launch = lifecycle.place(&task).await.unwrap();
  let watch = lifecycle.watch(&task, &task_launch).unwrap();
  let login = fixture.state.renewal_locks.of("best");
  assert!(Arc::ptr_eq(&watch.spawn_lock().unwrap(), &login));
  cli.release();
  let _keyed = renewing.await.unwrap();

  let reservations = fixture.pool.reservations();
  let bucket = account_bucket("best", ALL_MODELS);
  assert_eq!(reservations.reserved_count(&bucket, UtcDateTime::now()), 4);
}

#[tokio::test]
async fn a_second_keyed_placement_runs_no_renewal_while_the_first_renews() {
  let root = tempfile::tempdir().unwrap();
  let login = root.path().join("login");
  renewable_short_credentials(&login);
  let fixture = owners(&root.path().join("home"), &[("login", &login)]);
  let cli = HeldCli::new(root.path());
  let lifecycle = cli.lifecycle(&fixture);
  let first_ctx = as_run(keyed_task_context(Arc::clone(&fixture.cfg)), "first");
  let second_ctx = as_run(keyed_task_context(Arc::clone(&fixture.cfg)), "second");

  let mut first = lifecycle.place(&first_ctx);
  assert!(futures_util::poll!(&mut first).is_pending());
  cli.started().await;
  let mut second = lifecycle.place(&second_ctx);
  assert!(futures_util::poll!(&mut second).is_pending());
  cli.release();
  let _first = first.await.unwrap();
  let _second = second.await.unwrap();

  assert_eq!(cli.run_count(), 1);
}

#[tokio::test]
async fn a_cancelled_placement_keeps_its_turn_until_its_renewal_ends() {
  let root = tempfile::tempdir().unwrap();
  let login = root.path().join("login");
  renewable_short_credentials(&login);
  let fixture = owners(&root.path().join("home"), &[("login", &login)]);
  let cli = HeldCli::new(root.path());
  let lifecycle = cli.lifecycle(&fixture);
  let ctx = keyed_task_context(Arc::clone(&fixture.cfg));

  let mut cancelled = lifecycle.place(&ctx);
  assert!(futures_util::poll!(&mut cancelled).is_pending());
  cli.started().await;
  drop(cancelled);
  assert!(fixture.state.pool_choice.try_lock().is_ok());
  assert!(fixture.state.keyed_placement.try_lock().is_err());
  cli.release();
  let _turn = fixture.state.keyed_placement.lock().await;
}

/// Polls `start` until `users` renewals and starts hold or await the lock of `label`, and fails if
/// the start gets its placement first.
async fn waits_for_renewal(
  fixture: &PoolFixture,
  start: &mut BoxFuture<'_, Result<Launch, LaunchRefused>>,
  label: &str,
  users: usize,
) {
  while fixture.state.renewal_locks.users(label) < users {
    assert!(futures_util::poll!(&mut *start).is_pending(), "the start did not wait for {label}");
    tokio::task::yield_now().await;
  }
  assert!(futures_util::poll!(&mut *start).is_pending(), "the start did not wait for {label}");
}

async fn starts_on_the_renewing_login_wait_for_it(publishes: bool) {
  let root = tempfile::tempdir().unwrap();
  let login = root.path().join("login");
  renewable_short_credentials(&login);
  let fixture = owners(&root.path().join("home"), &[("login", &login)]);
  let cli = HeldCli::answering(root.path(), publishes);
  let lifecycle = cli.lifecycle(&fixture);
  let cfg = || Arc::clone(&fixture.cfg);
  let keyed = as_run(keyed_task_context(cfg()), "keyed");
  let task = as_run(context(cfg(), LaunchKind::Task, None, None, None), "task");
  let running: RunningTurnsFn = Arc::new(Vec::new);
  let turn =
    as_run(context(cfg(), LaunchKind::Turn, Some("login"), None, Some(running)), "manager");

  let mut renewing = lifecycle.place(&keyed);
  assert!(futures_util::poll!(&mut renewing).is_pending());
  cli.started().await;
  let mut task_start = lifecycle.place(&task);
  waits_for_renewal(&fixture, &mut task_start, "login", 2).await;
  let mut turn_start = lifecycle.place(&turn);
  waits_for_renewal(&fixture, &mut turn_start, "login", 3).await;
  cli.release();

  assert_eq!(task_start.await.unwrap().account_label.as_deref(), Some("login"));
  assert_eq!(turn_start.await.unwrap().account_label.as_deref(), Some("login"));
  assert_eq!(renewing.await.is_ok(), publishes);
}

#[tokio::test]
async fn a_start_on_the_renewing_login_waits_until_the_renewal_ends() {
  starts_on_the_renewing_login_wait_for_it(true).await;
}

#[tokio::test]
async fn a_failed_renewal_ends_the_wait_of_a_start_on_that_login() {
  starts_on_the_renewing_login_wait_for_it(false).await;
}

#[tokio::test]
async fn a_keyed_round_is_placed_by_the_reservations_taken_during_its_renewal() {
  let root = tempfile::tempdir().unwrap();
  let [first, second, short] = ["first", "second", "short"].map(|name| root.path().join(name));
  long_lived_credentials(&first);
  long_lived_credentials(&second);
  renewable_short_credentials(&short);
  let accounts: [(&str, &Path); 3] = [("first", &first), ("second", &second), ("short", &short)];
  // An option that names no login is a priority pool over the logins, under the option's id.
  let config = format!(
    "backends:\n  options:\n    - id: fable\n      label: Fable\n      type: cc-claude\n      \
     model: synthetic-claude\n      billing: subscription\n{}",
    accounts_yaml(&accounts)
  );
  let fixture = pool_fixture(&root.path().join("home"), &config).unwrap();
  // `first` has a little more room than `second`, less than the share that one run holds.
  let room = |label: &str, runs: f64| {
    let used = 0.5 + runs * RESERVED_HEADROOM_PER_RUN;
    let window = json!({"unifiedWindows": {"five_hour": {"utilization": used}}});
    claude_accounts::observe_rate_limit(&fixture.state, label, &window, None);
  };
  room("first", 0.0);
  room("second", 0.5);
  room("short", 2.0);
  let cli = HeldCli::new(root.path());
  let lifecycle = cli.lifecycle(&fixture);
  let pooled = |mut ctx: LaunchContext| {
    ctx.option.id = "fable".to_string();
    ctx
  };
  let keyed = as_run(pooled(keyed_task_context(Arc::clone(&fixture.cfg))), "keyed");
  let task = context(Arc::clone(&fixture.cfg), LaunchKind::Task, None, None, None);
  let task = as_run(pooled(task), "task");

  let mut renewing = lifecycle.place(&keyed);
  assert!(futures_util::poll!(&mut renewing).is_pending());
  cli.started().await;
  let task_launch = lifecycle.place(&task).await.unwrap();
  cli.release();
  let keyed_launch = renewing.await.unwrap();

  assert_eq!(task_launch.account_label.as_deref(), Some("first"));
  assert_eq!(keyed_launch.account_label.as_deref(), Some("second"));
}
