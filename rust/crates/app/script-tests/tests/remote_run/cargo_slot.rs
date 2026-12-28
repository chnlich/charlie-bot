//! The directory that `dev/remote-run/cargo-slot.sh` runs Cargo in. The script runs from a copy beside a stub `run.sh`,
//! which prints the directory and the arguments it was given and exits with its own code.

use std::fs;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Sandbox};

const STUB_STATUS: i32 = 3;

/// A git checkout with the workspace manifest in `rust/`, one crate below it, and a `web/` directory.
fn checkout(sandbox: &Sandbox) -> PathBuf {
  let checkout = sandbox.dir("checkout");
  for dir in ["dev/remote-run", "rust/crates/one/src", "web"] {
    fs::create_dir_all(checkout.join(dir)).expect("create the checkout directory");
  }
  for manifest in ["rust/Cargo.toml", "rust/crates/one/Cargo.toml"] {
    fs::write(checkout.join(manifest), "").expect("write the manifest");
  }
  let mut git = harness::command("git", &sandbox.env());
  git.args(["init", "-q"]).current_dir(&checkout);
  let run = harness::run(&mut git);
  assert_eq!(run.code, 0, "{}", run.describe());
  harness::copy_file(
    &harness::repo_root().join("dev/remote-run/cargo-slot.sh"),
    &checkout.join("dev/remote-run/cargo-slot.sh"),
  );
  harness::write_executable(
    &checkout.join("dev/remote-run/run.sh"),
    format!("#!/usr/bin/env bash\npwd -P\nprintf '%s\\n' \"$@\"\nexit {STUB_STATUS}\n"),
  );
  checkout
}

/// Calls the script from `caller`, and checks that `run.sh` got `cargo` and the same arguments in `run_in`, and that
/// its exit code came back.
fn assert_runs_in(
  sandbox: &Sandbox,
  checkout: &Path,
  caller: &Path,
  arguments: &[&str],
  run_in: &Path,
) {
  let mut command = harness::command("bash", &sandbox.env());
  command.arg(checkout.join("dev/remote-run/cargo-slot.sh")).args(arguments).current_dir(caller);
  let run = harness::run(&mut command);
  assert_eq!(run.code, STUB_STATUS, "{}", run.describe());
  let run_in = run_in.canonicalize().expect("the directory to run in");
  let expected: Vec<String> = [run_in.display().to_string(), "cargo".to_string()]
    .into_iter()
    .chain(arguments.iter().map(ToString::to_string))
    .collect();
  assert_eq!(run.stdout.lines().collect::<Vec<_>>(), expected, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_call_with_no_manifest_up_to_the_checkout_root_runs_in_rust() {
  let sandbox = Sandbox::new();
  let checkout = checkout(&sandbox);
  for caller in [checkout.clone(), checkout.join("web")] {
    assert_runs_in(&sandbox, &checkout, &caller, &["test", "--locked"], &checkout.join("rust"));
  }
}

#[test]
#[ignore = "integration"]
fn a_call_under_a_manifest_or_with_a_manifest_path_or_outside_a_checkout_keeps_its_directory() {
  let sandbox = Sandbox::new();
  let checkout = checkout(&sandbox);
  for caller in ["rust", "rust/crates/one/src"] {
    let caller = checkout.join(caller);
    assert_runs_in(&sandbox, &checkout, &caller, &["test"], &caller);
  }
  for arguments in [
    &["test", "--manifest-path", "rust/Cargo.toml"][..],
    &["test", "--manifest-path=rust/Cargo.toml"],
  ] {
    assert_runs_in(&sandbox, &checkout, &checkout, arguments, &checkout);
  }
  let outside = sandbox.dir("outside");
  assert_runs_in(&sandbox, &checkout, &outside, &["test"], &outside);
}
