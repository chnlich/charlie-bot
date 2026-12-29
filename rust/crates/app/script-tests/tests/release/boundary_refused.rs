//! The tests that an improve round's write boundary refuses. The `improve-round` profile drops this module
//! (`rust/.config/nextest.toml`). A new test that the boundary refuses goes here.

use super::*;

/// A trial under each round's scope TMPDIR passes the socket preflight with a six-digit uid, and it stops at its
/// server start. The directions are `ux`, the reported round, and `decoupling`, the longest direction name on the round
/// host. A shorter TMPDIR takes a smaller budget, so dev/remote-run and CI also fit.
#[test]
#[ignore = "integration"]
fn test_trial_preflight_passes_under_each_round_scope_tmpdir() {
  let world = PreflightWorld::new();
  let hex = &world.commit[..12];
  for direction in ["ux", "decoupling"] {
    let scope = RoundScope::new(direction);
    let run = world.trial(scope.path(), &["--in-caller-scope"]);

    assert_eq!(run.code, 1, "{direction}: {}", run.describe());
    let temp = temp_root_of(&passed_chrome_socket(&run), scope.path());
    assert_socket_passes(&run, &format!("{temp}/tmux/tmux-{PREFLIGHT_UID}/charliebot"));
    assert_socket_passes(&run, &format!("{temp}{CHROME_SOCKET_SUFFIX}"));
    assert!(
      run.stdout.contains("FAIL serve Startup"),
      "{direction}: the trial did not reach its server start: {}",
      run.describe()
    );
    assert!(!run.stderr.contains("preflight failed"), "{direction}: {}", run.describe());
    let tree = scope.path().join(format!("charliebot-release-trial-{PREFLIGHT_UID}-{hex}"));
    assert!(
      !Path::new(&temp).exists() && !tree.exists(),
      "{direction}: the trial left its tree or temp root"
    );
  }
}

/// Two users, and two commits of one user, each get their own default temp root under one shared TMPDIR. Each trial
/// passes the preflight and reaches its server start, so each names its root by its own uid and commit. Three full
/// trials take seconds, so the test is an integration test.
#[test]
#[ignore = "integration"]
fn test_trial_default_temp_root_separates_users_and_commits() {
  let world = PreflightWorld::new();
  let second_commit = world.commit_again();
  let scope = RoundScope::new("ux");
  let trials = [
    (world.commit.as_str(), "999999"),
    (world.commit.as_str(), "888888"),
    (second_commit.as_str(), "999999"),
  ];

  let roots: Vec<String> = trials
    .iter()
    .map(|(commit, uid)| {
      let run = world.trial_of(commit, uid, scope.path(), &["--in-caller-scope"]);
      assert_eq!(run.code, 1, "uid {uid} at {commit}: {}", run.describe());
      assert!(
        run.stdout.contains("FAIL serve Startup"),
        "uid {uid} at {commit}: {}",
        run.describe()
      );
      temp_root_of(&passed_chrome_socket(&run), scope.path())
    })
    .collect();

  let distinct: HashSet<&String> = roots.iter().collect();
  assert_eq!(distinct.len(), roots.len(), "two trials share a default temp root: {roots:?}");
}

/// A --tree-root trial keeps both sockets under its temp root, inside its tree, and removes its tree when it ends.
#[test]
#[ignore = "integration"]
fn test_trial_preflight_with_tree_root_puts_both_sockets_under_its_temp_root() {
  let world = PreflightWorld::new();
  let tree_root = TempRoot::new(Builder::new().prefix(TREE_ROOT_PREFIX));
  let root_arg = tree_root.path().display().to_string();
  let temp = tree_root.path().join(format!("trial-{}", &world.commit[..12])).join("tmp");

  let run = world.trial(tree_root.path(), &["--in-caller-scope", "--tree-root", &root_arg]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert_socket_passes(&run, &format!("{}/tmux/tmux-{PREFLIGHT_UID}/charliebot", temp.display()));
  assert_socket_passes(
    &run,
    &format!("{}/org.chromium.Chromium.XXXXXX/SingletonSocket", temp.display()),
  );
  assert_eq!(
    fs::read_dir(tree_root.path()).expect("the tree root").count(),
    0,
    "the tree root kept its tree"
  );
}

/// A round's host runs no server, so its trial reads the probe answer that the launch shipped. With the server down, a
/// trial that names the shipped answer passes the probe step and the socket preflight, and it stops at its server start.
#[test]
#[ignore = "integration"]
fn test_trial_preflight_takes_the_probe_from_the_shipped_answer_when_no_server_runs() {
  let world = PreflightWorld::new();
  let answer = world.sandbox.dir("launch").join("probe-option.json");
  fs::write(&answer, SHIPPED_PROBE_ANSWER).expect("the shipped probe answer");
  let answer_path = answer.display().to_string();
  let scope = RoundScope::new("ux");

  let run = world.trial_with(
    scope.path(),
    &["--in-caller-scope"],
    &[("PREFLIGHT_SERVER", "down"), ("CHARLIEBOT_TRIAL_PROBE_ANSWER", &answer_path)],
  );

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(!run.stderr.contains("preflight failed"), "{}", run.describe());
  passed_chrome_socket(&run);
  assert!(
    run.stdout.contains("FAIL serve Startup"),
    "the trial did not reach its server start: {}",
    run.describe()
  );
}

/// A trial with neither a shipped answer nor a server refuses at the probe step with exit 2: the refusal names the
/// missing answer, and the server's reason is printed above it. A named answer file that does not exist refuses the
/// same way and names the file. Each refusal starts nothing and writes nothing under the TMPDIR. The two trials take it
/// over rust-test's 0.15 s unit gate alone, as the other script-backed preflight cases do.
#[test]
#[ignore = "integration"]
fn test_trial_preflight_refuses_the_probe_step_without_a_shipped_answer_or_a_server() {
  let world = PreflightWorld::new();
  let scope = RoundScope::new("ux");

  let run = world.trial_with(scope.path(), &["--in-caller-scope"], &[("PREFLIGHT_SERVER", "down")]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("Connection refused"),
    "the server's reason is missing: {}",
    run.describe()
  );
  assert!(
    run
      .stderr
      .contains("preflight failed: no probe answer: CHARLIEBOT_TRIAL_PROBE_ANSWER is unset"),
    "the refusal names no missing answer: {}",
    run.describe()
  );
  assert_eq!(
    fs::read_dir(scope.path()).expect("the TMPDIR").count(),
    0,
    "the refused run wrote into its TMPDIR"
  );

  let missing = world.sandbox.dir("launch").join("missing-probe-option.json");
  let missing_path = missing.display().to_string();
  let run = world.trial_with(
    scope.path(),
    &["--in-caller-scope"],
    &[("PREFLIGHT_SERVER", "down"), ("CHARLIEBOT_TRIAL_PROBE_ANSWER", &missing_path)],
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&format!(
      "CHARLIEBOT_TRIAL_PROBE_ANSWER names a file that cannot be read: {missing_path}"
    )),
    "the refusal names no unreadable answer file: {}",
    run.describe()
  );
  assert_eq!(
    fs::read_dir(scope.path()).expect("the TMPDIR").count(),
    0,
    "the refused run wrote into its TMPDIR"
  );
}

#[test]
#[ignore = "integration"]
fn test_trial_serve_seeded_home_passes_the_mock_home_check() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "30");
  let tree_root = world.tree_root();

  let run = world.serve(tree_root, &seed, CHECK_SERVED_HOME);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("check passed: 30 sessions"), "{}", run.describe());
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve command's bare mock-home is the executable beside the server binary under test, while its bare charliebot
/// keeps the caller's PATH resolution: the trial puts a one-entry directory of its tree, holding a mock-home symlink
/// to that sibling, first on the command's PATH only. Decoys stand first on the caller's PATH, so a command that
/// resolved either name the old way fails here.
#[test]
#[ignore = "integration"]
fn test_trial_serve_command_pairs_mock_home_but_keeps_the_callers_charliebot() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "30");
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-hold-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  symlink(world.release.join("mock-home"), stub_release.join("mock-home"))
    .expect("the mock-home link");
  world.sandbox.stub("mock-home", "printf 'decoy mock-home\\n'\n");
  world.sandbox.stub("charliebot", "printf 'decoy charliebot\\n'\n");

  let mut trial = harness::command("bash", &world.env);
  trial.args(world.serve_arguments(
    tree_root,
    &seed,
    &stub_release.join("charliebot-server"),
    &["sh", "-c", RESOLVE_SERVE_NAMES],
  ));
  let run = harness::run(&mut trial);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tree = tree_root.join(format!("trial-{}", &world.commit[..12]));
  let paired = tree.join("command-path").join("mock-home");
  assert!(run.stdout.contains(&format!("mock-home={}\n", paired.display())), "{}", run.describe());
  let target = run
    .stdout
    .lines()
    .find_map(|line| line.strip_prefix("mock-home-target="))
    .expect("the command prints the mock-home target");
  let built = fs::canonicalize(mock_home()).expect("the built mock-home");
  assert_eq!(Path::new(target), built.as_path(), "{}", run.describe());
  let cli = run
    .stdout
    .lines()
    .find_map(|line| line.strip_prefix("charliebot="))
    .expect("the command prints the charliebot resolution");
  assert_eq!(cli, format!("{}/charliebot", world.sandbox.bin().display()), "{}", run.describe());
}

/// A side that dev/improve/trial-side.sh starts with --seed-home receives that directory, unchanged, as
/// IMPROVE_MOCK_HOME.
#[test]
#[ignore = "integration"]
fn test_trial_serve_side_through_trial_side_receives_the_seed_home_as_improve_mock_home() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");

  let run = world.trial_side(Some(&seed), &["sh", "-c", PRINT_IMPROVE_MOCK_HOME]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let received = format!("IMPROVE_MOCK_HOME={}", seed.display());
  assert!(run.stdout.lines().any(|line| line == received), "{}", run.describe());
}

/// A serve side whose filesystem has less free space than the floor stops at its first copy with the retry status: the
/// trial exits 74 and names the free MiB, and its command does not run.
#[test]
#[ignore = "integration"]
fn test_trial_serve_side_below_the_free_floor_exits_74_and_runs_no_command() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  // 1024 MiB free, far below the floor that the side passes from target-cache.sh.
  fs::write(world.sandbox.bin().join("df.free-kib"), "1048576\n")
    .expect("the df stub's free space");

  let run = world.trial_side(Some(&seed), &["sh", "-c", PRINT_IMPROVE_MOCK_HOME]);

  assert_eq!(run.code, 74, "{}", run.describe());
  assert!(run.stderr.contains("free=1024MiB"), "{}", run.describe());
  assert!(!run.stdout.contains("IMPROVE_MOCK_HOME="), "{}", run.describe());
}

/// A side that dev/improve/trial-side.sh starts without --seed-home gets no IMPROVE_MOCK_HOME: the shoot side stops at
/// its own check of that variable, exits 1 and names it.
#[test]
#[ignore = "integration"]
fn test_trial_serve_side_without_seed_home_exits_1_and_names_improve_mock_home() {
  let world = ServeWorld::new();
  let shoot_side = harness::repo_root().join("dev/improve/shoot-side.sh");
  let evidence = world.sandbox.dir("shoot-evidence");

  let run = world.trial_side(
    None,
    &[
      "bash",
      shoot_side.to_str().expect("the shoot side's path is UTF-8"),
      "label",
      evidence.to_str().expect("UTF-8"),
    ],
  );

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains("IMPROVE_MOCK_HOME"), "{}", run.describe());
}

/// ENABLE_TRIAL_TALK takes 0 or 1 only: any other value refuses the run in its preflight with exit 2, naming the
/// switch, before anything starts. Each refusal writes nothing under the TMPDIR.
#[test]
#[ignore = "integration"]
fn test_trial_talk_switch_refuses_a_value_other_than_0_or_1() {
  let world = PreflightWorld::new();
  let scope = RoundScope::new("ux");

  for value in ["2", "yes"] {
    let run =
      world.trial_with(scope.path(), &["--in-caller-scope"], &[("ENABLE_TRIAL_TALK", value)]);

    assert_eq!(run.code, 2, "{value}: {}", run.describe());
    assert!(
      run.stderr.contains(&format!("ENABLE_TRIAL_TALK is 0 or 1, not {value}")),
      "{value}: {}",
      run.describe()
    );
    assert!(
      !run.stdout.contains("FAIL serve Startup"),
      "{value}: the trial reached its server start: {}",
      run.describe()
    );
    assert_eq!(
      fs::read_dir(scope.path()).expect("the TMPDIR").count(),
      0,
      "{value}: the refused run wrote into its TMPDIR"
    );
  }
}

/// ENABLE_TRIAL_TALK=1 writes the trial config a voice.talk block for --seed-home, so a serve trial without one
/// refuses in its preflight with exit 2, naming the switch, before anything starts.
#[test]
#[ignore = "integration"]
fn test_trial_talk_switch_refuses_1_without_a_seed_home() {
  let world = PreflightWorld::new();
  let scope = RoundScope::new("ux");

  let run = world.trial_with(scope.path(), &["--in-caller-scope"], &[("ENABLE_TRIAL_TALK", "1")]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains("ENABLE_TRIAL_TALK=1"),
    "the refusal names no switch: {}",
    run.describe()
  );
  assert!(run.stderr.contains("--seed-home"), "the refusal names no seed home: {}", run.describe());
  assert!(
    !run.stdout.contains("FAIL serve Startup"),
    "the trial reached its server start: {}",
    run.describe()
  );
  assert_eq!(
    fs::read_dir(scope.path()).expect("the TMPDIR").count(),
    0,
    "the refused run wrote into its TMPDIR"
  );
}

/// ENABLE_TRIAL_TALK=1 writes voice.talk.trial.session, the seed manifest's first session whose directory the seed
/// holds. A seed that holds none refuses in its preflight with exit 2, naming the manifest, before anything starts.
#[test]
#[ignore = "integration"]
fn test_trial_talk_switch_refuses_a_seed_with_no_session() {
  let world = PreflightWorld::new();
  let scope = RoundScope::new("ux");
  let seed = world.sandbox.dir("seed");
  fs::write(
    seed.join("manifest.json"),
    concat!(
      "{\"seed\":1,\"session_count\":1,\"event_log_bytes\":0,",
      "\"sessions\":[{\"id\":\"sess-1\",\"event_log_bytes\":0,\"last_message\":null}],",
      "\"cron_tasks\":[]}"
    ),
  )
  .expect("the manifest");

  let run = world.trial_with(
    scope.path(),
    &["--in-caller-scope", "--seed-home", seed.to_str().expect("the seed path is UTF-8")],
    &[("ENABLE_TRIAL_TALK", "1")],
  );

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(
    run.stderr.contains(&seed.join("manifest.json").display().to_string()),
    "the refusal names no manifest: {}",
    run.describe()
  );
  assert!(
    !run.stdout.contains("FAIL serve Startup"),
    "the trial reached its server start: {}",
    run.describe()
  );
  assert_eq!(
    fs::read_dir(scope.path()).expect("the TMPDIR").count(),
    0,
    "the refused run wrote into its TMPDIR"
  );
}

/// A serve trial on a seed with no cron fixture (the bench's view shape) binds each seeded default to the seed's first
/// session, so the trial starts and the scheduler has no session to create. Without the fallback it fails at CronBound,
/// since the seed manifest lists no fixture task to bind.
#[test]
#[ignore = "integration"]
fn test_trial_serve_view_seed_binds_the_seeded_defaults_to_its_first_session() {
  let world = ServeWorld::new();
  let seed = world.seed_home_of_shape("seed", "20", "view");
  let tree_root = world.tree_root();
  let copied = world.sandbox.dir("trial-cron");
  let copied_text = copied.display().to_string();

  let run = world.serve(
    tree_root,
    &seed,
    &["sh", "-c", "cp \"$CHARLIEBOT_HOME\"/config.d/cron.d/*.yaml \"$1\"", "sh", &copied_text],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  let manifest: Value =
    serde_json::from_slice(&fs::read(seed.join("manifest.json")).expect("the manifest"))
      .expect("the manifest JSON");
  assert!(
    manifest.get("cron_tasks").is_none(),
    "a view seed's manifest lists no cron fixture: {manifest}"
  );
  let bound = manifest["sessions"][0]["id"].as_str().expect("the seed's first session");
  let text = fs::read_to_string(copied.join("memory-curator.yaml")).expect("a default task file");
  assert!(
    text.lines().any(|line| line == format!("session_id: {bound}")),
    "memory-curator binds the seed session: {text}"
  );
}

/// A serve trial's chat page answers 200. The server refuses a chat page whose config names no new-session target, so
/// the trial's config must name one, as the live config does.
#[test]
#[ignore = "integration"]
fn test_trial_serve_answers_the_chat_page_with_200() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let tree_root = world.tree_root();

  let run = world.serve(tree_root, &seed, CHAT_PAGE_STATUS);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("CHAT_PAGE 200\n"), "{}", run.describe());
}

/// A version 16 seed's usage ledger reaches the trial's usage page, and the page answers it. The page's last calendar week
/// holds the unpriced model, which has no list price, so the page names that model on its not-counted line and leaves
/// it out of the USD total. The evidence names the week shift the copy moved by.
#[test]
#[ignore = "integration"]
fn test_trial_serve_v16_seed_lists_its_unpriced_model_as_not_counted_on_the_usage_page() {
  let world = ServeWorld::new();
  let seed = world.seed_home_of_version("seed", "2", "16");
  let tree_root = world.tree_root();
  let page = world.sandbox.dir("trial-page").join("token-usage.html");
  let page_text = page.display().to_string();

  let run = world.serve(tree_root, &seed, &["sh", "-c", FETCH_USAGE_PAGE, "sh", &page_text]);

  assert_eq!(run.code, 0, "curl -f fetches the page, which answers 200: {}", run.describe());
  let saved = fs::read_to_string(&page).expect("the saved usage page");
  assert!(
    saved.contains("no list price, synthetic-model-unpriced:"),
    "the page names the unpriced model on its not-counted line: {}",
    run.describe()
  );
  let weeks = fs::read_to_string(world.sandbox.dir("evidence").join("usage-ledger-weeks"))
    .expect("the week shift");
  assert!(weeks.trim().parse::<i64>().is_ok(), "the evidence names a whole week shift: {weeks:?}");
}

/// A version 15 seed holds no usage ledger: the trial copies none, writes no week shift, and runs with no mock-home
/// beside its server binary.
#[test]
#[ignore = "integration"]
fn test_trial_serve_v15_seed_copies_no_usage_ledger_and_needs_no_mock_home() {
  let world = ServeWorld::new();
  let seed = world.seed_home_of_version("seed", "2", "15");
  let tree_root = world.tree_root();
  fs::remove_file(world.release.join("mock-home")).expect("the mock-home link is removed");

  let run = world.serve(tree_root, &seed, &["sh", "-c", "printf 'SERVED_V15\\n'"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVED_V15\n"), "{}", run.describe());
  assert!(!world.sandbox.dir("evidence").join("usage-ledger-weeks").exists(), "{}", run.describe());
}

/// A usage ledger copy that fails stops the trial with its cause before the server starts: the trial exits 1, names the
/// cause and runs no command.
#[test]
#[ignore = "integration"]
fn test_trial_serve_stops_with_the_cause_when_the_usage_ledger_copy_fails() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let tree_root = world.tree_root();
  let stub = world.release.join("mock-home");
  fs::remove_file(&stub).expect("the mock-home link is removed");
  charliebot_shell_harness::write_executable(
    &stub,
    "#!/bin/sh\nprintf 'stub cause: the ledger is unreadable\\n' >&2\nexit 1\n",
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", "printf 'COMMAND_RAN\\n'"]);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve Seed: the usage ledger of"), "{}", run.describe());
  assert!(
    run.stdout.contains("CAUSE serve: stub cause: the ledger is unreadable"),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("COMMAND_RAN"), "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_trial_config_carries_the_live_weight_switches_and_an_absent_one_takes_its_default() {
  let world = ServeWorld::new();
  // The live config switches the cpu weight off and leaves the io weight absent.
  let live_config =
    PathBuf::from(world.env.get("CHARLIEBOT_HOME").expect("the live home")).join("config.yaml");
  let live = fs::read_to_string(&live_config).expect("the live config");
  let live = live.replacen("server:\n", "server:\n  enable_session_cpu_weight: false\n", 1);
  fs::write(&live_config, live).expect("the live config");
  let seed = world.seed_home("seed", "2");
  let tree_root = world.tree_root();
  let copied = world.sandbox.root().join("trial-config.yaml");
  let copied_text = copied.display().to_string();

  let run = world.serve(
    tree_root,
    &seed,
    &["sh", "-c", "cp \"$CHARLIEBOT_HOME/config.yaml\" \"$1\"", "sh", &copied_text],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  let config = fs::read_to_string(&copied).expect("the trial config");
  assert!(config.contains("\n  enable_session_cpu_weight: false\n"), "{config}");
  // The server's default, the value the trial's server starts with.
  assert!(config.contains("\n  enable_session_io_weight: false\n"), "{config}");
}

/// A serve trial configures the mock home's backend id as a pool under a label of the live pool label's length. Its
/// chat page carries that label in the tables the page's script renders the header and the sidebar from, and lists the
/// backend as a configured entry, so the page shows no "(not in config)" mark. The pool's one member is an option that
/// holds no credential, even though the probe option of the same trial carries one.
#[test]
#[ignore = "integration"]
fn test_trial_serve_configures_the_mock_home_backend_under_a_live_length_label() {
  assert_eq!(MOCK_BACKEND_LABEL.chars().count(), 64, "the live pool label is 64 characters");
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let manifest: Value =
    serde_json::from_slice(&fs::read(seed.join("manifest.json")).expect("the manifest"))
      .expect("the manifest JSON");
  let session = manifest["sessions"][0]["id"].as_str().expect("the seed's first session");
  let tree_root = world.tree_root();
  let copied = world.sandbox.root().join("trial-config.yaml");
  let page = world.sandbox.root().join("chat-page.html");
  let copied_text = copied.display().to_string();
  let page_text = page.display().to_string();
  let fetch = format!(
    concat!(
      "cp \"$CHARLIEBOT_HOME/config.yaml\" \"$1\" && ",
      "curl -sf -H \"$CHARLIEBOT_SERVE_AUTH_HEADER\" \"$CHARLIEBOT_SERVE_URL/?session={session}\" -o \"$2\""
    ),
    session = session
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", &fetch, "sh", &copied_text, &page_text]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let config = fs::read_to_string(&copied).expect("the trial config");
  let entry = format!("\n    - id: mock-backend\n      label: {MOCK_BACKEND_LABEL}\n");
  assert!(config.contains(&entry), "the trial config configures mock-backend as a pool: {config}");
  let pool = config_entry(&config, "mock-backend");
  assert!(
    pool.ends_with("      members:\n        - charlie-code-release-refuse\n"),
    "mock-backend's only member is the refusing option: {pool}"
  );
  let refuse = config_entry(&config, "charlie-code-release-refuse");
  assert!(
    refuse.contains("      type: charlie-code\n"),
    "the refusing option is a charlie-code option: {refuse}"
  );
  assert!(
    refuse.contains("      api_base: http://127.0.0.1:9/v1\n"),
    "the refusing option refuses at once: {refuse}"
  );
  assert!(!refuse.contains("credential"), "the refusing option holds no credential: {refuse}");
  // The option id appears once as its entry and once as mock-backend's member: no other pool or call names it.
  assert_eq!(config.matches("charlie-code-release-refuse").count(), 2, "{config}");
  let probe = config_entry(&config, "charlie-code-release-trial");
  assert_eq!(
    probe,
    concat!(
      "    - id: charlie-code-release-trial\n",
      "      label: Release trial\n",
      "      type: charlie-code\n",
      "      model: openai/test-model\n",
      "      prompt_overlay: none\n",
      "      api_base: http://127.0.0.1:9/v1\n",
      "      credential: serve-test\n",
      "      billing: payg\n",
    ),
    "the probe option stays unchanged"
  );
  let html = fs::read_to_string(&page).expect("the chat page");
  let pools = page_value(&html, "BACKEND_POOLS");
  let listed = pools
    .as_array()
    .expect("the page's pool list")
    .iter()
    .any(|pool| pool["id"] == "mock-backend" && pool["label"] == MOCK_BACKEND_LABEL);
  assert!(listed, "the chat page lists mock-backend as a pool under the label: {pools}");
  assert_eq!(page_value(&html, "BACKEND_LABELS")["mock-backend"][""][0], MOCK_BACKEND_LABEL);
  assert_eq!(page_value(&html, "ACTIVE_SESSION_BACKEND"), "mock-backend");
}

/// ENABLE_TRIAL_TALK=1 writes the trial's config a synthetic voice.talk block and its credentials a trial_talk section,
/// so the served pages show the Talk tab. The session's talk page names it, and one POST /api/voice/talk/trial answers
/// the relay's path and setup frame with no key.
#[test]
#[ignore = "integration"]
fn test_trial_serve_talk_switch_writes_a_synthetic_voice_talk_block() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let manifest: Value =
    serde_json::from_slice(&fs::read(seed.join("manifest.json")).expect("the manifest"))
      .expect("the manifest JSON");
  // The session voice.talk.trial.session resolves: the manifest's first session whose directory the seed holds.
  let session = manifest["sessions"]
    .as_array()
    .expect("the manifest's sessions")
    .iter()
    .filter_map(|entry| entry["id"].as_str())
    .find(|id| seed.join(id).is_dir())
    .expect("the seed's talk session");
  let tree_root = world.tree_root();
  let copied = world.sandbox.root().join("trial-config.yaml");
  let credentials = world.sandbox.root().join("trial-credentials.yaml");
  let start_page = world.sandbox.root().join("start-page.html");
  let talk_page = world.sandbox.root().join("talk-page.html");
  let talk_answer = world.sandbox.root().join("talk-answer.json");
  let talk_status = world.sandbox.root().join("talk-status.txt");
  let fetch = format!(
    concat!(
      "cp \"$CHARLIEBOT_HOME/config.yaml\" \"$1\" && cp \"$CHARLIEBOT_HOME/credentials.yaml\" \"$2\" && ",
      "curl -sf -H \"$CHARLIEBOT_SERVE_AUTH_HEADER\" \"$CHARLIEBOT_SERVE_URL/?session=\" -o \"$3\" && ",
      "curl -sf -H \"$CHARLIEBOT_SERVE_AUTH_HEADER\" \"$CHARLIEBOT_SERVE_URL/?session={session}&talk=1\" -o \"$4\" && ",
      "curl -s --max-time 90 -o \"$6\" -w '%{{http_code}}' -X POST -H \"$CHARLIEBOT_SERVE_AUTH_HEADER\" ",
      "-H 'content-type: application/json' -d '{{}}' \"$CHARLIEBOT_SERVE_URL/api/voice/talk/trial\" >\"$5\""
    ),
    session = session
  );

  let run = world.serve_env(
    tree_root,
    &seed,
    &[
      "sh",
      "-c",
      &fetch,
      "sh",
      &copied.display().to_string(),
      &credentials.display().to_string(),
      &start_page.display().to_string(),
      &talk_page.display().to_string(),
      &talk_status.display().to_string(),
      &talk_answer.display().to_string(),
    ],
    &[("ENABLE_TRIAL_TALK", "1")],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  let config = fs::read_to_string(&copied).expect("the trial config");
  assert!(config.contains(&expected_talk_block(session)), "{config}");
  let credentials_text = fs::read_to_string(&credentials).expect("the trial credentials");
  assert!(
    credentials_text.contains("trial_talk:\n  api_key: synthetic-trial-talk-key\n"),
    "{credentials_text}"
  );
  let start = fs::read_to_string(&start_page).expect("the start page");
  assert!(start.contains("btn-talk"), "the start page shows no Talk tab: {start}");
  let talk = fs::read_to_string(&talk_page).expect("the talk page");
  assert!(talk.contains("btn-talk"), "the talk page shows no Talk tab: {talk}");
  assert!(
    talk.contains(&format!("TALK_TRIAL_SESSION = \"{session}\"")),
    "the talk page names no trial session: {talk}"
  );
  assert_eq!(
    fs::read_to_string(&talk_status).expect("the talk answer status").trim(),
    "200",
    "the talk create did not answer"
  );
  let answer = fs::read_to_string(&talk_answer).expect("the talk answer");
  assert!(!answer.contains("synthetic-trial-talk-key"), "the answer holds the key: {answer}");
}

/// ENABLE_TRIAL_TALK=0 and an unset switch leave the trial's config.yaml and credentials.yaml byte-identical: two
/// serve trials, one with the switch unset and one at 0, write the same files once the per-run port and access key
/// are masked.
#[test]
#[ignore = "integration"]
fn test_trial_talk_switch_at_0_leaves_the_trial_files_unchanged() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let tree_root = world.tree_root();

  // One serve trial that copies the trial's config.yaml and credentials.yaml out, `extra` set in its environment.
  let copy = |tag: &str, extra: &[(&str, &str)]| {
    let config = world.sandbox.root().join(format!("config-{tag}.yaml"));
    let credentials = world.sandbox.root().join(format!("credentials-{tag}.yaml"));
    let fetch = "cp \"$CHARLIEBOT_HOME/config.yaml\" \"$1\" && cp \"$CHARLIEBOT_HOME/credentials.yaml\" \"$2\"";
    let run = world.serve_env(
      tree_root,
      &seed,
      &["sh", "-c", fetch, "sh", &config.display().to_string(), &credentials.display().to_string()],
      extra,
    );
    assert_eq!(run.code, 0, "{tag}: {}", run.describe());
    (config, credentials)
  };
  let (config_unset, credentials_unset) = copy("unset", &[]);
  let (config_zero, credentials_zero) = copy("0", &[("ENABLE_TRIAL_TALK", "0")]);

  // The port pick and the access key differ per run; every other byte must match.
  let mask = |text: &str| {
    text
      .lines()
      .map(|line| {
        if line.starts_with("  port: ") {
          "  port: PORT".to_string()
        } else if line.contains("access_key: ") {
          line.split("access_key: ").next().unwrap_or("").to_string() + "access_key: KEY"
        } else {
          line.to_string()
        }
      })
      .collect::<Vec<_>>()
      .join("\n")
  };
  for (name, unset, zero) in [
    ("config.yaml", config_unset, config_zero),
    ("credentials.yaml", credentials_unset, credentials_zero),
  ] {
    let unset_text = fs::read_to_string(&unset).expect(name);
    let zero_text = fs::read_to_string(&zero).expect(name);
    assert_eq!(mask(&unset_text), mask(&zero_text), "{name} differs at 0");
    assert!(!zero_text.contains("voice:"), "{name} holds a voice section at 0");
    assert!(!zero_text.contains("trial_talk"), "{name} holds the talk credential at 0");
  }
}

/// A serve trial fires no scheduled task: every cron task of its home reads `enabled: false` while the server serves,
/// the copied seed tasks and the repo's defaults alike, and the server seeded none of the defaults at its start, so the
/// disabled files were in place before the server started.
#[test]
#[ignore = "integration"]
fn test_trial_serve_disables_every_cron_task_of_its_home_before_its_server_starts() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "2");
  let tree_root = world.tree_root();
  let copied = world.sandbox.dir("trial-cron");
  let copied_text = copied.display().to_string();

  let run = world.serve(
    tree_root,
    &seed,
    &["sh", "-c", "cp \"$CHARLIEBOT_HOME\"/config.d/cron.d/*.yaml \"$1\"", "sh", &copied_text],
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  let disabled_at = run.stdout.find("SERVE PASS CronDisabled: ").expect("the pre-start cron check");
  let startup_at = run.stdout.find("SERVE PASS Startup ").expect("the ready trial server");
  assert!(
    disabled_at < startup_at,
    "cron tasks were disabled after the server started: {}",
    run.describe()
  );
  let mut names = Vec::new();
  for entry in fs::read_dir(&copied).expect("the copied cron tasks") {
    let path = entry.expect("a copied cron task").path();
    let text = fs::read_to_string(&path).expect("a cron task file");
    let flags: Vec<&str> = text.lines().filter(|line| line.starts_with("enabled:")).collect();
    assert_eq!(flags, ["enabled: false"], "{}:\n{text}", path.display());
    names.push(path.file_stem().expect("a task name").to_string_lossy().into_owned());
  }
  for task in ["memory-curator", "mock-yearly-review"] {
    assert!(
      names.iter().any(|name| name == task),
      "{task} is a cron task of the trial home: {names:?}"
    );
  }
  // Each default the trial seeded binds the seed's first bound session, so the scheduler binds it to no new session.
  let manifest: Value =
    serde_json::from_slice(&fs::read(seed.join("manifest.json")).expect("the manifest"))
      .expect("the manifest JSON");
  let bound = manifest["cron_tasks"][0]["session_id"].as_str().expect("a bound session");
  let text = fs::read_to_string(copied.join("memory-curator.yaml")).expect("a default task file");
  assert!(
    text.lines().any(|line| line == format!("session_id: {bound}")),
    "memory-curator binds the seed session: {text}"
  );
  // The server logs each default it seeds at its start. None was seeded, so the trial's files predated the start.
  // The evidence directory holds the trial's own directory and, for a seed with a usage ledger, the week shift file.
  let trial_evidence = fs::read_dir(world.sandbox.dir("evidence"))
    .expect("the evidence directory")
    .map(|entry| entry.expect("an evidence entry").path())
    .find(|path| path.is_dir())
    .expect("the trial's evidence");
  let log = fs::read_to_string(trial_evidence.join("server-1.log")).expect("the server log");
  assert!(log.contains("server_ready"), "{log}");
  assert!(
    !log.contains("cron_default_task_seeded"),
    "the server seeded a default at its start: {log}"
  );
}

#[test]
#[ignore = "integration"]
fn test_trial_serve_check_exits_1_and_names_a_session_whose_event_log_is_corrupted() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "30");
  let manifest: Value =
    serde_json::from_slice(&fs::read(seed.join("manifest.json")).expect("the manifest"))
      .expect("the manifest JSON");
  // The check always reads the largest session, so the corruption goes there.
  let largest = manifest["sessions"]
    .as_array()
    .expect("the manifest sessions")
    .iter()
    .max_by_key(|entry| entry["event_log_bytes"].as_u64().expect("a size"))
    .expect("a session");
  let session_id = largest["id"].as_str().expect("a session id").to_string();
  // A newest event that the manifest does not name: the served newest message then differs from the manifest.
  let log = seed.join(&session_id).join("data/chat_events.jsonl");
  let mut file = OpenOptions::new().append(true).open(&log).expect("the event log");
  let foreign = json!({"type": "user", "content": "tampered after the manifest was written", "timestamp": "2026-10-01T00:00:00Z"});
  writeln!(file, "{foreign}").expect("the appended event");
  let tree_root = world.tree_root();

  let run = world.serve(tree_root, &seed, CHECK_SERVED_HOME);

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stderr.contains(&format!("MISMATCH session {session_id}:")), "{}", run.describe());
  assert!(
    run.stderr.contains(&format!("Checkpoint {session_id}:")),
    "the manifest value: {}",
    run.describe()
  );
  assert!(
    run.stderr.contains("tampered after the manifest was written"),
    "the served value: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_trial_serve_stops_the_tmux_server_it_started_and_removes_its_tree() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let pid_file = world.sandbox.root().join("tmux.pid");
  // The command inherits TMUX_TMPDIR from the trial, so this tmux server listens on the trial's own socket.
  let script = format!(
    "tmux -L charliebot new-session -d -s probe cat && tmux -L charliebot display-message -p '#{{pid}}' > '{}'",
    pid_file.display()
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", script.as_str()]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let tmux_pid: i32 = fs::read_to_string(&pid_file)
    .expect("the tmux server pid")
    .trim()
    .parse()
    .expect("a numeric tmux server pid");
  assert!(
    !process_is_running(tmux_pid),
    "the trial left tmux server {tmux_pid} running: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

#[test]
#[ignore = "integration"]
fn test_trial_serve_stops_the_tmux_server_even_when_its_socket_was_removed() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let pid_file = world.sandbox.root().join("tmux-lost-socket.pid");
  // Remove the tmux socket directory while the command runs, then fail the command, so teardown must find and end
  // the surviving tmux server without a socket on a failure exit path.
  let script = format!(
    "tmux -L charliebot new-session -d -s probe cat && tmux -L charliebot display-message -p '#{{pid}}' > '{}' && rm -rf \"$TMUX_TMPDIR\"/tmux-* && exit 1",
    pid_file.display()
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", script.as_str()]);

  assert_eq!(run.code, 1, "{}", run.describe());
  let tmux_pid: i32 = fs::read_to_string(&pid_file)
    .expect("the tmux server pid")
    .trim()
    .parse()
    .expect("a numeric tmux server pid");
  assert!(
    !process_is_running(tmux_pid),
    "the trial left tmux server {tmux_pid} running: {}",
    run.describe()
  );
  assert!(run.stdout.contains("SERVE PASS ChildProcess:"), "{}", run.describe());
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose command leaves a child process behind: the child carries the trial's environment, so the
/// leftover check finds it, fails the side even though the command exited 0, and names the pid, command line and parent
/// chain it found.
#[test]
#[ignore = "integration"]
fn test_trial_serve_fails_and_names_a_leftover_process_that_carries_the_trial_environment() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let leftover_pid_file = world.sandbox.root().join("leftover.pid");
  let script = format!(
    "sleep 300 >/dev/null 2>&1 < /dev/null & printf '%s\\n' \"$!\" > '{}'; exit 0",
    leftover_pid_file.display()
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", script.as_str()]);

  let pid = fs::read_to_string(&leftover_pid_file).expect("the leftover pid").trim().to_string();
  let leftover: i32 = pid.parse().expect("a numeric leftover pid");
  // SAFETY: the leftover is the sleep this test started; killing it needs no other process.
  unsafe { libc::kill(leftover, libc::SIGKILL) };
  let deadline = Instant::now() + Duration::from_secs(10);
  while process_is_running(leftover) && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(10));
  }
  assert!(
    !process_is_running(leftover),
    "the test did not stop its leftover {leftover}: {}",
    run.describe()
  );

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
  let fail_line =
    format!("FAIL serve ChildProcess: processes of the trial tree or temp root remain: {pid}");
  assert!(run.stdout.lines().any(|line| line == fail_line), "{}", run.describe());
  let cause_prefix = format!("CAUSE serve: pid {pid} ");
  let cause = run
    .stdout
    .lines()
    .find(|line| line.starts_with(&cause_prefix))
    .expect("the leftover's CAUSE line");
  assert!(cause.contains("comm sleep"), "{}", cause);
  assert!(cause.contains("cmdline \"sleep 300"), "{}", cause);
  let parent_pid = cause
    .split(" ppid ")
    .nth(1)
    .expect("the leftover's parent pid")
    .split_whitespace()
    .next()
    .expect("the leftover's parent pid value");
  let ancestors = cause.split(" ancestors ").nth(1).expect("the leftover's parent chain");
  assert!(ancestors.starts_with(&format!("{parent_pid}:")), "{}", cause);
}

/// A process whose HOME and TMPDIR only share the trial paths as prefixes does not belong to the trial.
#[test]
#[ignore = "integration"]
fn test_trial_serve_ignores_environment_values_that_only_prefix_match_the_trial_paths() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let pid_file = world.sandbox.root().join("prefix-process.pid");
  let script = format!(
    concat!(
      "env HOME=\"${{HOME}}-other\" TMPDIR=\"${{TMPDIR}}-other\" ",
      "sleep 300 >/dev/null 2>&1 < /dev/null & ",
      "printf '%s\\n' \"$!\" > '{}'; exit 0"
    ),
    pid_file.display()
  );

  let run = world.serve(tree_root, &seed, &["sh", "-c", script.as_str()]);

  let pid: i32 = fs::read_to_string(&pid_file)
    .expect("the prefix process pid")
    .trim()
    .parse()
    .expect("a numeric pid");
  // SAFETY: the background process is the sleep this test started; killing it needs no other process.
  unsafe { libc::kill(pid, libc::SIGKILL) };
  let deadline = Instant::now() + Duration::from_secs(10);
  while process_is_running(pid) && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(10));
  }
  assert!(
    !process_is_running(pid),
    "the test did not stop the prefix process {pid}: {}",
    run.describe()
  );

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS ChildProcess:"), "{}", run.describe());
  assert!(!run.stdout.contains("FAIL serve ChildProcess"), "{}", run.describe());
}

/// A serve trial started from a shell whose command line names the trial's tree path, as an improve round's launcher
/// does, passes: the leftover check reads the environment the trial exported, never command-line text.
#[test]
#[ignore = "integration"]
fn test_trial_serve_passes_when_its_launcher_names_the_tree_path_in_its_command_line() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let tree = tree_root.join(format!("trial-{}", &world.commit[..12]));
  let arguments =
    world.serve_arguments(tree_root, &seed, &world.release.join("charliebot-server"), &["true"]);
  let quoted: Vec<String> =
    arguments.iter().map(|argument| format!("'{}'", argument.to_string_lossy())).collect();
  // The trailing `:` keeps the shell alive while the trial runs, with the tree path in its own command line.
  let script = format!(": '{}'; bash {}; :", tree.display(), quoted.join(" "));
  let mut trial = harness::command("sh", &world.env);
  trial.arg("-c").arg(script);

  let run = harness::run(&mut trial);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS ChildProcess:"), "{}", run.describe());
  assert!(!run.stdout.contains("FAIL serve ChildProcess"), "{}", run.describe());
}

/// A serve trial whose server stops as its command exits: the command sends SIGTERM to the server and ends at once. The
/// trial waits for the runs of its home, and it cannot read a run page from a server that is gone, so it ends within a
/// minute, failing the run wait and naming the server's pid.
#[test]
#[ignore = "integration"]
fn test_trial_serve_ends_within_a_minute_when_its_server_stops_as_the_command_exits() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_task_tree_home("seed", "30");
  let tree_root = world.tree_root();
  let server = world.release.join("charliebot-server");
  let mut trial = harness::command("bash", &world.env);
  trial.args(world.serve_arguments(
    tree_root,
    &seed,
    &server,
    &["sh", "-c", "kill -TERM \"$CHARLIEBOT_SERVE_PID\""],
  ));

  let run = run_within(&mut trial, Duration::from_secs(60));

  assert_eq!(run.code, 1, "the trial did not end within 60 s: {}", run.describe());
  let pid = started_server_pid(&run);
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve RunWait:"), "{}", run.describe());
  // The server is gone or still shutting down when the wait reads its runs, so the CAUSE names the pid either way.
  let cause = format!("CAUSE serve: server pid {pid} ");
  assert!(run.stdout.lines().any(|line| line.starts_with(&cause)), "{}", run.describe());
  assert!(!run.stdout.contains("SERVE PASS RunWait"), "{}", run.describe());
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose server is dead when its command returns, but whose first liveness read after the command still
/// reads it alive, as a server exiting after its SIGKILL reads. The `ps` stub gives that one read and the real ps after
/// it. The run scan finds no live run, and the trial must read the server again before its RunWait PASS: the server is
/// gone, so the trial fails the RunWait and prints no PASS.
#[test]
#[ignore = "integration"]
fn test_trial_serve_fails_when_the_server_is_gone_after_a_live_first_read() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  stub_serve_scope(&world, "signal", 0);
  let ps_dir = world.sandbox.dir("ps");
  let marker = ps_dir.join("command-done");
  let lied = ps_dir.join("first-read-lied");
  world.sandbox.stub(
    "ps",
    &format!(
      "case \"$*\" in\n  *stat=*)\n    if [ -e '{}' ] && [ ! -e '{}' ]; then\n      : > '{}'\n      echo S\n      exit 0\n    fi ;;\nesac\nexec /usr/bin/ps \"$@\"\n",
      marker.display(),
      lied.display(),
      lied.display()
    ),
  );
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  let command = format!("{KILL_SERVER_AND_WAIT}\n: > '{}'", marker.display());
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", command.as_str()]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    lied.exists(),
    "the first liveness read after the command was not forced: {}",
    run.describe()
  );
  assert!(run.stdout.contains("FAIL serve RunWait:"), "{}", run.describe());
  assert!(!run.stdout.contains("SERVE PASS RunWait"), "{}", run.describe());
}

/// A serve trial whose scope OOM killer ends the server: the command SIGKILLs the server, and the scope reports itself
/// active on its first two state reads before systemd records the terminal oom-kill. The trial waits for that terminal
/// state, then fails with the MemoryCap failure, whose CAUSE line names the peak and the scope. It does not report a
/// generic RunWait failure.
#[test]
#[ignore = "integration"]
fn test_trial_serve_reports_memory_cap_failure_when_the_scope_oom_kill_ends_the_server() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
}

/// A serve trial whose server dies while the trial reads its runs. The curl stub holds the read until the test controller
/// sees its request marker, kills the server and releases curl. The trial then reports the MemoryCap failure.
#[test]
#[ignore = "integration"]
fn test_trial_serve_reports_memory_cap_failure_when_the_server_dies_during_its_runs_read() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_task_tree_home("seed", "30");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
  let env = stub_serve_runs_read_failure(&world, "connection");
  let mut trial = harness::command("bash", &env);
  let command = r#"printf '%s\n' "$CHARLIEBOT_SERVE_PID" > "$CHARLIEBOT_TRIAL_SERVER_PID_FILE""#;
  let (controller_error, cancel_controller, controller) =
    kill_serve_server_after_runs_request(&world, &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", command]));

  let run = run_within(&mut trial, Duration::from_secs(120));
  drop(cancel_controller);
  let controller_saw_request = controller.join().expect("the server-exit controller");

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
  let server_pid = started_server_pid(&run);
  assert_eq!(
    fs::read_to_string(env.get("CHARLIEBOT_TRIAL_SERVER_PID_FILE").expect("the server pid path"))
      .expect("the controller's server pid")
      .trim(),
    server_pid
  );
  assert!(controller_saw_request, "the trial ended before the runs request started");
  for marker in
    ["CHARLIEBOT_TRIAL_RUN_REQUEST", "CHARLIEBOT_TRIAL_RUN_RELEASE", "CHARLIEBOT_TRIAL_RUN_FAILURE"]
  {
    assert!(
      Path::new(env.get(marker).expect("a run-read marker path")).exists(),
      "the marker {marker} is missing"
    );
  }
  assert!(!controller_error.exists(), "the server did not die before the runs read failed");
}

/// A serve trial whose runs read fails while its server still runs. The process-state stub kills the server on the check
/// that follows the failed read, so the trial reports the MemoryCap failure without ordering the events by a timed
/// delay.
#[test]
#[ignore = "integration"]
fn test_trial_serve_reports_memory_cap_failure_when_the_runs_read_fails_before_the_server_dies() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_task_tree_home("seed", "30");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
  let mut env = stub_serve_runs_read_failure(&world, "http");
  stub_serve_ps_killing_server_after_runs_read_failure(&world, &mut env);
  let mut trial = harness::command("bash", &env);
  let command = r#"printf '%s\n' "$CHARLIEBOT_SERVE_PID" > "$CHARLIEBOT_TRIAL_SERVER_PID_FILE";
: > "$CHARLIEBOT_TRIAL_RUN_RELEASE""#;
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", command]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::Oomd);
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
  let server_pid = started_server_pid(&run);
  assert_eq!(
    fs::read_to_string(env.get("CHARLIEBOT_TRIAL_SERVER_PID_FILE").expect("the server pid path"))
      .expect("the controller's server pid")
      .trim(),
    server_pid
  );
  for marker in [
    "CHARLIEBOT_TRIAL_RUN_REQUEST",
    "CHARLIEBOT_TRIAL_RUN_RELEASE",
    "CHARLIEBOT_TRIAL_RUN_FAILURE",
    "CHARLIEBOT_TRIAL_SERVER_KILLED",
  ] {
    assert!(
      Path::new(env.get(marker).expect("a run-read marker path")).exists(),
      "the marker {marker} is missing"
    );
  }
}

/// A serve trial whose scope the kernel's memory cgroup OOM killer ends, with a last peak below 95 % of the cap: the CAUSE
/// line names the kernel line as the killer and carries no `(at the cap)` words.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_the_kernel_killer_and_no_cap_when_the_last_peak_is_below_95_percent() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_oom_serve_scope(&world, SCOPE_BELOW_CAP_PEAK_BYTES, Killer::Kernel);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_BELOW_CAP_PEAK_BYTES, Killer::Kernel);
}

/// A serve trial whose scope its OOM killer ends while the journal names no killer for it: the CAUSE line says that no
/// killer is recorded, and it still states the scope's last sample.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_no_killer_when_the_journal_records_none() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::Unrecorded);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::Unrecorded);
}

/// A serve trial whose scope its OOM killer ends, with systemd-oomd's line in the system journal and none in the user
/// manager's journal: the CAUSE line names that line, because systemd-oomd logs to the system journal.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_the_oomd_line_that_the_system_journal_holds() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::OomdSystem);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::OomdSystem);
}

/// A serve trial whose scope its OOM killer ends while the trial user cannot read the system journal. The journal stub
/// exits 0 with no line for the system journal, so a search that took journalctl's exit status as its record would say
/// that no killer is recorded. The CAUSE line names the unread system journal and no killer.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_the_unread_system_journal_when_the_trial_user_cannot_read_it() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_oom_serve_scope(&world, SCOPE_MEMORY_MAX_BYTES, Killer::Unread);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  let unit = assert_memory_cap_failure(&run, &log);
  assert_oom_cause(&run, &world, &unit, SCOPE_MEMORY_MAX_BYTES, Killer::Unread);
  assert!(!run.stdout.contains("killer not recorded"), "{}", run.describe());
}

/// A serve trial whose scope memory sample cannot be read while its server runs: the counters lack memory.pressure, so
/// the sampler fails the side at its first sample. The trial names the failed sample by its scope and exits 1, and its
/// own cgroup's peak still reads.
#[test]
#[ignore = "integration"]
fn test_trial_serve_fails_the_side_when_a_scope_memory_sample_cannot_be_read() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_serve_scope_with(&world, "success", 0, SCOPE_CONTROL_GROUP, ("", "", ""));
  write_scope_counters(&world, 1_048_576);
  fs::remove_file(scope_counters_dir(&world).join("memory.pressure"))
    .expect("the pressure counter");
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["true"]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(
    run.stdout.lines().any(|line| {
      line.starts_with(
        "FAIL serve MemorySample: the memory sample of scope charliebot-release-trial-serve-",
      )
    }),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("SERVE PASS MemoryPeak"), "{}", run.describe());
  assert!(!run.stdout.contains("MemoryCap"), "{}", run.describe());
  assert!(
    fs::read_to_string(log).expect("the scope log").contains("-p MemoryMax=16G"),
    "{}",
    run.describe()
  );
}

/// A serve trial whose scope stays active after its server is gone. The command SIGKILLs the server, and the scope
/// never reaches a terminal state. The trial polls the scope's state up to its bound, then reports the RunWait failure
/// and names no MemoryCap failure, since the scope never ended by an OOM kill as far as the trial can read.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_no_memory_cap_while_the_scope_stays_active() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  stub_serve_scope(&world, "oom-kill", u32::MAX);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve RunWait:"), "{}", run.describe());
  assert!(!run.stdout.contains("MemoryCap"), "{}", run.describe());
  let polls = fs::read_to_string(scope_state_reads(&world)).expect("the scope state reads");
  let polls: u64 = polls.trim().parse().expect("a count of scope state reads");
  assert!(polls > 1, "the trial read the scope's state {polls} time(s)");
}

/// A serve trial whose server a signal ends, not the OOM killer: the trial reports the generic RunWait failure, since
/// the scope's result is not oom-kill, and it names no MemoryCap failure.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_a_server_killed_by_a_signal_as_a_run_wait_failure_not_a_memory_cap() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  stub_serve_scope(&world, "signal", 0);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["sh", "-c", KILL_SERVER_AND_WAIT]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve RunWait:"), "{}", run.describe());
  assert!(!run.stdout.contains("MemoryCap"), "{}", run.describe());
}

/// A serve trial whose scope starts with the cap the script sets. The trial reads the scope's memory peak and cap while
/// its server still runs, and it prints both on the MemoryPeak line. The counters sit under the sandbox at this test's
/// cgroup path, which the trial's server inherits.
#[test]
#[ignore = "integration"]
fn test_trial_serve_reads_its_scope_memory_peak() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_serve_scope(&world, "success", 0);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["true"]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("memory_max=17179869184"), "{}", run.describe());
  let peak = run
    .stdout
    .lines()
    .find(|line| line.starts_with("SERVE PASS MemoryPeak: scope=charliebot-release-trial-serve-"));
  assert!(
    peak.is_some_and(|line| line.ends_with(" peak=1048576 max=17179869184")),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("SERVE PASS RunWait"), "{}", run.describe());
  assert!(
    fs::read_to_string(&log).expect("the scope log").contains("-p MemoryMax=16G"),
    "{}",
    run.describe()
  );
}

/// A serve trial starts its probe scope and its serve scope with ManagedOOMPreference=avoid beside MemoryMax=16G. The
/// probe reads user.oomd_avoid on its own cgroup, so the serve scope's preference is the one the preflight checks.
#[test]
#[ignore = "integration"]
fn test_trial_serve_starts_its_scope_with_managed_oom_preference_avoid_and_memory_max_16g() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let log = stub_serve_scope(&world, "success", 0);
  let env = serve_scope_env(&world);
  let mut trial = harness::command("bash", &env);
  trial.args(serve_scope_arguments(&world, &seed, &["true"]));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = fs::read_to_string(&log).expect("the scope log");
  let scopes: Vec<&str> =
    calls.lines().filter(|line| line.contains("--unit=charliebot-release-trial-serve-")).collect();
  assert_eq!(scopes.len(), 2, "the probe scope and the serve scope start: {calls}");
  for scope in scopes {
    assert!(
      scope.contains("-p MemoryMax=16G") && scope.contains("-p ManagedOOMPreference=avoid"),
      "{scope}"
    );
  }
}

/// A serve trial whose server ignores SIGTERM. The trial waits its bounded time, sends SIGKILL and fails the side,
/// naming the server's pid. The trial runs under a lock held on fd 9, so every process the trial starts inherits the
/// lock: a process that survives the trial keeps it held. The next side of the round then serves on the same port, which
/// the killed server has left free.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_a_server_that_ignores_sigterm_and_releases_the_bench_lock() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("term-ignoring-server"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  symlink(world.release.join("mock-home"), stub_release.join("mock-home"))
    .expect("the mock-home link");
  let lock = world.sandbox.root().join("bench.lock");
  let mut trial = harness::command("sh", &world.env);
  trial
    .arg("-c")
    .arg("exec 9>\"$0\"; flock -n 9 || exit 75; exec \"$@\"")
    .arg(&lock)
    .arg("bash")
    .args(world.serve_arguments(
      tree_root,
      &seed,
      &stub_release.join("charliebot-server"),
      &["true"],
    ));

  let run = run_within(&mut trial, Duration::from_secs(120));

  assert_eq!(run.code, 1, "{}", run.describe());
  let port = started_server_port(&run);
  let pid = started_server_pid(&run);
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve Stop:"), "{}", run.describe());
  let cause = format!(
    "CAUSE serve: server pid {pid} did not exit within 20000 ms of SIGTERM; the trial sent SIGKILL"
  );
  assert!(run.stdout.contains(&cause), "{}", run.describe());
  let server_pid: i32 = pid.parse().expect("a numeric server pid");
  assert!(
    !process_is_running(server_pid),
    "the server {pid} outlived the trial: {}",
    run.describe()
  );
  // A process of the trial that still holds fd 9 keeps the lock, and the test's own flock on a new descriptor fails.
  let file = File::open(&lock).expect("the bench lock file");
  // SAFETY: flock takes a descriptor this test owns and two flag values, and reads no memory.
  let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
  assert_eq!(locked, 0, "a process of the trial still holds the bench lock: {}", run.describe());
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());

  // The next side of the round serves on the port the killed server held, and its server is ready and stopped.
  let next = world
    .spawn_serve_on_port(tree_root, port, &world.release.join("charliebot-server"), &["true"])
    .wait_with_output()
    .expect("the next trial ends");
  let next = Run {
    code: next.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&next.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&next.stderr).into_owned(),
  };
  assert_eq!(next.code, 0, "{}", next.describe());
  assert!(next.stdout.contains("SERVE PASS Startup"), "{}", next.describe());
  assert!(next.stdout.contains("SERVE command exit=0"), "{}", next.describe());
}

/// A serve trial whose port a server holds after the trial that started it has ended. A trial stops its server before
/// it ends, so that server is a teardown defect: the side fails at start, names it as one with the holder's pid, binary
/// and scope, and no command runs.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_a_port_holder_of_an_ended_trial_as_a_teardown_defect() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();
  let mut ended_child = Command::new("true").spawn().expect("a process that ends");
  let ended = ended_child.id();
  let deadline = Instant::now() + Duration::from_secs(5);
  while process_is_running(ended as i32) && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(10));
  }
  let stat =
    fs::read_to_string(format!("/proc/{ended}/stat")).expect("the ended trial remains a zombie");
  let state = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next());
  assert_eq!(state, Some("Z"), "the ended trial did not remain a zombie: {stat}");

  let (run, holder, port, marker) = serve_trial_against_trial_holder(&world, |_| ended);
  ended_child.wait().expect("the ended trial is reaped");

  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve Startup"), "{}", run.describe());
  assert!(
    run.stdout.contains(&format!(
      "CAUSE serve: teardown defect: port {port} is held by pid {holder}, binary "
    )),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains(&format!("the server of trial pid {ended}, which has ended")),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("another process"), "{}", run.describe());
  assert!(
    !marker.exists(),
    "a command ran on a side whose port a teardown defect holds: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose port a server holds while the trial that started it still runs. That holder is a side serving at
/// the same time, so the side fails at start and names the running trial, not a teardown defect.
#[test]
#[ignore = "integration"]
fn test_trial_serve_names_a_port_holder_of_a_running_trial_as_a_concurrent_side() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();

  let (run, holder, port, marker) =
    serve_trial_against_trial_holder(&world, |_| std::process::id());

  assert_eq!(run.code, 1, "{}", run.describe());
  let cause = format!(
    "CAUSE serve: port {port} is held by another process, so this trial's server cannot bind it:"
  );
  assert!(run.stdout.contains(&format!("{cause} pid {holder}, binary ")), "{}", run.describe());
  assert!(
    run
      .stdout
      .contains(&format!("the server of trial pid {}, which still runs", std::process::id())),
    "{}",
    run.describe()
  );
  assert!(!run.stdout.contains("teardown defect"), "{}", run.describe());
  assert!(
    !marker.exists(),
    "a command ran on a side whose port a running side holds: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose port a holder takes that carries the trial's own pid as its CHARLIEBOT_RELEASE_TRIAL_PID, the way
/// the trial starts its own server. The holder runs outside the trial's process tree, so the fd tables of the trial's
/// processes do not show it. The trial names it by that pid, so it is this trial's own server: the side accepts it once
/// its readiness check passes, and no process is named as another one.
#[test]
#[ignore = "integration"]
fn test_trial_serve_accepts_a_port_holder_that_carries_its_own_pid_as_its_server() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();

  let (run, _holder, _port, marker) = serve_trial_against_trial_holder(&world, |trial| trial);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(!run.stdout.contains("another process"), "{}", run.describe());
  assert!(!run.stdout.contains("FAIL serve"), "{}", run.describe());
  assert!(
    marker.exists(),
    "the command did not run on the side that accepted its own server: {}",
    run.describe()
  );
}

/// A serve trial whose own server holds the listener the release helper handed it, while the trial's fd proof does not
/// show that listener: an `ls` stub lists no fd table, and the first two owner reads of `ss -p` drop the pid. The
/// server is still starting when each of the two reads begins, and it logs `server_ready` while the second one runs:
/// the `ss` stub takes that read, lets the server become ready, and answers once the line is in the server's log. The
/// trial reads the port again after both, then names the server by its pid in the trial's tree and starts. This is
/// the shape of the CAUSE that CI run 46371510371 and ux round 92064701 reported: the trial's own server, named as
/// another process.
#[test]
#[ignore = "integration"]
fn test_trial_serve_passes_when_the_fd_proof_misses_its_own_server_holding_the_listener() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let mut world = ServeWorld::new();
  let ready_file = world.sandbox.root().join("server-may-be-ready");
  world.env.insert("SERVE_HOLD_READY_FILE".to_string(), ready_file.display().to_string());
  let tree_root = world.tree_root();
  let server_log = tree_root.join(format!("trial-{}", &world.commit[..12])).join("server-1.log");
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-hold-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  world.sandbox.stub(
    "ls",
    r#"case "$*" in
  '-l /proc/'*'/fd') exit 0 ;;
esac
exec /usr/bin/ls "$@"
"#,
  );
  let owner_reads = world.sandbox.dir("ss").join("owner-reads");
  world.sandbox.stub(
    "ss",
    &format!(
      r#"case "$2" in
  -ltnpe)
    echo call >> '{reads}'
    read_number=$(grep -c call '{reads}')
    if [ "$read_number" -le 2 ]; then
      unnamed=$(/usr/bin/ss "$@" | sed 's/pid=[0-9]*//')
      if [ "$read_number" -eq 2 ]; then
        touch '{ready_file}'
        tries=0
        until grep -q ' server_ready ' '{server_log}'; do
          tries=$((tries + 1))
          [ "$tries" -le 600 ] || {{ echo 'the server never logged server_ready' >&2; exit 1; }}
          sleep 0.05
        done
      fi
      printf '%s\n' "$unnamed"
      exit 0
    fi
    ;;
esac
exec /usr/bin/ss "$@"
"#,
      reads = owner_reads.display(),
      ready_file = ready_file.display(),
      server_log = server_log.display()
    ),
  );
  let marker = world.sandbox.root().join("command-ran");
  let touch = format!("touch '{}'", marker.display());
  let trial = world.spawn_serve_in_world_range(
    tree_root,
    &stub_release.join("charliebot-server"),
    &["sh", "-c", touch.as_str()],
  );

  let output = trial.wait_with_output().expect("the trial ends");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(!run.stdout.contains("another process"), "{}", run.describe());
  assert!(!run.stdout.contains("FAIL serve"), "{}", run.describe());
  assert!(
    ss_calls(&owner_reads) >= 3,
    "the owner was not read until the server named it: {}",
    run.describe()
  );
  assert!(
    marker.exists(),
    "the command did not run on the side that accepted its own server: {}",
    run.describe()
  );
}

/// A serve trial of the real server whose fd proof shows no listener: an `ls` stub lists no fd table, so every poll
/// must accept the holder by pid. `ss -p` names the started server, a process of the trial's tree, so the poll reads
/// the port again instead of naming it as another process, and the trial passes once the server answers. This is the
/// startup path that failed this way on main with the real binary and the real listener handover.
#[test]
#[ignore = "integration"]
fn test_trial_serve_accepts_its_own_server_when_the_fd_proof_shows_no_listener() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  world.sandbox.stub(
    "ls",
    r#"case "$*" in
  '-l /proc/'*'/fd') exit 0 ;;
esac
exec /usr/bin/ls "$@"
"#,
  );

  let run = world.serve(tree_root, &seed, &["true"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(!run.stdout.contains("another process"), "{}", run.describe());
  assert!(!run.stdout.contains("CAUSE serve"), "{}", run.describe());
}

/// A serve trial whose chosen port another process takes after the trial picks it. The stand-in server logs
/// `server_ready` and never binds, so the test takes the port once that line is in the trial's log, and answers the
/// readiness probe with 200 as a foreign server would. The side fails at start, naming the port and the holder (this
/// test process), and no command runs.
#[test]
#[ignore = "integration"]
fn test_trial_serve_fails_the_side_when_another_process_holds_its_port() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  let marker = world.sandbox.root().join("command-ran");
  let touch = format!("touch '{}'", marker.display());
  let trial = world.spawn_serve_in_world_range(
    tree_root,
    &stub_release.join("charliebot-server"),
    &["sh", "-c", touch.as_str()],
  );

  let server_log = tree_root.join(format!("trial-{}", &world.commit[..12])).join("server-1.log");
  let port = wait_for_server_ready(&server_log);
  let holder =
    TcpListener::bind(("127.0.0.1", port)).expect("the test takes the port the trial picked");
  thread::spawn(move || answer_probes(holder));

  let output = trial.wait_with_output().expect("the trial ends");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve Startup"), "{}", run.describe());
  assert!(
    run.stdout.contains(&format!("CAUSE serve: port {port} is held by another process")),
    "{}",
    run.describe()
  );
  assert!(
    run.stdout.contains(&format!("pid {}", std::process::id())),
    "the holder is this process: {}",
    run.describe()
  );
  assert!(!run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(
    !marker.exists(),
    "a command ran on a side whose port another process holds: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose own server holds its port while `ss -p` names no listener, and whose fd table loses an fd while
/// the trial lists it. The stub `ss` strips the users field from every line, as `ss -p` does for a listener that it
/// lists without its owner. The stub `ls` lists a `/proc/<pid>/fd` directory in full and then exits 1 for an fd that
/// closed during the listing, as `ls` does when a running server closes an fd between the directory read and the link
/// read. The side passes on the trial's own fd tables, and the command runs once the server answers.
#[test]
#[ignore = "integration"]
fn test_trial_serve_passes_its_own_server_when_ss_names_no_listener() {
  let world = ServeWorld::new();
  let seed = world.seed_home("seed", "1");
  let tree_root = world.tree_root();
  world.sandbox.stub(
    "ss",
    &format!(
      "out=$('{}' \"$@\") || exit $?\n[ -z \"$out\" ] || printf '%s\\n' \"$out\" | sed 's/ users:[^ ]*//'\nexit 0\n",
      real_program("ss").display()
    ),
  );
  world.sandbox.stub(
    "ls",
    &format!(
      concat!(
        "[[ $# == 2 && $1 == -l && $2 == /proc/*/fd ]] || exec '{ls}' \"$@\"\n",
        "'{ls}' \"$@\" || exit $?\n",
        "printf \"ls: cannot access '%s/999': No such file or directory\\n\" \"$2\" >&2\n",
        "exit 1\n",
      ),
      ls = real_program("ls").display()
    ),
  );

  let run = world.serve(tree_root, &seed, &["true"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(!run.stdout.contains("CAUSE serve"), "{}", run.describe());
  assert!(run.stdout.contains("SERVE command exit=0"), "{}", run.describe());
}

/// A serve trial whose chosen port a process takes after the trial picks it. That process's fd table is unreadable to
/// this user, so `ss -p` names it by no pid. The holder is not the trial's server: the side fails at start with the
/// port and the unnamed holder, and no command runs.
#[test]
#[ignore = "integration"]
fn test_trial_serve_fails_the_side_when_an_unnamed_process_holds_its_port() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  let marker = world.sandbox.root().join("command-ran");
  let touch = format!("touch '{}'", marker.display());
  let trial = world.spawn_serve_in_world_range(
    tree_root,
    &stub_release.join("charliebot-server"),
    &["sh", "-c", touch.as_str()],
  );

  let server_log = tree_root.join(format!("trial-{}", &world.commit[..12])).join("server-1.log");
  let port = wait_for_server_ready(&server_log);
  let mut holder = harness::spawn(
    harness::command(harness::built_binary("port-holder"), &world.env).arg(port.to_string()),
  );

  let output = trial.wait_with_output().expect("the trial ends");
  holder.kill().expect("the holder stops");
  holder.wait().expect("the holder ends");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  assert_eq!(run.code, 1, "{}", run.describe());
  assert!(run.stdout.contains("FAIL serve Startup"), "{}", run.describe());
  assert!(
    run.stdout.contains(&format!("CAUSE serve: port {port} is held by another process")),
    "{}",
    run.describe()
  );
  assert!(run.stdout.contains("a process this user cannot name"), "{}", run.describe());
  assert!(!run.stdout.contains("SERVE PASS Startup"), "{}", run.describe());
  assert!(
    !marker.exists(),
    "a command ran on a side whose port an unnamed process holds: {}",
    run.describe()
  );
  assert_eq!(fs::read_dir(tree_root).expect("the tree root").count(), 0, "{}", run.describe());
}

/// A serve trial whose listener closes between two reads of the port. The stub `ss` lists a listener on its first
/// call and no listener on the calls after it, so the listener is gone when the trial asks `ss -p` who holds it. A
/// closed listener holds nothing: the side neither fails nor names a process this user cannot name, and the trial
/// reads the port again. The stub server binds no port, so the trial would poll for its whole budget. The test stops
/// the trial once it has read the port past the closed listener: the first call lists the listener, the second asks
/// `ss -p`, and the third and fourth read the port again.
#[test]
#[ignore = "integration"]
fn test_trial_serve_reads_the_port_again_after_a_listener_closes_before_its_holder_is_named() {
  let _serial = TRIAL_RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
  let world = ServeWorld::new();
  let tree_root = world.tree_root();
  let stub_release = world.sandbox.dir("stub-release");
  symlink(harness::built_binary("serve-stub"), stub_release.join("charliebot-server"))
    .expect("the stub link");
  symlink(world.release.join("charliebot"), stub_release.join("charliebot")).expect("the CLI link");
  let calls = world.sandbox.dir("ss").join("calls");
  // The stub logs one line per call. Its first call lists a listener that no process of the trial holds.
  world.sandbox.stub(
    "ss",
    &format!(
      "[ -s '{0}' ] || echo 'LISTEN 0 4096 127.0.0.1:1 0.0.0.0:* ino:987654321'\necho call >> '{0}'\nexit 0\n",
      calls.display()
    ),
  );
  let mut command = harness::command("bash", &world.env);
  command
    .arg(world.repo.join("scripts/release/trial.sh"))
    .args(["--serve", "--in-caller-scope", "--tree-root"])
    .arg(tree_root)
    .arg(&world.commit)
    .arg(stub_release.join("charliebot-server"))
    .args(["--", "true"])
    .process_group(0)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
  let mut trial = harness::spawn(&mut command);

  let deadline = Instant::now() + Duration::from_secs(60);
  let mut ended = trial.try_wait().expect("the trial's status");
  while ended.is_none() && ss_calls(&calls) < 4 && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(20));
    ended = trial.try_wait().expect("the trial's status");
  }
  if ended.is_none() {
    // SAFETY: kill sends SIGKILL to the process group the trial leads, which this test created for it.
    unsafe { libc::kill(-(trial.id() as libc::pid_t), libc::SIGKILL) };
  }
  let output = trial.wait_with_output().expect("the trial's output");
  let run = Run {
    code: output.status.code().unwrap_or(-1),
    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
  };
  assert!(
    !run.stdout.contains("FAIL serve"),
    "the side failed on a listener that had closed: {}",
    run.describe()
  );
  assert!(
    ss_calls(&calls) >= 4,
    "the trial did not read the port again after the listener closed: {}",
    run.describe()
  );
}
