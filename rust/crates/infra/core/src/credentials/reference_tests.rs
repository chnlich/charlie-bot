//! References over a synthetic home and a fake `op`: every value here is synthetic.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use charliebot_shell_harness::write_executable;
use tempfile::TempDir;

use super::*;
use crate::secret_mask::SecretMask;

const TOKEN: &str = "synthetic-service-token-000000";
const LINEAR: &str = "op://Vault/Linear/credential";
const VALUE: &str = "synthetic-linear-value-111111";
const NEVER: Duration = Duration::from_secs(3600);

/// A fake `op` whose answer for a reference is the file `values/<reference>`, `/` written as `_`. A reference without
/// that file fails. While `hold` exists no read answers.
struct Fake {
  dir: TempDir,
}

impl Fake {
  fn new() -> Fake {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("values")).unwrap();
    let root = dir.path().display();
    write_executable(
      &dir.path().join("op"),
      format!(
        "#!/bin/sh\n\
         echo \"$*\" >> {root}/calls\n\
         env > {root}/environment\n\
         while [ -e {root}/hold ]; do sleep 0.02; done\n\
         file={root}/values/$(printf '%s' \"$4\" | tr '/' '_')\n\
         [ -f \"$file\" ] || {{ echo \"[ERROR] synthetic-raw-value-222222, token $OP_SERVICE_ACCOUNT_TOKEN\" >&2; exit 1; }}\n\
         cat \"$file\"\n"
      ),
    );
    Fake { dir }
  }

  fn program(&self) -> PathBuf {
    self.dir.path().join("op")
  }

  fn value_file(&self, reference: &str) -> PathBuf {
    self.dir.path().join("values").join(reference.replace('/', "_"))
  }

  fn set(&self, reference: &str, value: &str) {
    std::fs::write(self.value_file(reference), value).unwrap();
  }

  fn remove(&self, reference: &str) {
    std::fs::remove_file(self.value_file(reference)).unwrap();
  }

  fn hold(&self, held: bool) {
    let path = self.dir.path().join("hold");
    if held {
      std::fs::write(path, "").unwrap();
    } else {
      std::fs::remove_file(path).unwrap();
    }
  }

  fn read(&self, name: &str) -> String {
    std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
  }
}

fn write(home: &Path, text: &str) {
  std::fs::write(home.join(CREDENTIALS_FILENAME), text).unwrap();
}

fn file(rest: &str) -> String {
  format!("onepassword:\n  service_account_token: {TOKEN}\n{rest}")
}

fn home(rest: &str) -> TempDir {
  let home = tempfile::tempdir().unwrap();
  write(home.path(), &file(rest));
  home
}

fn linear() -> String {
  format!("linear:\n  api_key: {LINEAR}\nraw:\n  api_key: synthetic-raw-value-222222\n")
}

/// What a command loads: the file, with values from the server's socket.
fn as_a_command(home: &Path) -> Credentials {
  let (document, values) = from_server(home, read_document(home).unwrap()).unwrap();
  resolve(document, |reference| match &values {
    Ok(values) => values[reference].clone().map_err(Cause::OnePassword),
    Err(cause) => Err(cause.clone()),
  })
}

fn api_key(credentials: &Credentials) -> Result<String, String> {
  credentials.require("linear", "api_key").map_err(|error| error.to_string())
}

fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
  let started = Instant::now();
  while !holds() {
    assert!(started.elapsed() < Duration::from_secs(20), "not reached: {what}");
    thread::sleep(Duration::from_millis(20));
  }
}

#[test]
fn a_file_with_no_reference_asks_no_server_and_runs_no_op() {
  let home = tempfile::tempdir().unwrap();
  write(home.path(), "linear:\n  api_key: synthetic-raw\n");
  let listener = channel::bind(home.path(), |_| {}).unwrap();
  listener.set_nonblocking(true).unwrap();

  assert_eq!(api_key(&load_credentials(home.path()).unwrap()).unwrap(), "synthetic-raw");
  assert!(listener.accept().is_err(), "no connection was opened");

  let fake = Fake::new();
  serve_with(home.path(), &fake.program(), NEVER).unwrap();
  assert_eq!(fake.read("calls"), "");
}

#[test]
fn raw_and_referenced_values_load_together_in_the_server_and_over_its_socket() {
  let fake = Fake::new();
  fake.set(LINEAR, VALUE);
  let home = home(&linear());
  serve_with(home.path(), &fake.program(), NEVER).unwrap();

  for credentials in [load_credentials(home.path()).unwrap(), as_a_command(home.path())] {
    assert_eq!(api_key(&credentials).unwrap(), VALUE);
    assert_eq!(credentials.require_api_key("raw").unwrap(), "synthetic-raw-value-222222");
    assert!(credentials.is_reference("linear", "api_key"));
    assert!(!credentials.is_reference("raw", "api_key"));
  }
  assert_eq!(fake.read("calls"), format!("read --no-newline --cache=false {LINEAR}\n"));
  let environment = fake.read("environment");
  assert!(environment.contains(&format!("OP_SERVICE_ACCOUNT_TOKEN={TOKEN}\n")));
  assert!(!environment.contains("OP_CONNECT"));
  assert!(!environment.contains("CARGO"), "only the named variables pass: {environment}");
  // Nothing under the home holds the fetched value.
  for entry in std::fs::read_dir(home.path()).unwrap().flatten() {
    let text = std::fs::read(entry.path()).unwrap_or_default();
    assert!(!String::from_utf8_lossy(&text).contains(VALUE));
  }
}

#[test]
fn a_failed_reference_names_itself_and_spoils_no_other_entry() {
  let fake = Fake::new();
  let home = home(&format!("{}charliebot:\n  access_key: {LINEAR}\n", linear()));
  serve_with(home.path(), &fake.program(), NEVER).unwrap();
  let credentials = as_a_command(home.path());

  let error = api_key(&credentials).unwrap_err();
  assert!(
    error
      .starts_with(&format!("credentials.linear.api_key: cannot read {LINEAR} from 1Password: ")),
    "{error}"
  );
  assert!(!error.contains(TOKEN));
  assert!(!error.contains("synthetic-raw-value-222222"));
  assert_eq!(credentials.require_api_key("raw").unwrap(), "synthetic-raw-value-222222");
  // An unreadable access key is an error, never "no key".
  assert!(credentials.access_key().is_err());
  assert!(credentials.get("linear", "api_key").is_err());
  assert_eq!(credentials.get("linear", "absent").unwrap(), None);
  assert!(credentials.text_values().all(|value| !value.starts_with(REFERENCE_PREFIX)));
}

#[test]
#[ignore = "integration"]
fn a_missing_op_token_or_answer_is_the_entry_s_reason() {
  let token = Some(TOKEN);
  let reason = |program: &Path, token, timeout| {
    onepassword::read_all(program, token, timeout, [LINEAR]).remove(LINEAR).unwrap().unwrap_err()
  };
  let fake = Fake::new();
  let second = Duration::from_secs(1);
  assert_eq!(
    reason(Path::new("/nonexistent/op"), token, second),
    "op is not installed or not on PATH"
  );
  assert_eq!(
    reason(&fake.program(), None, second),
    "credentials.onepassword.service_account_token is not set"
  );
  fake.hold(true);
  assert_eq!(reason(&fake.program(), token, second), "op did not answer within 1 seconds");
  assert_eq!(onepassword::OP_TIMEOUT, Duration::from_secs(10));
}

#[test]
fn a_command_without_a_server_says_so_and_keeps_its_raw_entries() {
  let home = home(&linear());
  let credentials = load_credentials(home.path()).unwrap();
  assert_eq!(
    api_key(&credentials).unwrap_err(),
    format!(
      "credentials.linear.api_key: {LINEAR} needs the CharlieBot server, which is not running"
    )
  );
  assert_eq!(credentials.require_api_key("raw").unwrap(), "synthetic-raw-value-222222");
  let mask = SecretMask::load(home.path()).unwrap();
  assert!(mask.mask_str("synthetic-raw-value-222222").is_some());
  assert_eq!(mask.uncovered().len(), 1);
}

#[test]
#[ignore = "integration"]
fn a_change_of_the_file_replaces_every_value_and_a_failure_keeps_no_earlier_one() {
  let fake = Fake::new();
  fake.set(LINEAR, VALUE);
  let home = home(&linear());
  serve_with(home.path(), &fake.program(), Duration::from_millis(100)).unwrap();
  assert_eq!(api_key(&as_a_command(home.path())).unwrap(), VALUE);

  fake.set(LINEAR, "synthetic-rotated-value-333333");
  write(home.path(), &file(&format!("{}# touched\n", linear())));
  assert_eq!(api_key(&as_a_command(home.path())).unwrap(), "synthetic-rotated-value-333333");

  fake.remove(LINEAR);
  write(home.path(), &file(&format!("{}# touched again\n", linear())));
  assert!(api_key(&as_a_command(home.path())).unwrap_err().contains("from 1Password"));

  // The failed entry is tried again on the timer, without a change to the file.
  fake.set(LINEAR, VALUE);
  eventually("the retry", || api_key(&load_credentials(home.path()).unwrap()) == Ok(VALUE.into()));

  write(home.path(), &file("raw:\n  api_key: synthetic-raw-value-222222\n"));
  let credentials = load_credentials(home.path()).unwrap();
  assert_eq!(credentials.get("linear", "api_key").unwrap(), None);
}

#[test]
#[ignore = "integration"]
fn a_socket_request_during_a_refetch_waits_while_the_server_s_readers_do_not() {
  let fake = Fake::new();
  fake.set(LINEAR, VALUE);
  let home = home(&linear());
  serve_with(home.path(), &fake.program(), NEVER).unwrap();

  fake.hold(true);
  fake.set(LINEAR, "synthetic-rotated-value-333333");
  write(home.path(), &file(&format!("{}# touched\n", linear())));
  let (sender, answer) = mpsc::channel();
  let path = home.path().to_path_buf();
  thread::spawn(move || sender.send(api_key(&as_a_command(&path))).unwrap());

  assert!(answer.recv_timeout(Duration::from_millis(700)).is_err(), "the answer waits for op");
  // The reference is unchanged, so the server's own readers keep its value until the refetch ends.
  assert_eq!(api_key(&load_credentials(home.path()).unwrap()).unwrap(), VALUE);

  fake.hold(false);
  assert_eq!(
    answer.recv_timeout(Duration::from_secs(20)).unwrap().unwrap(),
    "synthetic-rotated-value-333333"
  );
  assert_eq!(
    api_key(&load_credentials(home.path()).unwrap()).unwrap(),
    "synthetic-rotated-value-333333"
  );
}

#[test]
fn the_socket_is_private_before_it_has_its_public_name_however_long_the_home_is() {
  let dir = tempfile::tempdir().unwrap();
  let home = dir.path().join("long-home-".repeat(14));
  std::fs::create_dir(&home).unwrap();
  let public = home.join("run").join(SOCKET_NAME);
  assert!(public.as_os_str().len() > 108);

  let mut seen = false;
  let listener = channel::bind(&home, |staged| {
    assert_eq!(std::fs::metadata(staged).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!public.exists());
    seen = true;
  })
  .unwrap();
  assert!(seen);
  assert_eq!(std::fs::metadata(&public).unwrap().permissions().mode() & 0o777, 0o600);
  assert_eq!(std::fs::metadata(&public).unwrap().uid(), nix::unistd::geteuid().as_raw());
  drop(listener);

  // The socket of the dropped listener refuses, as after a server stop.
  write(&home, &file(&linear()));
  // Another test's forked child holds the dropped listener's descriptor until it execs.
  eventually("the refusal", || {
    api_key(&load_credentials(&home).unwrap()).unwrap_err().contains("not running")
  });
  let fake = Fake::new();
  fake.set(LINEAR, VALUE);
  serve_with(&home, &fake.program(), NEVER).unwrap();
  assert_eq!(api_key(&as_a_command(&home)).unwrap(), VALUE);
}

#[test]
fn a_server_that_cannot_open_the_socket_still_serves_its_own_readers() {
  let fake = Fake::new();
  fake.set(LINEAR, VALUE);
  let home = home(&linear());
  // A directory that is not empty at the socket's path, so no socket can take that name.
  std::fs::create_dir_all(home.path().join("run").join(SOCKET_NAME).join("occupied")).unwrap();

  serve_with(home.path(), &fake.program(), NEVER).unwrap();

  assert_eq!(api_key(&load_credentials(home.path()).unwrap()).unwrap(), VALUE);
  let error = api_key(&as_a_command(home.path())).unwrap_err();
  assert!(error.starts_with("credentials.linear.api_key: "), "{error}");
}

#[test]
fn the_access_key_is_read_with_op_where_no_server_runs() {
  let fake = Fake::new();
  let home = home(&format!("charliebot:\n  access_key: {LINEAR}\n"));
  let error = access_key_read_with(home.path(), &fake.program()).unwrap_err().to_string();
  assert!(error.starts_with("credentials.charliebot.access_key: cannot read "), "{error}");
  fake.set(LINEAR, VALUE);
  assert_eq!(access_key_read_with(home.path(), &fake.program()).unwrap(), Some(VALUE.to_string()));
}

#[test]
fn the_form_check_takes_references_as_set_and_the_token_must_be_raw() {
  let home = home(&linear());
  let form = load_credentials_form(home.path()).unwrap();
  assert!(form.is_configured("linear", "api_key"));

  write(home.path(), &format!("onepassword:\n  service_account_token: {LINEAR}\n"));
  let error = load_credentials_form(home.path()).unwrap_err().to_string();
  assert!(error.contains("credentials.onepassword.service_account_token"), "{error}");
}

#[test]
fn a_referenced_value_is_never_written_over() {
  let text = format!("feishu:\n  refresh_token: \"{LINEAR}\"\n");
  let error = with_credential_values(&text, "feishu", &[("refresh_token", "new")]).unwrap_err();
  assert!(error.to_string().contains("credentials.feishu.refresh_token"), "{error}");
}
