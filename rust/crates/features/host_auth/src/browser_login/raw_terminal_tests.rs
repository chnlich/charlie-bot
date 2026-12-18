//! A login whose reader waits in raw mode: the pasted value and the Enter reach that reader as `\r`, so it ends its read.

use std::fs;

use super::tests::{LINK, LoginStub, PRINT_LINK, SERIAL, recorded_outcome, until};
use super::*;

/// Reads one byte at a time with `dd` until Enter (`\r`), leaving the value in `$typed`. Bash's `read` is not used: a
/// `\r` that arrives while it waits comes back as `\n`, so it never sees the Enter.
const READ_UNTIL_ENTER: &str = concat!(
  "typed=\n",
  "while :; do\n",
  "  c=$(dd bs=1 count=1 2>/dev/null)\n",
  "  [ \"$c\" = $'\\r' ] && break\n",
  "  typed=\"$typed$c\"\n",
  "done\n",
);

/// A login whose command is a bash script under a pseudo-terminal, with the terminal in raw mode before `body` runs.
/// Raw mode ends a line only at `\r`, so a value or an Enter sent as `\n` never completes that reader's read. Bash is
/// the shell for the `$'\r'` quoting in `READ_UNTIL_ENTER`.
fn raw_terminal_login(name: &str, body: &str) -> LoginStub {
  let mut stub = LoginStub::new(name, body, "echo valid\n");
  let script = stub.dir.path().join(format!("{name}-login"));
  charliebot_shell_harness::write_executable(&script, format!("#!/bin/bash\nstty raw\n{body}"));
  stub.login.use_pty = true;
  stub
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pty_value_ends_with_enter_for_a_reader_in_raw_mode() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let value = "CODE-RAW-8E1D";
  let body =
    format!("{PRINT_LINK}\n{READ_UNTIL_ENTER}printf '%s' \"$typed\" > \"$0.got\"\nexit 0\n");
  let mut stub = raw_terminal_login("pty-raw", &body);
  stub.login.input_prompt = Some("Paste the code".to_string());
  let paths = stub.paths();
  start_login_with_paths(&stub.login, paths.clone()).await.expect("the login gives its link");
  until(|| live_attempt("pty-raw").is_some_and(|attempt| attempt.input_open)).await;
  give_input("pty-raw", value.to_string()).await.expect("the value is given");
  recorded_outcome(&paths, "pty-raw", Outcome::Approved).await;
  let got = fs::read_to_string(stub.dir.path().join("pty-raw-login.got"))
    .expect("the reader read its value");
  assert_eq!(got, value);
}

#[tokio::test]
#[ignore = "integration"]
async fn a_pty_enter_prompt_is_answered_with_enter_for_a_reader_in_raw_mode() {
  let _serial = SERIAL.lock().await;
  let _slot_lock = crate::test_support::round_slot_lock().lock().await;
  let body =
    format!("printf '%s\\n' '{LINK} Press Enter after approval'\n{READ_UNTIL_ENTER}exit 0\n");
  let mut stub = raw_terminal_login("pty-enter", &body);
  stub.login.enter_after_pattern = Some("Press Enter after approval".to_string());
  let paths = stub.paths();
  start_login_with_paths(&stub.login, paths.clone()).await.expect("the login gives its link");
  recorded_outcome(&paths, "pty-enter", Outcome::Approved).await;
}
