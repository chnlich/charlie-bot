//! The readback supervisor as a binary of its own, which the crate's tests run a readback through.
//!
//! The server runs a readback through its own executable, whose `main` serves the supervisor entry. A test binary has no
//! such `main`, and libtest writes its own header to stdout before any test runs, so a test reaches the supervisor through
//! this example. It serves the same entry as the server, and `cargo test` builds it beside the test binary.

use std::ffi::OsString;

fn main() {
  let args: Vec<OsString> = std::env::args_os().skip(1).collect();
  match charliebot_host_auth::readback_supervisor_entry(&args) {
    Some(code) => std::process::exit(code.into()),
    None => {
      eprintln!(
        "readback_supervisor: the first argument must be {}",
        charliebot_host_auth::READBACK_SUPERVISOR_ARG
      );
      std::process::exit(2);
    }
  }
}
