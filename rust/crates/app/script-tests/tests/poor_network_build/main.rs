//! The poor-network side builds of dev/poor-network/build-side.sh, run.sh's refusal when a run names no build location,
//! and run.sh's serve refusal of a before side. Each case runs the script for real, with a stub cargo that writes the
//! server binary into CARGO_TARGET_DIR and records the target it was given. The out directory must hold no cargo target
//! directory and no build product, and each side's record must name the commit, the binary's path and the binary's
//! sha256, and its <binary>.source-commit must name the commit. The serve cases run run.sh up to the before side's
//! trial, with a stub systemd-run that starts no trial, so no case starts a bench or a server.

use std::fs::{self, Permissions};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, write_executable};
use sha2::{Digest as _, Sha256};

/// The stand-in cargo: it logs the target directory and the arguments, then writes the release binaries into the target
/// directory, or into ./target when none is set. A source whose rust directory holds a built fixture hands that fixture
/// over as its CLI or mock-home; a source without one gets a plain CLI.
const CARGO: &str = r#"printf '%s %s\n' "$CARGO_TARGET_DIR" "$*" >>"$CARGO_LOG"
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
printf 'server built into %s\n' "$target" >"$target/release/charliebot-server"
chmod 755 "$target/release/charliebot-server"
printf 'cli\n' >"$target/release/charliebot"
if [ -f built-charliebot ]; then
  cp built-charliebot "$target/release/charliebot"
  chmod 755 "$target/release/charliebot"
fi
if [ -f built-mock-home ]; then
  cp built-mock-home "$target/release/mock-home"
  chmod 755 "$target/release/mock-home"
fi
"#;

/// The stand-in systemd-run: it logs its arguments and starts no trial.
const SYSTEMD_RUN: &str = r#"printf '%s\n' "$*" >>"$SYSTEMD_RUN_LOG"
"#;

/// The stand-in mock-home that run.sh asks for its version.
const MOCK_HOME: &str = "#!/bin/sh\necho 'mock-home test'\n";

/// The CLI a built side carries. Its usage lists the serve verb only when `serve_verb` is set, which is the line the
/// serve check reads: a commit older than 2ee8aab9ca builds a CLI without it.
fn cli_fixture(serve_verb: bool) -> String {
  let verb = if serve_verb {
    "  serve-on-free-port MIN MAX CONFIG_PATH SERVER [SERVER_ARGS...]"
  } else {
    "  session-weights"
  };
  format!("#!/bin/sh\necho 'usage: charliebot release-helper <verb>'\necho '{verb}'\n")
}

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
  builds: PathBuf,
  seed: PathBuf,
  systemd_log: PathBuf,
}

fn new_case() -> Case {
  let sandbox = Sandbox::new();
  sandbox.stub("cargo", CARGO);
  sandbox.stub("systemd-run", SYSTEMD_RUN);
  sandbox.stub("chrome", "echo 'Chromium 150.0.0.0'\n");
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
  let builds = sandbox.root().join("builds");
  let seed = sandbox.dir("seed");
  fs::write(seed.join("manifest.json"), "{\"session_count\": 110}\n").expect("the seed manifest");
  let systemd_log = sandbox.root().join("systemd-run.log");
  Case { sandbox, driver, library, out, run_dir, cargo_log, builds, seed, systemd_log }
}

/// The environment of a call: HOME is the sandbox, and the round's IMPROVE_DIRECTION is set only when `round` names one.
fn env_for(case: &Case, round: Option<&str>) -> Env {
  let mut env = case.sandbox.env();
  env.remove("IMPROVE_DIRECTION");
  env.remove("CARGO_TARGET_DIR");
  if let Some(direction) = round {
    env.insert("IMPROVE_DIRECTION".to_string(), direction.to_string());
  }
  env.insert("HOME".to_string(), case.sandbox.root().display().to_string());
  env.insert("CARGO_LOG".to_string(), case.cargo_log.display().to_string());
  // The bench lock and the run lock are this case's own scratch files, so a run waits only behind a run of this case,
  // never behind a run of another case or of the host.
  env.insert(
    "BENCH_LOCK_FILE".to_string(),
    case.sandbox.root().join("pn-runs/.bench.lock").display().to_string(),
  );
  env.insert(
    "BENCH_RUN_LOCK_FILE".to_string(),
    case.sandbox.root().join("pn-runs/.bench-run.lock").display().to_string(),
  );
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
    &[
      &source.display().to_string(),
      side,
      commit,
      &root.display().to_string(),
      &case.run_dir.display().to_string(),
    ],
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

/// Builds both sides under `root`, and checks that each side's target lies there, that the out directory is clean, that
/// each side's record names its commit, its binary and the binary's sha256, and that its source-commit record names the
/// commit.
fn assert_both_sides_build_outside_out(case: &Case, round: Option<&str>, root: &Path) {
  let root = canonical(root);
  for (side, commit) in [("before", BEFORE_COMMIT), ("after", AFTER_COMMIT)] {
    let run = build_side(case, round, side, commit, &root);
    assert_eq!(run.code, 0, "the {side} side build: {}", run.describe());
    let binary = root.join(format!("poor-network-{side}/release/charliebot-server"));
    assert_eq!(
      run.stdout.trim_end(),
      binary.display().to_string(),
      "the printed binary path of the {side} side"
    );
    assert!(binary.is_file(), "the {side} side's binary at {}", binary.display());

    let bytes = fs::read(&binary).expect("the binary");
    let record = fs::read_to_string(case.run_dir.join(format!("server-{side}.txt")))
      .expect("the side's record");
    let expected = format!(
      "commit {commit}\nbinary {}\nsha256 {:x}\n",
      binary.display(),
      Sha256::digest(&bytes)
    );
    assert_eq!(record, expected, "the record of the {side} side");

    let source_commit = PathBuf::from(format!("{}.source-commit", binary.display()));
    let source_commit_text = fs::read_to_string(&source_commit).expect("the source-commit record");
    assert_eq!(
      source_commit_text,
      format!("{commit}\n"),
      "the source-commit record of the {side} side"
    );
  }

  let lines = cargo_lines(case);
  let targets: Vec<&str> =
    lines.iter().map(|line| line.split(' ').next().expect("a target")).collect();
  assert_eq!(targets.len(), 2, "one cargo build per side: {lines:?}");
  assert_eq!(targets[0], root.join("poor-network-before").display().to_string());
  assert_eq!(targets[1], root.join("poor-network-after").display().to_string());
  assert!(
    lines.iter().all(|line| line.ends_with(
      "build --release --locked -p charliebot-server -p charliebot-cli -p charliebot-mock-home"
    )),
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
  let root = call(
    &case,
    None,
    "build_side_root",
    &[&named.display().to_string(), &case.out.display().to_string()],
  );
  assert_eq!(root.code, 0, "{}", root.describe());
  assert_both_sides_build_outside_out(&case, None, &named);
}

/// A build root inside the out directory is refused before cargo runs, whether it is named directly or through a
/// symlink that resolves into the out directory.
#[test]
fn a_build_root_inside_the_out_directory_is_refused_before_cargo_runs() {
  let case = new_case();
  let inside = case.out.join("builds");
  let direct = call(
    &case,
    None,
    "build_side_root",
    &[&inside.display().to_string(), &case.out.display().to_string()],
  );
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
  let out_alias = call(
    &case,
    None,
    "build_side_root",
    &[&through_out_link.display().to_string(), &out_link.display().to_string()],
  );
  assert_eq!(out_alias.code, 2, "{}", out_alias.describe());
  assert!(out_alias.stderr.contains("lies inside --out-dir"), "{}", out_alias.describe());
  assert!(
    !through_out_link.exists(),
    "the refused build root was created inside the out directory"
  );

  let beneath_root = case.sandbox.root().join("root-evidence-builds");
  let root_evidence =
    call(&case, None, "build_side_root", &[&beneath_root.display().to_string(), "/"]);
  assert_eq!(root_evidence.code, 2, "{}", root_evidence.describe());
  assert!(root_evidence.stderr.contains("lies inside --out-dir"), "{}", root_evidence.describe());
  assert!(
    !beneath_root.exists(),
    "the refused build root was created beneath the root out directory"
  );

  assert!(!case.cargo_log.exists(), "cargo ran for a refused build root");
}

/// run.sh with no build location exits 2 before it starts a run: the message names --build-dir and the round's variable,
/// and the out directory gets no run directory.
#[test]
fn run_sh_without_a_build_location_exits_two_and_names_what_is_missing() {
  let case = new_case();
  let out = case.sandbox.dir("bench-out");
  let mut command = harness::command("bash", &env_for(&case, None));
  command
    .arg(harness::repo_root().join("dev/poor-network/run.sh"))
    .args(["--side", "after", "--out-dir"])
    .arg(&out);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("--build-dir"), "the refusal names --build-dir: {}", run.describe());
  assert!(
    run.stderr.contains("IMPROVE_DIRECTION"),
    "the refusal names the round's variable: {}",
    run.describe()
  );
  assert!(
    fs::read_dir(&out).expect("the out directory").next().is_none(),
    "a run directory was started"
  );
}

/// Copies a directory tree, keeping each file's permission bits, which fs::copy carries over.
fn copy_dir(from: &Path, to: &Path) {
  fs::create_dir_all(to).unwrap_or_else(|error| panic!("create {}: {error}", to.display()));
  for entry in fs::read_dir(from).unwrap_or_else(|error| panic!("read {}: {error}", from.display()))
  {
    let entry = entry.expect("a directory entry");
    let target = to.join(entry.file_name());
    if entry.file_type().expect("a file type").is_dir() {
      copy_dir(&entry.path(), &target);
    } else {
      fs::copy(entry.path(), &target)
        .unwrap_or_else(|error| panic!("copy {}: {error}", entry.path().display()));
    }
  }
}

/// Runs git in `tree` with the case's environment and a fixed identity, and returns its trimmed stdout.
fn git(case: &Case, tree: &Path, args: &[&str]) -> String {
  let mut command = harness::command("git", &env_for(case, None));
  command.arg("-C").arg(tree).args(["-c", "commit.gpgsign=false", "-c", "user.name=bench"]);
  command.args(["-c", "user.email=bench@example.invalid"]).args(args);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "git {args:?}: {}", run.describe());
  run.stdout.trim().to_string()
}

/// A bench tree that run.sh runs from: a git repository holding the current dev/poor-network, the repository files it
/// sources or imports, and a rust directory whose built fixtures the stand-in cargo hands over. Its CLI lists the serve
/// verb only when `serve_verb` is set. The tree is committed and its origin record names that commit, so the harness
/// check passes. Returns the tree and its commit.
fn bench_tree(case: &Case, serve_verb: bool) -> (PathBuf, String) {
  let tree = case.sandbox.root().join("bench");
  let repo = harness::repo_root();
  copy_dir(&repo.join("dev/poor-network"), &tree.join("dev/poor-network"));
  for file in
    ["dev/improve/target-cache.sh", "scripts/release/trial-side-cli.sh", "scripts/login_cookie.js"]
  {
    let to = tree.join(file);
    fs::create_dir_all(to.parent().expect("a parent directory")).expect("the bench directory");
    fs::copy(repo.join(file), &to).unwrap_or_else(|error| panic!("copy {file}: {error}"));
  }
  let rust = tree.join("rust");
  fs::create_dir_all(&rust).expect("the rust directory");
  fs::write(rust.join("built-charliebot"), cli_fixture(serve_verb)).expect("the CLI fixture");
  fs::write(rust.join("built-mock-home"), MOCK_HOME).expect("the mock-home fixture");
  git(case, &tree, &["init", "-q"]);
  git(case, &tree, &["add", "-A"]);
  git(case, &tree, &["commit", "-q", "-m", "bench"]);
  let commit = git(case, &tree, &["rev-parse", "HEAD"]);
  let tree_id = git(case, &tree, &["rev-parse", "HEAD^{tree}"]);
  git(case, &tree, &["config", "remote-run.originCommit", commit.as_str()]);
  git(case, &tree, &["config", "remote-run.originTree", tree_id.as_str()]);
  (tree, commit)
}

/// Runs run.sh for its before side at `before_commit`, from the bench tree, with the stand-in Chrome and systemd-run.
/// The run is a measuring run, so it takes the case's run lock and bench lock: it waits behind another run of the case
/// and never runs beside one.
fn run_bench(case: &Case, tree: &Path, before_commit: &str) -> Run {
  run_bench_with(case, tree, before_commit, &[])
}

/// run_bench with `extra` appended to run.sh's arguments.
fn run_bench_with(case: &Case, tree: &Path, before_commit: &str, extra: &[&str]) -> Run {
  let mut env = env_for(case, None);
  env.insert(
    "POOR_NETWORK_CHROME".to_string(),
    case.sandbox.bin().join("chrome").display().to_string(),
  );
  env.insert("SYSTEMD_RUN_LOG".to_string(), case.systemd_log.display().to_string());
  let mut command = harness::command("bash", &env);
  command
    .arg(tree.join("dev/poor-network/run.sh"))
    .args(["--side", "before", "--out-dir"])
    .arg(&case.out)
    .arg("--build-dir")
    .arg(&case.builds)
    .arg("--before-clone")
    .arg(tree)
    .arg("--before-rev")
    .arg(before_commit)
    .arg("--seed-home")
    .arg(&case.seed)
    .args(extra);
  harness::run(&mut command)
}

/// A before side whose CLI lacks the serve verb is refused by the serve check before its trial starts: run.sh exits 2,
/// and its message names the before commit's full sha. Runs run.sh with real git, so it runs only as an integration
/// test: a unit run would sit far over the 0.15 s gate.
#[test]
#[ignore = "integration"]
fn a_before_side_the_serve_check_refuses_exits_two_and_names_its_commit() {
  let case = new_case();
  let (tree, commit) = bench_tree(&case, false);
  let run = run_bench(&case, &tree, &commit);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&commit),
    "the refusal names the before commit's full sha: {}",
    run.describe()
  );
  assert!(!case.systemd_log.exists(), "a trial started for a refused side: {}", run.describe());
}

/// A before side whose CLI has the serve verb passes the serve check and starts its trial. The stand-in systemd-run
/// starts no trial and writes no side JSON, so the run ends the way it ends for any side that writes none. Runs run.sh
/// with real git, so it runs only as an integration test: a unit run would sit far over the 0.15 s
/// gate.
#[test]
#[ignore = "integration"]
fn a_before_side_the_serve_check_accepts_starts_its_trial() {
  let case = new_case();
  let (tree, commit) = bench_tree(&case, true);
  let run = run_bench(&case, &tree, &commit);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("wrote no JSON"), "the side wrote no JSON: {}", run.describe());
  let started = fs::read_to_string(&case.systemd_log).expect("the trial was started");
  assert!(started.contains("--serve"), "the trial serves the before side: {started}");
}

/// Runs run.sh with `args` from the repository. The refusals these cases test come before the run takes its lock, so no
/// case starts a run or a build.
fn run_sh_refusal(case: &Case, args: &[String]) -> Run {
  let mut command = harness::command("bash", &env_for(case, None));
  command.arg(harness::repo_root().join("dev/poor-network/run.sh")).args(args);
  harness::run(&mut command)
}

/// The arguments of a before-side run that names the case's out and build directories, with `extra` appended.
fn refusal_args(case: &Case, extra: &[&str]) -> Vec<String> {
  let mut args: Vec<String> = ["--side", "before", "--out-dir"].map(String::from).to_vec();
  args.push(case.out.display().to_string());
  args.extend(["--build-dir".to_string(), case.builds.display().to_string()]);
  args.extend(extra.iter().map(|arg| arg.to_string()));
  args
}

/// The directory of a prebuilt side: its server binary, with the charliebot and mock-home that the build leaves beside
/// it. Returns the server binary.
fn prebuilt_side(case: &Case) -> PathBuf {
  let dir = case.sandbox.dir("prebuilt");
  let binary = dir.join("charliebot-server");
  write_executable(&binary, "#!/bin/sh\nexit 0\n");
  write_executable(&dir.join("charliebot"), cli_fixture(true));
  write_executable(&dir.join("mock-home"), MOCK_HOME);
  binary
}

/// A --server-binary that is executable but cannot be read stops its side: side_server_binary names the file and returns
/// 1, and no record is written for the side.
#[test]
fn a_server_binary_that_cannot_be_read_stops_its_side_and_writes_no_record() {
  use std::os::unix::fs::PermissionsExt;
  let case = new_case();
  let unreadable = case.sandbox.root().join("unreadable-server");
  write_executable(&unreadable, "#!/bin/sh\nexit 0\n");
  fs::set_permissions(&unreadable, Permissions::from_mode(0o111))
    .expect("the write-and-execute mode");
  let source = case.sandbox.root().join("source-before");
  let root = case.sandbox.root().join("builds");
  let run = call(
    &case,
    None,
    "side_server_binary",
    &[
      "before",
      &source.display().to_string(),
      BEFORE_COMMIT,
      &root.display().to_string(),
      &case.run_dir.display().to_string(),
      &unreadable.display().to_string(),
    ],
  );
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("cannot be read for its sha256"), "{}", run.describe());
  assert!(
    !case.run_dir.join("server-before.txt").exists(),
    "a record was written for an unreadable binary"
  );
}

/// A --server-binary that is missing, or present but not executable, stops the run before it starts: run.sh exits 2 and
/// names the file, and no cargo runs.
#[test]
fn a_server_binary_that_is_missing_or_not_executable_stops_the_run() {
  let case = new_case();
  let missing = case.sandbox.root().join("no-such-server");
  let run = run_sh_refusal(
    &case,
    &refusal_args(&case, &["--server-binary", &missing.display().to_string()]),
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("is not an executable file"), "{}", run.describe());

  let plain = case.sandbox.root().join("plain-server");
  fs::write(&plain, "not run\n").expect("the plain file");
  let run =
    run_sh_refusal(&case, &refusal_args(&case, &["--server-binary", &plain.display().to_string()]));
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("is not an executable file"), "{}", run.describe());
  assert!(!case.cargo_log.exists(), "cargo ran for a refused server binary");
}

/// A --server-binary with no charliebot beside it stops the run before it starts: the serve check runs that CLI, so
/// run.sh exits 2 and names the CLI, and no cargo runs.
#[test]
fn a_server_binary_without_a_charliebot_beside_it_stops_the_run() {
  let case = new_case();
  let lonely = case.sandbox.dir("lonely");
  let binary = lonely.join("charliebot-server");
  write_executable(&binary, "#!/bin/sh\nexit 0\n");
  let run = run_sh_refusal(
    &case,
    &refusal_args(&case, &["--server-binary", &binary.display().to_string()]),
  );
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("has no executable charliebot beside it"), "{}", run.describe());
  assert!(!case.cargo_log.exists(), "cargo ran for a server binary with no CLI beside it");
}

/// --server-binary names one side's server, so --side both is refused before a run starts.
#[test]
fn a_server_binary_with_side_both_is_refused_before_a_run_starts() {
  let case = new_case();
  let binary = case.sandbox.bin().join("cargo");
  let mut args = refusal_args(&case, &["--server-binary", &binary.display().to_string()]);
  args[1] = "both".to_string();
  let run = run_sh_refusal(&case, &args);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("names the server of one side"), "{}", run.describe());
  assert!(!case.cargo_log.exists(), "cargo ran for a refused side");
}

/// --only-row takes the place of --scenarios and --open-conditions, so either one with it is refused before a run starts.
#[test]
fn only_row_with_scenarios_or_open_conditions_is_refused_before_a_run_starts() {
  let case = new_case();
  for extra in [["--scenarios", "background"], ["--open-conditions", "link"]] {
    let mut with_row = vec!["--only-row", "background"];
    with_row.extend(extra);
    let run = run_sh_refusal(&case, &refusal_args(&case, &with_row));
    assert_eq!(run.code, 2, "{}", run.describe());
    assert!(run.stderr.contains("drop --scenarios and --open-conditions"), "{}", run.describe());
  }
  assert!(!case.cargo_log.exists(), "cargo ran for a refused row");
}

/// An unknown --only-row exits 2 and the message lists the row names. run.sh asks row-names.mjs, which loads the bench's
/// modules, so the case runs only as an integration test.
#[test]
#[ignore = "integration"]
fn an_unknown_only_row_exits_two_and_names_the_rows() {
  let case = new_case();
  let run = run_sh_refusal(&case, &refusal_args(&case, &["--only-row", "backgrond"]));
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("unknown --only-row backgrond"), "{}", run.describe());
  assert!(run.stderr.contains("background, held"), "{}", run.describe());
  assert!(run.stderr.contains("open:link"), "{}", run.describe());
}

/// A before side named with --server-binary skips its build: no cargo target of a side is written, the side's record
/// names the binary's path and its sha256, and the trial serves that binary. The stand-in systemd-run starts no trial,
/// so the run ends where any side that writes no JSON ends. Runs run.sh with real git, so it runs only as an integration
/// test.
#[test]
#[ignore = "integration"]
fn a_server_binary_skips_the_side_build_and_its_record_names_its_sha256() {
  let case = new_case();
  let (tree, commit) = bench_tree(&case, true);
  let binary = prebuilt_side(&case);
  let run =
    run_bench_with(&case, &tree, &commit, &["--server-binary", &binary.display().to_string()]);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("wrote no JSON"), "{}", run.describe());

  let binary = canonical(&binary);
  let bytes = fs::read(&binary).expect("the prebuilt binary");
  // run.sh starts its own run directory, named by its run id, so the record is found by name under the out directory.
  let record_path = fs::read_dir(&case.out)
    .expect("the out directory")
    .map(|entry| entry.expect("a directory entry").path().join("server-before.txt"))
    .find(|path| path.is_file())
    .expect("the before side's record");
  let record = fs::read_to_string(record_path).expect("the side's record");
  let expected =
    format!("commit {commit}\nbinary {}\nsha256 {:x}\n", binary.display(), Sha256::digest(&bytes));
  assert_eq!(record, expected, "the record of the before side");

  let lines = cargo_lines(&case);
  assert!(
    lines
      .iter()
      .all(|line| !line.contains("poor-network-before") && !line.contains("poor-network-after")),
    "a side was built: {lines:?}"
  );
  let started = fs::read_to_string(&case.systemd_log).expect("the trial was started");
  assert!(
    started.contains(&binary.display().to_string()),
    "the trial serves the prebuilt binary: {started}"
  );
}

/// --only-row open:link runs the open scenario with its one condition, and --only-row background runs the background
/// scenario, with the default open conditions. The stand-in systemd-run starts no trial, so the run ends where any side
/// that writes no JSON ends. Runs run.sh with real git, so it runs only as an integration test.
#[test]
#[ignore = "integration"]
fn an_only_row_runs_only_its_scenario_and_open_condition() {
  let case = new_case();
  let (tree, commit) = bench_tree(&case, true);
  let run = run_bench_with(&case, &tree, &commit, &["--only-row", "open:link"]);
  assert_eq!(run.code, 1, "{}", run.describe());
  let started = fs::read_to_string(&case.systemd_log).expect("the trial was started");
  assert!(started.contains("--scenarios open --open-conditions link --lock-wait"), "{started}");
  assert!(
    !started.contains("--scenarios background"),
    "the open row ran another scenario: {started}"
  );

  let case = new_case();
  let (tree, commit) = bench_tree(&case, true);
  let run = run_bench_with(&case, &tree, &commit, &["--only-row", "background"]);
  assert_eq!(run.code, 1, "{}", run.describe());
  let started = fs::read_to_string(&case.systemd_log).expect("the trial was started");
  assert!(started.contains("--scenarios background --open-conditions"), "{started}");
}
