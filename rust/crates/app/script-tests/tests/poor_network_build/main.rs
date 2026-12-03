//! The poor-network side builds of dev/poor-network/build-side.sh, and run.sh's refusal when a run names no build location.
//! Each case runs the script for real, with a stub cargo that writes the server binary into CARGO_TARGET_DIR and records
//! the target it was given. The out directory must hold no cargo target directory and no build product, and each side's
//! record must name the commit, the binary's path and the binary's sha256. No case starts a bench or a server.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};
use sha2::{Digest as _, Sha256};

/// The stand-in cargo: it logs the target directory and the arguments, then writes the two release binaries.
const CARGO: &str = r#"printf '%s %s\n' "$CARGO_TARGET_DIR" "$*" >>"$CARGO_LOG"
mkdir -p "$CARGO_TARGET_DIR/release"
printf 'server built into %s\n' "$CARGO_TARGET_DIR" >"$CARGO_TARGET_DIR/release/charliebot-server"
chmod 755 "$CARGO_TARGET_DIR/release/charliebot-server"
printf 'cli\n' >"$CARGO_TARGET_DIR/release/charliebot"
"#;

/// The test's driver: it sources the library and runs the function named by the arguments after it.
const DRIVER: &str = r#"set -euo pipefail
source "$1"
shift
"$@"
"#;

const BEFORE_COMMIT: &str = "1111111111111111111111111111111111111111";
const AFTER_COMMIT: &str = "2222222222222222222222222222222222222222";

/// One case's sandbox, with the out directory of a run and the run's own directory inside it.
struct Case {
  sandbox: Sandbox,
  driver: PathBuf,
  library: PathBuf,
  out: PathBuf,
  run_dir: PathBuf,
  cargo_log: PathBuf,
}

fn new_case() -> Case {
  let sandbox = Sandbox::new();
  sandbox.stub("cargo", CARGO);
  // run.sh passes the out directory resolved, so the cases pass it resolved too.
  let out = canonical(&sandbox.dir("out"));
  let run_dir = out.join("20261129T000000Z");
  fs::create_dir_all(&run_dir).expect("the run directory");
  sandbox.dir("source-before/rust");
  sandbox.dir("source-after/rust");
  let driver = sandbox.root().join("driver.sh");
  fs::write(&driver, DRIVER).expect("the driver");
  let library = harness::repo_root().join("dev/poor-network/build-side.sh");
  let cargo_log = sandbox.root().join("cargo.log");
  Case { sandbox, driver, library, out, run_dir, cargo_log }
}

/// The environment of a call: HOME is the sandbox, and the round's IMPROVE_DIRECTION is set only when `round` names one.
fn env_for(case: &Case, round: Option<&str>) -> Env {
  let mut env = case.sandbox.env();
  env.remove("IMPROVE_DIRECTION");
  if let Some(direction) = round {
    env.insert("IMPROVE_DIRECTION".to_string(), direction.to_string());
  }
  env.insert("HOME".to_string(), case.sandbox.root().display().to_string());
  env.insert("CARGO_LOG".to_string(), case.cargo_log.display().to_string());
  env
}

/// Runs one function of the library with `args`, in the case's environment.
fn call(case: &Case, round: Option<&str>, function: &str, args: &[&str]) -> Run {
  let mut command = harness::command("bash", &env_for(case, round));
  command.arg(&case.driver).arg(&case.library).arg(function).args(args);
  harness::run(&mut command)
}

/// Builds one side with `build_side_server`, from its source directory, under the root.
fn build_side(case: &Case, round: Option<&str>, side: &str, commit: &str, root: &Path) -> Run {
  let source = case.sandbox.root().join(format!("source-{side}"));
  call(
    case,
    round,
    "build_side_server",
    &[&source.display().to_string(), side, commit, &root.display().to_string(), &case.run_dir.display().to_string()],
  )
}

/// The canonical form of a path that exists, so an expected path matches the script's `pwd -P`.
fn canonical(path: &Path) -> PathBuf {
  fs::canonicalize(path).unwrap_or_else(|error| panic!("canonicalize {}: {error}", path.display()))
}

/// Every entry under `dir`, recursively, by its file name.
fn entry_names(dir: &Path) -> Vec<String> {
  let mut names = Vec::new();
  for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("read {}: {error}", dir.display())) {
    let path = entry.expect("a directory entry").path();
    names.push(path.file_name().expect("a file name").to_string_lossy().into_owned());
    if path.is_dir() {
      names.extend(entry_names(&path));
    }
  }
  names
}

/// The cargo invocations the stub logged, as `<target directory> <arguments>` lines.
fn cargo_lines(case: &Case) -> Vec<String> {
  fs::read_to_string(&case.cargo_log).unwrap_or_default().lines().map(str::to_string).collect()
}

/// The out directory holds no cargo target directory and no build product, at any depth.
fn assert_out_holds_no_build_product(case: &Case) {
  for name in entry_names(&case.out) {
    assert!(!name.starts_with("target-"), "a target directory {name} landed in the out directory");
    let product = name == "charliebot-server" || name == "charliebot" || name == "release";
    assert!(!product, "a build product {name} landed in the out directory");
  }
}

/// Builds both sides under `root`, and checks that each side's target lies there, that the out directory is clean, and
/// that each side's record names its commit, its binary and the binary's sha256.
fn assert_both_sides_build_outside_out(case: &Case, round: Option<&str>, root: &Path) {
  let root = canonical(root);
  for (side, commit) in [("before", BEFORE_COMMIT), ("after", AFTER_COMMIT)] {
    let run = build_side(case, round, side, commit, &root);
    assert_eq!(run.code, 0, "the {side} side build: {}", run.describe());
    let binary = root.join(format!("poor-network-{side}/release/charliebot-server"));
    assert_eq!(run.stdout.trim_end(), binary.display().to_string(), "the printed binary path of the {side} side");
    assert!(binary.is_file(), "the {side} side's binary at {}", binary.display());

    let bytes = fs::read(&binary).expect("the binary");
    let record = fs::read_to_string(case.run_dir.join(format!("server-{side}.txt"))).expect("the side's record");
    let expected = format!("commit {commit}\nbinary {}\nsha256 {:x}\n", binary.display(), Sha256::digest(&bytes));
    assert_eq!(record, expected, "the record of the {side} side");
  }

  let lines = cargo_lines(case);
  let targets: Vec<&str> = lines.iter().map(|line| line.split(' ').next().expect("a target")).collect();
  assert_eq!(targets.len(), 2, "one cargo build per side: {lines:?}");
  assert_eq!(targets[0], root.join("poor-network-before").display().to_string());
  assert_eq!(targets[1], root.join("poor-network-after").display().to_string());
  assert!(
    lines
      .iter()
      .all(|line| line
        .ends_with("build --release --locked -p charliebot-server -p charliebot-cli -p charliebot-mock-home")),
    "the cargo arguments: {lines:?}"
  );
  assert_out_holds_no_build_product(case);
}

/// A run inside a round builds each side in the round's target cache, one subdirectory per side, and no build product
/// lands in the out directory.
#[test]
fn a_round_builds_each_side_in_its_target_cache_outside_the_out_directory() {
  let case = new_case();
  let round_root = case.sandbox.root().join(".cache/improve-target/perf");
  let root = call(&case, Some("perf"), "build_side_root", &["", &case.out.display().to_string()]);
  assert_eq!(root.code, 0, "{}", root.describe());
  assert_eq!(root.stdout.trim_end(), canonical(&round_root).display().to_string());
  assert_both_sides_build_outside_out(&case, Some("perf"), &round_root);
}

/// A run outside a round builds each side under the named build root, and the out directory stays clean.
#[test]
fn a_named_build_root_holds_each_side_and_the_out_directory_stays_clean() {
  let case = new_case();
  let named = case.sandbox.root().join("scratch-builds");
  let root = call(&case, None, "build_side_root", &[&named.display().to_string(), &case.out.display().to_string()]);
  assert_eq!(root.code, 0, "{}", root.describe());
  assert_both_sides_build_outside_out(&case, None, &named);
}

/// A build root inside the out directory is refused before cargo runs, whether it is named directly or through a
/// symlink that resolves into the out directory.
#[test]
fn a_build_root_inside_the_out_directory_is_refused_before_cargo_runs() {
  let case = new_case();
  let inside = case.out.join("builds");
  let direct = call(&case, None, "build_side_root", &[&inside.display().to_string(), &case.out.display().to_string()]);
  assert_eq!(direct.code, 2, "{}", direct.describe());
  assert!(direct.stderr.contains("lies inside --out-dir"), "{}", direct.describe());

  let link = case.sandbox.root().join("link");
  symlink(&case.out, &link).expect("the symlink");
  let through_link = call(
    &case,
    None,
    "build_side_root",
    &[&link.join("builds").display().to_string(), &case.out.display().to_string()],
  );
  assert_eq!(through_link.code, 2, "{}", through_link.describe());
  assert!(through_link.stderr.contains("lies inside --out-dir"), "{}", through_link.describe());

  let out_link = case.sandbox.root().join("out-link");
  symlink(&case.out, &out_link).expect("the out-directory symlink");
  let through_out_link = case.out.join("out-link-builds");
  let out_alias =
    call(&case, None, "build_side_root", &[&through_out_link.display().to_string(), &out_link.display().to_string()]);
  assert_eq!(out_alias.code, 2, "{}", out_alias.describe());
  assert!(out_alias.stderr.contains("lies inside --out-dir"), "{}", out_alias.describe());
  assert!(!through_out_link.exists(), "the refused build root was created inside the out directory");

  let beneath_root = case.sandbox.root().join("root-evidence-builds");
  let root_evidence = call(&case, None, "build_side_root", &[&beneath_root.display().to_string(), "/"]);
  assert_eq!(root_evidence.code, 2, "{}", root_evidence.describe());
  assert!(root_evidence.stderr.contains("lies inside --out-dir"), "{}", root_evidence.describe());
  assert!(!beneath_root.exists(), "the refused build root was created beneath the root out directory");

  assert!(!case.cargo_log.exists(), "cargo ran for a refused build root");
}

/// run.sh with no build location exits 2 before it starts a run: the message names --build-dir and the round's variable,
/// and the out directory gets no run directory.
#[test]
fn run_sh_without_a_build_location_exits_two_and_names_what_is_missing() {
  let case = new_case();
  let out = case.sandbox.dir("bench-out");
  let mut command = harness::command("bash", &env_for(&case, None));
  command.arg(harness::repo_root().join("dev/poor-network/run.sh")).args(["--side", "after", "--out-dir"]).arg(&out);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--build-dir"), "the refusal names --build-dir: {}", run.describe());
  assert!(run.stderr.contains("IMPROVE_DIRECTION"), "the refusal names the round's variable: {}", run.describe());
  assert!(fs::read_dir(&out).expect("the out directory").next().is_none(), "a run directory was started");
}
