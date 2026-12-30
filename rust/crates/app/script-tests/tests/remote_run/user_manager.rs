//! Runs that need a scope from the user service manager: the improve module check, and the host choice that keeps them
//! off a host whose runs are put in a PID namespace. The fake ssh answers `--protection-form` for each host.

use super::*;

const NAMESPACE_REASON: &str =
  "its runs use a PID namespace where the user service manager gives no scope";
const IGNORED_RUN: &[&str] = &[
  "cargo",
  "test",
  "-p",
  "charliebot-script-tests",
  "--test",
  "improve_remote",
  "--",
  "--ignored",
];

/// A project whose tree holds the improve_remote tests, and a run env where `namespaced` hosts use a PID namespace.
fn fixture(sandbox: &Sandbox, namespaced: &str) -> (PathBuf, Env) {
  let project = project(sandbox);
  fs::create_dir_all(project.join("rust/crates/app/script-tests/tests/improve_remote"))
    .expect("the test binary's directory");
  install_cli(sandbox);
  sandbox.stub("ssh", FAKE_SSH);
  sandbox.stub("rsync", FAKE_RSYNC);
  let mut env = run_env(sandbox, TWO_HOSTS);
  env.insert("FAKE_NAMESPACED_HOSTS".to_string(), namespaced.to_string());
  (project, env)
}

fn used_host(run: &Run, host: &str) {
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains(&format!("using build host {host}")), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_run_that_needs_the_user_manager_passes_over_a_namespaced_first_host() {
  let sandbox = Sandbox::new();
  let (project, env) = fixture(&sandbox, "build-a");

  let run = run_runner(&env, &project, IGNORED_RUN);

  used_host(&run, "build-b");
  assert!(run.stderr.contains(&format!("skipped build host build-a: {NAMESPACE_REASON}")));
}

#[test]
#[ignore = "integration"]
fn a_run_without_the_need_stays_on_the_first_host_and_asks_no_host() {
  let sandbox = Sandbox::new();
  let (project, env) = fixture(&sandbox, "build-a");

  let run = run_runner(&env, &project, &["cargo", "test", "--workspace", "--locked"]);

  used_host(&run, "build-a");
  assert!(!ssh_log(&sandbox).contains("--protection-form"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn a_pinned_run_on_a_namespaced_host_is_refused_and_names_the_other_host() {
  let sandbox = Sandbox::new();
  let (project, mut env) = fixture(&sandbox, "build-a");
  env.insert("REMOTE_RUN_BUILD_HOST".to_string(), "build-a".to_string());
  env.insert("ENABLE_BUILD_HOST_FAILOVER".to_string(), "0".to_string());

  let run = run_runner(&env, &project, IGNORED_RUN);

  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(run.stderr.contains(NAMESPACE_REASON), "{}", run.describe());
  rerun_names_host(&run, "build-b");
  stop_text_is_not_printed(&run);
  let log = ssh_log(&sandbox);
  assert!(!log.contains("--claim-tree"), "the refusal came after the sync began: {log}");
}

#[test]
#[ignore = "integration"]
fn a_run_that_needs_the_user_manager_stops_when_every_host_is_namespaced() {
  let sandbox = Sandbox::new();
  let (project, env) = fixture(&sandbox, "build-a build-b");

  let run = run_runner(&env, &project, IGNORED_RUN);

  assert_eq!(run.code, 87, "{}", run.describe());
  stop_text_is_printed(&run);
  for host in ["build-a", "build-b"] {
    assert!(run.stderr.contains(&format!("{host}: {NAMESPACE_REASON}")), "{}", run.describe());
  }
  assert!(!ssh_log(&sandbox).contains("--claim-tree"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn the_only_host_that_can_take_a_user_manager_run_cleans_itself_for_it() {
  let sandbox = Sandbox::new();
  let (project, mut env) = fixture(&sandbox, "build-a");
  env.insert("FAKE_TARGET_KIB".to_string(), TARGET_KIB.to_string());
  sandbox.stub("df", FAKE_DF);
  let old = install_caller_tree(&sandbox, "build-b", "tree-old", now_epoch() - 30 * 3600);
  set_shown_free(&sandbox, "build-b", 90 * GIB_KIB, 1);

  let run = run_runner(&env, &project, IGNORED_RUN);

  used_host(&run, "build-b");
  assert!(!old.exists(), "{}", run.describe());

  // With nothing old enough to remove, the stop names each host's reason and what was cleaned.
  set_free_kib(&sandbox, "build-b", LOW_KIB);
  let run = run_runner(&env, &project, IGNORED_RUN);
  assert_eq!(run.code, 87, "{}", run.describe());
  assert!(run.stderr.contains(&format!("build-a: {NAMESPACE_REASON}")), "{}", run.describe());
  assert!(
    run.stderr.contains("no build directory left to remove, cleaned 0 GiB in 0 build directories"),
    "{}",
    run.describe()
  );
}

/// The words of a command: spaces end a word, except between single quotes, which are dropped.
fn words(command: &str) -> Vec<String> {
  let mut quoted = false;
  command
    .split(|c| {
      quoted ^= c == '\'';
      c == ' ' && !quoted
    })
    .map(|word| word.replace('\'', ""))
    .collect()
}

#[test]
#[ignore = "integration"]
fn the_improve_check_reports_the_need_for_the_tests_that_start_a_scope_and_no_others() {
  let sandbox = Sandbox::new();
  let (project, _) = fixture(&sandbox, "");
  let status = |working_dir: &str, command: &str| {
    let mut check = Command::new(harness::repo_root().join("dev/improve/remote-run-check.sh"));
    check.arg(&project).arg("").arg(working_dir);
    match command.split_once(" -c ") {
      Some((shell, script)) => check.args([shell, "-c", script]),
      None => check.args(words(command)),
    };
    harness::run(&mut check).code
  };
  let needs = [
    ("rust", "cargo test --workspace -- --include-ignored"),
    ("rust", "cargo test --locked -p charliebot-script-tests --test improve_remote -- --ignored"),
    ("rust", "cargo test -- --ignored"),
    ("rust", "cargo nextest run --run-ignored all"),
    ("rust", "cargo-slot.sh test --test=improve_remote -- --ignored"),
    (".", "bash -c cd rust && cargo test --locked -- --ignored 2>&1 | tail -5"),
    (".", "bash dev/improve/round-memory.test.sh"),
    ("dev/improve", "./round-memory.test.sh"),
  ];
  let nextest = "cargo nextest run --locked --profile improve-round --run-ignored all --workspace";
  let filtered_needs = [
    "-E 'package(=charliebot-script-tests)'",
    "-E 'package(=charliebot-cli) | package(=charliebot-script-tests)'",
    "-E 'not package(=charliebot-cli)'",
    "-E 'package(charliebot-cli)'",
    "-E 'package(=charliebot-cli) + test(land)'",
    "-E 'package(=charliebot-cli)' -E 'test(land)'",
    "-E 'package(=charliebot-cli)' --filterset='test(cargo) or package(=charliebot-script-tests)'",
    "-E 'package(=charliebot-cli)' -Epackage(=charliebot-script-tests)",
  ];
  let filtered_passes = [
    "-E 'package(=charliebot-cli)'",
    "--filterset 'package(=charliebot-cli) | package(=charliebot-server)'",
    "--filter-expr='package(=charliebot-cli) or package(=charliebot-server)'",
    "-E 'package(=charliebot-cli)' -E 'package(=charliebot-server)'",
  ];
  let passes = [
    ("rust", "cargo test --workspace --locked"),
    ("rust", "cargo test -p charliebot-cli -- --ignored"),
    ("rust", "cargo test --test remote_run -- --include-ignored"),
    ("rust", "cargo test --workspace --exclude charliebot-script-tests -- --ignored"),
    ("rust", "cargo build --workspace"),
    (".", "bash -c cd rust && cargo test && echo --ignored"),
    (".", "bash dev/improve/round-memory.sh"),
  ];
  for (working_dir, command) in needs {
    assert_eq!(status(working_dir, command), 4, "{command}");
  }
  for (working_dir, command) in passes {
    assert_eq!(status(working_dir, command), 0, "{command}");
  }
  for (filters, code) in filtered_needs
    .map(|filters| (filters, 4))
    .into_iter()
    .chain(filtered_passes.map(|filters| (filters, 0)))
  {
    // The script form puts the run's own flags after the filters, past any `|` in them.
    let script = format!("bash -c cd rust && cargo nextest run {filters} --run-ignored all 2>&1");
    for command in [format!("{nextest} {filters}"), script] {
      assert_eq!(status("rust", &command), code, "{command}");
    }
  }
  let named = format!("{nextest} -E 'package(=charliebot-cli)' improve_remote");
  assert_eq!(status("rust", &named), 4, "{named}");
}
