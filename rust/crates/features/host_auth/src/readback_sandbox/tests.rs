//! The sandbox's end-to-end tests: a readback runs under the supervisor, and the bind a process makes from one of its
//! threads is judged. The readback is this test binary running one helper test. The helper binds from a thread it
//! starts, as a login CLI's worker thread does, so the bind's caller is a thread that is not the process's leader.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;

use super::*;
use crate::readback_rule::RuleFacts;

/// The fixed port the refused helper asks for. The gate refuses the bind before the kernel makes it, so the port need not be
/// free.
const FIXED_PORT: u16 = 47213;
/// The line the ephemeral helper prints once its bind passes the gate, so a readback that exits 0 without running it fails.
const BOUND_MARKER: &str = "readback helper bound an ephemeral port";

/// The readback argv that runs `helper` in this test binary: that one test, which is ignored, so a plain run skips it.
fn helper_readback(helper: &str) -> Vec<String> {
  let binary = std::env::current_exe().expect("the test binary has a path");
  vec![
    binary.display().to_string(),
    "--exact".to_string(),
    format!("readback_sandbox::tests::{helper}"),
    "--ignored".to_string(),
    "--nocapture".to_string(),
  ]
}

/// `run_readback`: the readback of `argv` under the supervisor, read as the server reads it: its report when the sandbox
/// answered, or its exit code and output when the command ran to its end.
fn run_readback(argv: &[String]) -> Readback {
  let facts = RuleFacts::new(PathBuf::from("/nonexistent/profile"), &[], &[]);
  let output = supervisor_command(&facts, argv)
    .expect("the supervisor command is built")
    .output()
    .expect("the supervisor runs");
  let text = String::from_utf8_lossy(&output.stdout).into_owned();
  if text.starts_with(ROUTE_ERROR_PREFIX) {
    return match parse_report(&text) {
      Report::Refused(refusal) => Readback::Refused(refusal),
      Report::CannotRun(reason) => Readback::CannotRun { reason },
    };
  }
  Readback::Exited { code: output.status.code().unwrap_or(-1), output: text }
}

#[test]
fn a_thread_bind_to_an_ephemeral_port_passes_the_gate() {
  match run_readback(&helper_readback("binds_an_ephemeral_port_subprocess_entry")) {
    Readback::Exited { code, output } => {
      assert_eq!(code, 0, "{output}");
      assert!(output.contains(BOUND_MARKER), "the helper ran and bound: {output}");
    }
    other => {
      panic!("the thread's ephemeral bind passes the gate, and the readback runs: {other:?}")
    }
  }
}

#[test]
fn a_thread_bind_to_a_fixed_tcp_port_is_refused_by_the_port_rule() {
  match run_readback(&helper_readback("binds_a_fixed_port_subprocess_entry")) {
    Readback::Refused(refusal) => assert_eq!(refusal.rule, "port"),
    other => panic!("the thread's fixed-port bind is refused by the port rule: {other:?}"),
  }
}

/// The helper of the ephemeral-bind readback. It runs only as that readback.
#[test]
#[ignore = "a helper that the readback tests run as their readback"]
fn binds_an_ephemeral_port_subprocess_entry() {
  let address =
    bind_from_a_thread("127.0.0.1:0".to_string()).expect("the ephemeral bind passes the gate");
  println!("{BOUND_MARKER} at {address}");
}

/// The helper of the fixed-port readback. It runs only as that readback.
#[test]
#[ignore = "a helper that the readback tests run as their readback"]
fn binds_a_fixed_port_subprocess_entry() {
  bind_from_a_thread(format!("127.0.0.1:{FIXED_PORT}"))
    .expect_err("the gate refuses a fixed TCP port");
}

/// The bind of `address` from a thread that this process starts, so the bind's caller is not the process's leader.
fn bind_from_a_thread(address: String) -> io::Result<SocketAddr> {
  std::thread::spawn(move || TcpListener::bind(address).and_then(|listener| listener.local_addr()))
    .join()
    .expect("the bind thread finishes")
}
