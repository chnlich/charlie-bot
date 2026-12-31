//! The checks and the poller's probes of a Tailscale check-mode host borrow its ssh master and never open a connection.
//!
//! The host's check mode answers each new connection with a wait for a person, so a probe of such a host runs only while
//! a master that is already open answers it. A check that finds no open master runs nothing and writes nothing, so the
//! row keeps its last result. The poller's round does the same for a listed host: with no open master it keeps the
//! host's last state and records `SKIP_REASON`. The readback's own rule (`R1h`) refuses any ssh call to the host that
//! could open a connection of its own. A `login` watch registration (`registration`) borrows the master the same way, and
//! is the one that probes a listed host over a new connection when no master answers it.

use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use charliebot_core::ssh;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use crate::probe::{PROBE_TIMEOUT, run_probe};
use crate::readback_rule::{self, RuleFacts};

/// The key of a host entry that holds the reason the poller last did not probe the host.
pub const SKIP_REASON_KEY: &str = "skip_reason";

/// The reason a listed host's entry records when its round finds no open master.
pub const SKIP_REASON: &str =
  "no open ssh connection to this check-mode host, so it was not probed";

/// The limit of the master probe in seconds. A master that does not answer within it is an error of the check.
const MASTER_PROBE_LIMIT_SEC: u64 = 10;

/// `Borrow`: the rule that a round applies to the listed Tailscale check-mode hosts. `program` and `control_dir` are the
/// ssh binary and the control socket directory that the masters live under. Production uses `ssh` from `PATH` and the
/// process's control directory.
pub struct Borrow {
  hosts: Vec<String>,
  program: String,
  control_dir: PathBuf,
}

impl Borrow {
  /// The rule for `hosts`, the aliases of the listed hosts.
  pub fn new(hosts: &[String]) -> Self {
    Borrow {
      hosts: hosts.to_vec(),
      program: ssh::SSH_PROGRAM.to_string(),
      control_dir: ssh::control_dir(),
    }
  }

  /// The rule over a stand-in ssh program.
  #[cfg(test)]
  pub(crate) fn with_program(hosts: &[String], program: &str, control_dir: PathBuf) -> Self {
    Borrow { hosts: hosts.to_vec(), program: program.to_string(), control_dir }
  }

  /// `answer`: the probe answer of `alias`. A listed host answers from its open master, and `None` when no master is open,
  /// in which case nothing was probed and no connection was opened. Any other host is probed by `probe`.
  pub async fn answer<P, F>(&self, probe: &P, alias: &str) -> io::Result<Option<(i32, String)>>
  where
    P: Fn(String) -> F,
    F: Future<Output = io::Result<(i32, String)>>,
  {
    if !self.hosts.iter().any(|host| host == alias) {
      return probe(alias.to_string()).await.map(Some);
    }
    if !master_open(&self.check_argv(alias)).await? {
      return Ok(None);
    }
    run_probe(&self.reuse_argv(alias), PROBE_TIMEOUT).await.map(Some)
  }

  /// `check_argv`: `ssh -O check` on the control socket of `alias`. It asks the master and opens no connection.
  fn check_argv(&self, alias: &str) -> Vec<String> {
    let control = ssh::control_path_option(&self.control_dir);
    [self.program.as_str(), "-o", &control, "-O", "check", alias].map(str::to_string).to_vec()
  }

  /// `reuse_argv`: the probe over the open master. `ControlMaster` is off and `ProxyCommand` is `false`, so a master that
  /// closes between the check and the probe makes the probe fail instead of opening a connection (R1h).
  fn reuse_argv(&self, alias: &str) -> Vec<String> {
    let control = ssh::control_path_option(&self.control_dir);
    let words = [
      self.program.as_str(),
      "-T",
      "-o",
      ssh::BATCH_MODE_OPTION,
      "-o",
      "ControlMaster=no",
      "-o",
      &control,
      "-o",
      "ProxyCommand=false",
      "-n",
      alias,
      "true",
    ];
    words.map(str::to_string).to_vec()
  }
}

/// `record_skip`: write the reason a listed host was not probed into its entry. The status, the detail and the timestamps
/// stay as the last probe left them.
pub fn record_skip(entry: &mut Map<String, Value>) {
  entry.insert(SKIP_REASON_KEY.to_string(), json!(SKIP_REASON));
}

/// `clear_skip`: remove a skip reason once a probe answers the host.
pub fn clear_skip(entry: &mut Map<String, Value>) {
  entry.remove(SKIP_REASON_KEY);
}

/// `master_closed`: whether `argv` is an ssh call to a Tailscale check-mode host whose master is not open. The probe is
/// `ssh -O check` with the call's own options: it asks the master's socket, and opens no connection to the host.
pub async fn master_closed(argv: &[String], facts: &RuleFacts) -> io::Result<bool> {
  let Some(probe) = master_probe_argv(argv, facts) else {
    return Ok(false);
  };
  Ok(!master_open(&probe).await?)
}

/// `master_open`: whether the `ssh -O check` in `probe` finds an open master. It is killed after the master probe's limit,
/// and a probe that does not answer in time is an error.
async fn master_open(probe: &[String]) -> io::Result<bool> {
  let mut command = Command::new(&probe[0]);
  command
    .args(&probe[1..])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
  let status = tokio::time::timeout(Duration::from_secs(MASTER_PROBE_LIMIT_SEC), command.status())
    .await
    .map_err(|_| io::Error::new(ErrorKind::TimedOut, "the ssh master probe did not answer"))??;
  Ok(status.success())
}

/// The master probe's argv for `argv`, when `argv` is an ssh call to a Tailscale check-mode host: the call's program and
/// options, then `-O check` and the destination.
fn master_probe_argv(argv: &[String], facts: &RuleFacts) -> Option<Vec<String>> {
  let (name, args) = readback_rule::program_and_args(argv);
  if name != ssh::SSH_PROGRAM {
    return None;
  }
  let index = readback_rule::ssh_destination_index(args);
  let destination = args.get(index)?;
  if !facts.tailscale_hosts.iter().any(|host| host == readback_rule::strip_user(destination)) {
    return None;
  }
  // `argv[0]` is the program, so the destination sits at `index + 1` of `argv`.
  let mut probe = argv[..=index].to_vec();
  probe.extend(["-O".to_string(), "check".to_string(), destination.clone()]);
  Some(probe)
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::path::{Path, PathBuf};
  use std::sync::Mutex;
  use std::sync::atomic::{AtomicBool, Ordering};

  use charliebot_shell_harness::write_executable;
  use tempfile::TempDir;
  use time::OffsetDateTime;

  use super::*;
  use crate::host_auth::{self, empty_state, load_state, save_state};
  use crate::probe::ProbeStatus;
  use crate::timestamps::{self, isoformat};

  fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
  }

  fn facts(hosts: &[&str]) -> RuleFacts {
    RuleFacts {
      profile_home: PathBuf::from("/home/user/.charliebot"),
      logins: Vec::new(),
      tailscale_hosts: hosts.iter().map(|host| host.to_string()).collect(),
    }
  }

  #[test]
  fn the_probe_names_the_master_of_a_listed_host_and_nothing_else() {
    let call = argv(&[
      "ssh",
      "-T",
      "-o",
      "BatchMode=yes",
      "-o",
      "ControlMaster=no",
      "-o",
      "ControlPath=/s/%C",
      "-o",
      "ProxyCommand=false",
      "-n",
      "host3",
      "databricks",
      "current-user",
    ]);
    assert_eq!(
      master_probe_argv(&call, &facts(&["host3"])),
      Some(argv(&[
        "ssh",
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=/s/%C",
        "-o",
        "ProxyCommand=false",
        "-n",
        "-O",
        "check",
        "host3",
      ]))
    );
  }

  #[test]
  fn a_call_to_an_unlisted_host_or_a_program_other_than_ssh_has_no_probe() {
    assert_eq!(master_probe_argv(&argv(&["ssh", "-n", "host1", "true"]), &facts(&["host3"])), None);
    assert_eq!(
      master_probe_argv(&argv(&["aws", "sts", "get-caller-identity"]), &facts(&["host3"])),
      None
    );
    assert_eq!(
      master_probe_argv(&argv(&["ssh", "-n", "user@host3", "true"]), &facts(&["host3"]))
        .map(|p| p.len()),
      Some(5)
    );
  }

  #[test]
  fn the_reuse_probe_names_the_control_socket_and_refuses_a_new_connection() {
    let borrow = Borrow::new(&["host3".to_string()]);
    let reuse = borrow.reuse_argv("host3");
    assert!(reuse.contains(&"ControlMaster=no".to_string()), "{reuse:?}");
    assert!(reuse.contains(&"ProxyCommand=false".to_string()), "{reuse:?}");
    assert!(
      reuse.iter().any(|word| word.starts_with("ControlPath=") && word.ends_with("/%C")),
      "{reuse:?}"
    );
    assert_eq!(
      &reuse[reuse.len() - 2..],
      &["host3".to_string(), "true".to_string()],
      "the probe runs `true` there"
    );
    let check = borrow.check_argv("host3");
    assert_eq!(check.last().map(String::as_str), Some("host3"));
    assert!(check.contains(&"-O".to_string()) && check.contains(&"check".to_string()), "{check:?}");
  }

  #[test]
  fn a_skip_records_its_reason_and_a_probe_clears_it() {
    let mut entry = Map::new();
    record_skip(&mut entry);
    assert_eq!(entry[SKIP_REASON_KEY], json!(SKIP_REASON));
    clear_skip(&mut entry);
    assert!(!entry.contains_key(SKIP_REASON_KEY));
  }

  /// The stand-in ssh. Its `-O check` exits `check_exit`, and every other call exits 0. Each call is logged under the
  /// stand-in's directory, so a test reads which calls ran.
  fn stand_in(dir: &Path, check_exit: i32) -> PathBuf {
    let path = dir.join("ssh");
    let body = format!(
      "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls.log\"\ncase \"$*\" in *\"-O check\"*) exit {check_exit} ;; esac\nexit 0\n"
    );
    write_executable(&path, &body);
    path
  }

  fn borrow_over(dir: &Path, check_exit: i32, hosts: &[&str]) -> Borrow {
    let hosts: Vec<String> = hosts.iter().map(|host| host.to_string()).collect();
    Borrow {
      hosts,
      program: stand_in(dir, check_exit).display().to_string(),
      control_dir: dir.join("controlmasters"),
    }
  }

  fn calls(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("calls.log"))
      .unwrap_or_default()
      .lines()
      .map(str::to_string)
      .collect()
  }

  #[tokio::test]
  async fn an_unlisted_host_is_probed_by_the_round_probe() {
    let dir = TempDir::new().expect("temporary directory");
    let borrow = borrow_over(dir.path(), 255, &["host3"]);
    let probe = |alias: String| async move {
      assert_eq!(alias, "host1");
      Ok::<_, io::Error>((0, "probed".to_string()))
    };
    assert_eq!(
      borrow.answer(&probe, "host1").await.expect("the answer"),
      Some((0, "probed".to_string()))
    );
    assert!(calls(dir.path()).is_empty(), "an unlisted host runs no master probe");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_listed_host_with_no_open_master_runs_only_the_check_and_answers_none() {
    let dir = TempDir::new().expect("temporary directory");
    let borrow = borrow_over(dir.path(), 255, &["host3"]);
    let probed = AtomicBool::new(false);
    let probe = |_alias: String| {
      probed.store(true, Ordering::SeqCst);
      async { Ok::<_, io::Error>((0, String::new())) }
    };

    assert_eq!(borrow.answer(&probe, "host3").await.expect("the answer"), None);

    assert!(!probed.load(Ordering::SeqCst), "a listed host is never probed by the round probe");
    let log = calls(dir.path());
    assert_eq!(log.len(), 1, "only the master check ran: {log:?}");
    assert!(log[0].contains("-O check"), "{log:?}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_listed_host_with_an_open_master_answers_over_it() {
    let dir = TempDir::new().expect("temporary directory");
    let borrow = borrow_over(dir.path(), 0, &["host3"]);
    let probe = |_alias: String| async { Ok::<_, io::Error>((1, "must not run".to_string())) };

    assert_eq!(borrow.answer(&probe, "host3").await.expect("the answer"), Some((0, String::new())));

    let log = calls(dir.path());
    assert_eq!(log.len(), 2, "the check, then the probe over the master: {log:?}");
    assert!(
      log[1].contains("ControlMaster=no") && log[1].contains("ProxyCommand=false"),
      "{log:?}"
    );
  }

  /// A state file with `login-a`, a listed host that last needed approval an hour ago, and `gpu-box-1`, an unlisted host
  /// that has never been probed. The ssh config names both.
  fn round_fixture(dir: &Path) -> (PathBuf, PathBuf, String) {
    let config = dir.join("ssh_config");
    let hosts = "Host login-a\n  HostName login-a.example.internal\nHost gpu-box-1\n  HostName gpu-box-1.example.internal\n";
    fs::write(&config, hosts).expect("the config writes");
    let state_path = dir.join("host_auth.json");
    let an_hour_ago = isoformat(timestamps::utc_now() - time::Duration::hours(1));
    let mut state = empty_state();
    state.insert(
      "hosts".to_string(),
      json!([{
        "alias": "login-a",
        "hostname": "login-a.example.internal",
        "status": ProbeStatus::NeedsInteractiveAuth.as_str(),
        "detail": "To authenticate, visit: https://login.example.net/a",
        "last_probe_at": an_hour_ago,
        "last_change_at": an_hour_ago,
        "last_ok_at": null,
      }]),
    );
    state.insert("probed_at".to_string(), json!(an_hour_ago));
    save_state(&state, &state_path).expect("the state writes");
    (state_path, config, an_hour_ago)
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_poll_round_with_a_listed_host_and_no_open_master_keeps_its_state_and_records_why() {
    let dir = TempDir::new().expect("temporary directory");
    let (state_path, config, an_hour_ago) = round_fixture(dir.path());
    let borrow = borrow_over(dir.path(), 255, &["login-a"]);
    let probed = Mutex::new(Vec::new());
    let probe = |alias: String| {
      probed.lock().expect("the probe log").push(alias.clone());
      async move { Ok::<_, io::Error>((0, String::new())) }
    };

    host_auth::run_round_with_now(
      false,
      &state_path,
      &config,
      &[],
      &borrow,
      OffsetDateTime::now_utc(),
      probe,
    )
    .await
    .expect("the round runs");

    assert_eq!(
      *probed.lock().expect("the probe log"),
      ["gpu-box-1"],
      "only the unlisted host is probed"
    );
    let log = calls(dir.path());
    assert_eq!(log.len(), 1, "the listed host ran the master check alone: {log:?}");
    let saved = load_state(&state_path);
    let entry = &host_auth::host_entries(&saved).expect("the entries read")[0];
    assert_eq!(entry["status"], json!(ProbeStatus::NeedsInteractiveAuth.as_str()), "{entry:?}");
    assert_eq!(
      entry["detail"],
      json!("To authenticate, visit: https://login.example.net/a"),
      "{entry:?}"
    );
    assert_eq!(entry["last_probe_at"], json!(an_hour_ago), "the last probe time is kept");
    assert_eq!(entry[SKIP_REASON_KEY], json!(SKIP_REASON), "{entry:?}");
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_poll_round_that_only_skips_listed_hosts_keeps_the_header_probe_time() {
    let dir = TempDir::new().expect("temporary directory");
    let (state_path, config, an_hour_ago) = round_fixture(dir.path());
    // Only the listed host is in the ssh config, so it is the round's only due host.
    fs::write(&config, "Host login-a\n  HostName login-a.example.internal\n")
      .expect("the config writes");
    let borrow = borrow_over(dir.path(), 255, &["login-a"]);
    let probe = |_alias: String| async { Ok::<_, io::Error>((0, String::new())) };

    host_auth::run_round_with_now(
      false,
      &state_path,
      &config,
      &[],
      &borrow,
      OffsetDateTime::now_utc(),
      probe,
    )
    .await
    .expect("the round runs");

    assert_eq!(calls(dir.path()).len(), 1, "the listed host ran the master check alone");
    let saved = load_state(&state_path);
    assert_eq!(
      saved["probed_at"],
      json!(an_hour_ago),
      "no probe ran, so the header keeps its last probe time"
    );
  }

  #[tokio::test]
  #[ignore = "integration"]
  async fn a_poll_round_with_a_listed_host_and_an_open_master_reuses_it_and_records_the_result() {
    let dir = TempDir::new().expect("temporary directory");
    let (state_path, config, an_hour_ago) = round_fixture(dir.path());
    let borrow = borrow_over(dir.path(), 0, &["login-a"]);
    let probe = |_alias: String| async { Ok::<_, io::Error>((0, String::new())) };

    host_auth::run_round_with_now(
      false,
      &state_path,
      &config,
      &[],
      &borrow,
      OffsetDateTime::now_utc(),
      probe,
    )
    .await
    .expect("the round runs");

    let saved = load_state(&state_path);
    let entry = &host_auth::host_entries(&saved).expect("the entries read")[0];
    assert_eq!(entry["status"], json!(ProbeStatus::Ok.as_str()), "{entry:?}");
    assert!(
      entry.get(SKIP_REASON_KEY).is_none(),
      "a probe that answers clears the skip reason: {entry:?}"
    );
    assert_ne!(
      saved["probed_at"],
      json!(an_hour_ago),
      "a probe that ran moves the header's last probe time"
    );
    let log = calls(dir.path());
    assert!(
      log.iter().any(|line| line.contains("ControlMaster=no")),
      "the probe ran over the master: {log:?}"
    );
  }
}
