//! The serve side's server-binary check of dev/improve/trial-side.sh, the record that dev/improve/side-build.sh writes
//! beside a binary, and the embedded set that dev/improve/embedded-files.mjs derives. Each case runs the kit's scripts
//! for real, in a synthetic checkout whose commits change the files the server embeds. A stub cargo writes the binaries,
//! and a stub trial records that it ran, so a refused side shows that no trial started. No case takes the bench lock or
//! starts a server.

use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox};

const DIRECTION: &str = "ux";
/// A web file that the minified inline-script table embeds: names.rs lists it.
const EMBEDDED_WEB: &str = "web/static/js/sidebar/groups.js";
/// A web file that no name lists, which the server reads from its tree at run time.
const PLAIN_WEB: &str = "web/static/css/site.css";
/// A file that production Rust code includes with include_str!.
const EMBEDDED_RUST: &str = "dev/improve/member_kinds.txt";
/// The kit files the cases run, each copied from this checkout. A kit script sources the ones it names, so a file that
/// a script sources is listed here too. dev/poor-network/lock.sh and scripts/release/free-floor.sh, which the scripts
/// source from outside dev/improve, are copied beside the kit in `checkout`.
const KIT_FILES: [&str; 13] = [
  "trial-side.sh",
  "side-env.sh",
  "side-record.sh",
  "poor-network-run.sh",
  "side-binary.sh",
  "side-build.sh",
  "target-cache.sh",
  "trial-serve-units.sh",
  "side-capacity.sh",
  "embedded-files.mjs",
  "rust-production-scan.mjs",
  "tracked-rust-files.mjs",
  "round-cargo.sh",
];
/// The round variables that the kit scripts read and the fixture does not set: a round exports each, so a run inside
/// one would hand the scripts values no run outside a round has. `env` drops each name before it sets the fixture's
/// own. The names are the variables trial-side.sh, side-build.sh and the files they source read: IMPROVE_MOCK_HOME,
/// the lock wait and the stop wait and the trial port range of trial-side.sh, and BENCH_RUN_LOCK_FILE of lock.sh.
/// TMPDIR is not listed: `env` sets it to a directory of the sandbox, as it sets the marker root's IMPROVE_SCRATCH_ROOT.
const ROUND_VARIABLES: [&str; 6] = [
  "IMPROVE_MOCK_HOME",
  "IMPROVE_TRIAL_LOCK_WAIT_SECONDS",
  "IMPROVE_TRIAL_STOP_WAIT_SECONDS",
  "TRIAL_PORT_MIN",
  "TRIAL_PORT_MAX",
  "BENCH_RUN_LOCK_FILE",
];
/// The free-space floor's copies read the free space of their filesystem through df. The df stub of the serve tests
/// reports 1 TiB, so the cases run above the floor on any runner, whatever its disk holds.
const DF_STUB: &str = "tests/release/stubs/df";
const IDENTITY: [(&str, &str); 4] = [
  ("GIT_AUTHOR_NAME", "test"),
  ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
  ("GIT_COMMITTER_NAME", "test"),
  ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
];
const NAMES: &str = "pub const COMPRESSED: &[&str] = &[\n  \"js/sidebar/groups.js\",\n];\n\n\
  pub const PASS_THROUGH: &[&str] = &[\n];\n";
const ROUNDS: &str = "const MEMBER_KINDS_TEXT: &str = include_str!(\"../../../../../dev/improve/member_kinds.txt\");\n";
/// A stand-in for cargo: it writes the release binaries, each naming the commit that it was built from.
const CARGO: &str = "printf '%s\\n' \"$*\" >>\"$CARGO_LOG\"\n\
  rev=$(git rev-parse HEAD)\n\
  mkdir -p \"$CARGO_TARGET_DIR/release\"\n\
  printf 'server built from %s\\n' \"$rev\" >\"$CARGO_TARGET_DIR/release/charliebot-server\"\n\
  printf 'cli built from %s\\n' \"$rev\" >\"$CARGO_TARGET_DIR/release/charliebot\"\n\\
  printf 'mock-home built from %s\\n' \"$rev\" >\"$CARGO_TARGET_DIR/release/mock-home\"\n";
/// A stand-in trial: it records that it started, and exits 0.
const TRIAL: &str = "printf 'ran\\n' >>\"$TRIAL_LOG\"\n";

/// A synthetic checkout and its round clone. The commits are `base` (origin/main), `embedded` (changes the embedded web
/// file), `plain` (changes only a plain web file) and `rust` (changes the file that a Rust include embeds). The clone is
/// $HOME/improve/ux/charlie-bot, the path that dev/improve/side-build.sh builds in.
struct Checkout {
  sandbox: Sandbox,
  repo: PathBuf,
  home: PathBuf,
  clone: PathBuf,
  evidence: PathBuf,
  cargo_log: PathBuf,
  trial_log: PathBuf,
  base: String,
  embedded: String,
  plain: String,
  rust: String,
}

fn git_env() -> Env {
  IDENTITY.iter().map(|(name, value)| ((*name).to_string(), (*value).to_string())).collect()
}

/// Runs git in `cwd` and returns its trimmed stdout. Every call's status must be 0.
fn git(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> String {
  let mut env = sandbox.env();
  env.extend(git_env());
  env.insert("HOME".to_string(), sandbox.root().display().to_string());
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  env.insert("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string());
  let mut command = harness::command("git", &env);
  command.arg("-C").arg(cwd).args(args);
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "git {args:?} in {}: {}", cwd.display(), run.describe());
  run.stdout.trim().to_string()
}

fn write(root: &Path, relative: &str, text: &str) {
  let path = root.join(relative);
  fs::create_dir_all(path.parent().expect("a file has a directory")).expect("the file's directory");
  fs::write(&path, text).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

/// Commits every change of the repository and returns the new commit.
fn commit(sandbox: &Sandbox, repo: &Path, message: &str) -> String {
  git(sandbox, repo, &["add", "-A"]);
  git(sandbox, repo, &["commit", "-q", "-m", message]);
  git(sandbox, repo, &["rev-parse", "HEAD"])
}

/// Puts the df stub of the serve tests first on PATH, so the floor check reads the stub's free space, not the runner's.
fn install_df_stub(sandbox: &Sandbox) {
  let df = sandbox.bin().join("df");
  harness::copy_file(&Path::new(env!("CARGO_MANIFEST_DIR")).join(DF_STUB), &df);
  fs::set_permissions(&df, Permissions::from_mode(0o755)).expect("make the df stub executable");
}

fn checkout() -> Checkout {
  let sandbox = Sandbox::new();
  let repo = sandbox.dir("repo");
  let kit = sandbox.dir("repo/dev/improve");
  for name in KIT_FILES {
    harness::copy_file(&harness::repo_root().join("dev/improve").join(name), &kit.join(name));
  }
  let lock = sandbox.dir("repo/dev/poor-network");
  harness::copy_file(&harness::repo_root().join("dev/poor-network/lock.sh"), &lock.join("lock.sh"));
  // A serve side runs the trial.sh of its kit, which is this synthetic repository's own; the stub records that it ran.
  let release = sandbox.dir("repo/scripts/release");
  harness::write_executable(&release.join("trial.sh"), format!("#!/usr/bin/env bash\n{TRIAL}"));
  // side-build.sh sources the free-space floor's helper from the repository's release scripts.
  harness::copy_file(
    &harness::repo_root().join("scripts/release/free-floor.sh"),
    &release.join("free-floor.sh"),
  );
  write(&repo, "rust/crates/app/server/src/inline_js/names.rs", NAMES);
  write(&repo, "rust/crates/features/cron/src/rounds.rs", ROUNDS);
  write(&repo, EMBEDDED_RUST, "member\n");
  write(&repo, EMBEDDED_WEB, "const groups = 1;\n");
  write(&repo, PLAIN_WEB, "body {}\n");
  git(&sandbox, &repo, &["init", "-q", "-b", "main"]);
  let base = commit(&sandbox, &repo, "base");

  git(&sandbox, &repo, &["checkout", "-q", "-b", "embedded", &base]);
  write(&repo, EMBEDDED_WEB, "const groups = 2;\n");
  let embedded = commit(&sandbox, &repo, "embedded web change");

  git(&sandbox, &repo, &["checkout", "-q", "-b", "plain", &base]);
  write(&repo, PLAIN_WEB, "body { color: red; }\n");
  let plain = commit(&sandbox, &repo, "plain web change");

  git(&sandbox, &repo, &["checkout", "-q", "-b", "rust", &base]);
  write(&repo, EMBEDDED_RUST, "member two\n");
  let rust = commit(&sandbox, &repo, "rust include change");

  let home = sandbox.dir("home");
  let clone = home.join("improve").join(DIRECTION).join("charlie-bot");
  fs::create_dir_all(clone.parent().expect("the clone's parent")).expect("the round directory");
  git(
    &sandbox,
    sandbox.root(),
    &["clone", "-q", &repo.display().to_string(), &clone.display().to_string()],
  );
  sandbox.stub("cargo", CARGO);
  install_df_stub(&sandbox);
  Checkout {
    evidence: sandbox.dir("evidence"),
    cargo_log: sandbox.root().join("cargo.log"),
    trial_log: sandbox.root().join("trial.log"),
    repo,
    home,
    clone,
    base,
    embedded,
    plain,
    rust,
    sandbox,
  }
}

impl Checkout {
  fn env(&self) -> Env {
    let mut env = self.sandbox.env();
    // A round exports the variables the kit scripts read; a run inside one must see the same environment as a run
    // outside it, so each name the fixture does not set is dropped here.
    for name in ROUND_VARIABLES {
      env.remove(name);
    }
    env.insert("HOME".to_string(), self.home.display().to_string());
    env.insert("TMPDIR".to_string(), self.sandbox.dir("tmp").display().to_string());
    env.insert("IMPROVE_DIRECTION".to_string(), DIRECTION.to_string());
    env.insert("IMPROVE_TRIAL_USE_LOCK".to_string(), "0".to_string());
    // The lockless serve side takes the round's lock in the round's marker root, so the root sits in this sandbox and
    // never reaches the host's live marker root.
    env.insert(
      "IMPROVE_SCRATCH_ROOT".to_string(),
      self.sandbox.root().join("scratch").display().to_string(),
    );
    env.insert("CHARLIEBOT_RELEASE_RUN_DIR".to_string(), self.evidence.display().to_string());
    env.insert(
      "BENCH_LOCK_FILE".to_string(),
      self.sandbox.root().join("bench.lock").display().to_string(),
    );
    env.insert("CARGO_LOG".to_string(), self.cargo_log.display().to_string());
    env.insert("TRIAL_LOG".to_string(), self.trial_log.display().to_string());
    // The served checkout is the round clone. The kit is this synthetic repository, whose kit CLI is a path no stub
    // reads.
    env.insert("CHARLIEBOT_REPO_ROOT".to_string(), self.clone.display().to_string());
    env.insert("IMPROVE_KIT_DIR".to_string(), self.repo.display().to_string());
    env
  }

  /// A kit script of the synthetic checkout. The clone runs the kit's copy, as a round runs the kit of its commit.
  fn kit(&self, name: &str) -> PathBuf {
    self.repo.join("dev/improve").join(name)
  }

  /// Checks the clone out at `commit`, detached.
  fn at(&self, commit: &str) {
    git(&self.sandbox, &self.clone, &["checkout", "-q", "--detach", commit]);
  }

  /// Runs dev/improve/side-build.sh for `commit` into `dir`, from the clone.
  fn build(&self, commit: &str, dir: &Path) -> Run {
    let mut command = harness::command("bash", &self.env());
    command
      .current_dir(&self.clone)
      .arg(self.kit("side-build.sh"))
      .args(["build", commit])
      .arg(dir);
    kit_run(&mut command)
  }

  /// Runs dev/improve/trial-side.sh for a serve side of `commit` with the server binary at `binary`, from the clone.
  fn side(&self, commit: &str, binary: &Path) -> Run {
    let mut command = harness::command("bash", &self.env());
    command
      .current_dir(&self.clone)
      .arg(self.kit("trial-side.sh"))
      .args(["--serve", commit])
      .arg(binary)
      .args(["--", "driver"]);
    kit_run(&mut command)
  }

  fn trial_ran(&self) -> bool {
    self.trial_log.exists()
  }

  fn evidence_is_empty(&self) -> bool {
    fs::read_dir(&self.evidence).expect("the evidence directory").next().is_none()
  }
}

/// Runs a kit script of the fixture. A `source` line that finds no file prints to stderr and the script runs on, so
/// a missing kit file would let a case pass without the code it meant to run; the fixture fails the run on that line.
fn kit_run(command: &mut Command) -> Run {
  let run = harness::run(command);
  assert!(
    !run.stderr.contains("No such file or directory"),
    "a kit script read a file the fixture lacks: {}",
    run.describe()
  );
  run
}

/// The binary that `side-build.sh build <commit>` writes into `dir`, with its record beside it.
fn built(world: &Checkout, commit: &str, name: &str) -> PathBuf {
  let dir = world.sandbox.root().join(name);
  let run = world.build(commit, &dir);
  assert_eq!(run.code, 0, "side-build at {commit}: {}", run.describe());
  dir.join("charliebot-server")
}

#[test]
#[ignore = "integration"]
fn a_binary_built_from_origin_main_refuses_a_side_whose_diff_touches_an_embedded_web_file() {
  let world = checkout();
  world.at(&world.base);
  let binary = built(&world, &world.base, "bin-base");
  world.at(&world.embedded);
  let run = world.side(&world.embedded, &binary);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(EMBEDDED_WEB),
    "the refusal names the embedded file: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains("side-build.sh build"),
    "the refusal names the remedy: {}",
    run.describe()
  );
  assert!(!world.trial_ran(), "a refused side started its trial: {}", run.describe());
  assert!(world.evidence_is_empty(), "a refused side wrote a record: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_same_embedded_change_proceeds_with_a_binary_built_from_the_branch() {
  let world = checkout();
  world.at(&world.embedded);
  let binary = built(&world, &world.embedded, "bin-embedded");
  let run = world.side(&world.embedded, &binary);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.trial_ran(), "the side did not start its trial: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_web_change_outside_the_embedded_set_serves_from_the_origin_main_binary() {
  let world = checkout();
  world.at(&world.base);
  let binary = built(&world, &world.base, "bin-base");
  world.at(&world.plain);
  let run = world.side(&world.plain, &binary);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(world.trial_ran(), "the side did not start its trial: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_rust_include_change_refuses_the_origin_main_binary_and_names_the_included_file() {
  let world = checkout();
  world.at(&world.base);
  let binary = built(&world, &world.base, "bin-base");
  world.at(&world.rust);
  let run = world.side(&world.rust, &binary);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(EMBEDDED_RUST),
    "the refusal names the included file: {}",
    run.describe()
  );
  assert!(!world.trial_ran(), "a refused side started its trial: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_binary_without_a_source_record_is_refused_by_name() {
  let world = checkout();
  world.at(&world.base);
  let recorded = built(&world, &world.base, "bin-base");
  let unrecorded = world.sandbox.dir("bin-unrecorded").join("charliebot-server");
  fs::copy(&recorded, &unrecorded).expect("the binary copy");
  world.at(&world.embedded);
  let run = world.side(&world.embedded, &unrecorded);
  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("is missing"),
    "the refusal names the missing record: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains(".source-commit"),
    "the refusal names the record file: {}",
    run.describe()
  );
  assert!(!world.trial_ran(), "a refused side started its trial: {}", run.describe());
}

#[test]
#[ignore = "integration"]
fn side_build_refuses_a_clone_at_another_commit_or_with_tracked_changes_before_cargo_runs() {
  let world = checkout();
  world.at(&world.base);
  let other = world.sandbox.root().join("bin-other");
  let run = world.build(&world.embedded, &other);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("is at"), "the refusal names the clone's commit: {}", run.describe());
  assert!(!world.cargo_log.exists(), "cargo ran for a clone at another commit");

  world.at(&world.embedded);
  write(&world.clone, EMBEDDED_WEB, "const groups = 3;\n");
  let run = world.build(&world.embedded, &other);
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stderr.contains("tracked changes"),
    "the refusal names the changes: {}",
    run.describe()
  );
  assert!(!world.cargo_log.exists(), "cargo ran for a clone with tracked changes");
  assert!(!other.exists(), "a refused build wrote its directory");
}

#[test]
#[ignore = "integration"]
fn the_embedded_set_of_the_checkout_names_the_web_files_and_the_rust_includes() {
  let repo = harness::repo_root();
  let mut command = harness::command("node", &std::env::vars().collect());
  command.arg(repo.join("dev/improve/embedded-files.mjs")).arg(&repo).arg("HEAD");
  let run = harness::run(&mut command);
  assert_eq!(run.code, 0, "{}", run.describe());
  let set: Vec<&str> = run.stdout.lines().collect();
  for expected in [
    "dev/improve/member_kinds.txt",
    "dev/leak-patterns.sh",
    "prompts/failure_triage_judge.md",
    "web/static/js/sidebar/groups.js",
  ] {
    assert!(set.contains(&expected), "the embedded set lacks {expected}: {}", run.describe());
  }
  assert!(
    set.iter().all(|file| !file.starts_with("web/tests/")),
    "a test file is embedded: {}",
    run.describe()
  );
}
