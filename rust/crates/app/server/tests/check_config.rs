use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use charliebot_core::server_flags::CHECK_CONFIG_LACKING_EXIT;
use charliebot_shell_harness::copy_file;
use nix::fcntl::{Flock, FlockArg};

fn prepare_server_bin_dir(root: &Path, with_cli: bool) -> PathBuf {
  let directory = root.join("server-bin");
  fs::create_dir_all(&directory).unwrap();
  let server = directory.join("charliebot-server");
  copy_file(Path::new(env!("CARGO_BIN_EXE_charliebot-server")), &server);
  if with_cli {
    write_fake_cli(&directory);
  }
  directory
}

/// The cron task that names the `run_log_compaction` handler, disabled as the live home holds it. The config check
/// requires a cron file to name each handler that a package declares must be scheduled.
fn write_run_log_compaction_task(home: &Path) {
  fs::create_dir_all(home.join("config.d/cron.d")).unwrap();
  fs::write(
    home.join("config.d/cron.d/run-log-compaction.yaml"),
    "cron: 43 2 * * *\ntimezone: America/Los_Angeles\nhandler: run_log_compaction\nenabled: false\n",
  )
  .unwrap();
}

fn write_fake_cli(directory: &Path) {
  let cli = directory.join("charliebot");
  fs::write(&cli, "test fixture; this file is not run\n").unwrap();
  let mut permissions = fs::metadata(&cli).unwrap().permissions();
  permissions.set_mode(0o755);
  fs::set_permissions(&cli, permissions).unwrap();
}

fn server_command(
  home: &Path,
  args: &[&str],
  include_repo_root: bool,
  server_bin_dir: &Path,
) -> Command {
  let synthetic_root = home.parent().expect("the synthetic home has a parent");
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let mut command = Command::new(server_bin_dir.join("charliebot-server"));
  command
    .args(args)
    .current_dir(&repo_root)
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", synthetic_root)
    .env("CHARLIEBOT_HOME", home);
  if include_repo_root {
    command.env("CHARLIEBOT_REPO_ROOT", repo_root);
  }
  command
}

fn run_server(
  home: &Path,
  args: &[&str],
  include_repo_root: bool,
  server_bin_dir: &Path,
) -> Output {
  server_command(home, args, include_repo_root, server_bin_dir)
    .output()
    .expect("the server process starts")
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
  fn visit(
    root: &Path,
    directory: &Path,
    snapshot: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
  ) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
      let entry = entry?;
      let path = entry.path();
      let relative =
        path.strip_prefix(root).expect("the entry is under the snapshot root").to_path_buf();
      if entry.file_type()?.is_dir() {
        snapshot.insert(relative, None);
        visit(root, &path, snapshot)?;
      } else {
        snapshot.insert(relative, Some(fs::read(path)?));
      }
    }
    Ok(())
  }

  let mut snapshot = BTreeMap::new();
  visit(root, root, &mut snapshot).expect("the synthetic home can be read");
  snapshot
}

#[test]
#[ignore = "integration"]
fn check_config_is_read_only_and_does_not_take_the_home_writer_fence() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), false);
  fs::create_dir_all(home.join("state")).unwrap();
  fs::write(
    home.join("config.yaml"),
    "server:\n  enable_local_work_guard: false\nbackends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n",
  )
  .unwrap();
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);

  let lock_file = OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .open(home.join("state/home_writer.lock"))
    .unwrap();
  let home_fence = Flock::lock(lock_file, FlockArg::LockExclusiveNonblock).unwrap();
  let before = snapshot_tree(&home);
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(1));
  let expected_cli = server_bin_dir.join("charliebot");
  assert!(
    String::from_utf8_lossy(&output.stderr).contains(&expected_cli.display().to_string()),
    "{}",
    String::from_utf8_lossy(&output.stderr)
  );
  write_fake_cli(&server_bin_dir);
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");
  assert_eq!(snapshot_tree(&home), before);

  fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\nunknown_check_key: true\n",
  )
  .unwrap();
  let before = snapshot_tree(&home);
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(1));
  assert!(String::from_utf8_lossy(&output.stderr).contains("unknown_check_key"));
  assert_eq!(snapshot_tree(&home), before);

  // A retired backends key refuses the load, and the error names the key.
  for (key, retired) in [
    ("backends.pool", "  pool: [claude-synthetic]\n"),
    ("backends.auto", "  auto:\n    label: Auto\n    members: [claude-synthetic]\n"),
  ] {
    fs::write(
      home.join("config.yaml"),
      format!("backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n{retired}"),
    )
    .unwrap();
    let before = snapshot_tree(&home);
    let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(&format!("{key}:")), "{stderr}");
    assert_eq!(snapshot_tree(&home), before);
  }

  // A config with no new-session target refuses the start, and the error names the key.
  fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n",
  )
  .unwrap();
  let before = snapshot_tree(&home);
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{stderr}");
  assert!(stderr.contains("backends.calls.new_session"), "{stderr}");
  assert_eq!(snapshot_tree(&home), before);

  fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n",
  )
  .unwrap();
  let before = snapshot_tree(&home);
  let output = run_server(&home, &["--check-config"], false, &server_bin_dir);
  assert_eq!(output.status.code(), Some(1));
  assert!(String::from_utf8_lossy(&output.stderr).contains("CHARLIEBOT_REPO_ROOT"));
  assert_eq!(snapshot_tree(&home), before);

  let before = snapshot_tree(&home);
  let output = run_server(&home, &["--unknown"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(2));
  assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: charliebot-server"));
  assert_eq!(snapshot_tree(&home), before);
  drop(home_fence);
}

/// A `voice.talk` block that an older release wrote loads in both file formats, and one line names its keys. Every
/// value is valid JSON and Starlark, so one block text serves `config.yaml` and `config.star`.
#[test]
#[ignore = "integration"]
fn check_config_loads_an_older_talk_block_and_names_its_keys_to_remove() {
  const OLD: &str = r#""model": "synthetic-live", "endpoint": "https://synthetic.invalid/v1beta",
    "credential": "absent.api_key", "use_relay": True, "session": "s-1", "speech_model": "synthetic-speech""#;
  const TRIAL: &str = r#""trial": {"session": "s-2", "model": "synthetic-live",
    "endpoint": "wss://synthetic.invalid/live", "credential": "gemini.api_key",
    "enable_speaker_gate": True}"#;
  const KEYS: &str = "remove the unread keys voice.talk.credential, voice.talk.endpoint, voice.talk.model, \
    voice.talk.session, voice.talk.speech_model, voice.talk.use_relay";
  const NEEDS: &str = "Talk needs voice.talk.trial with session, model, endpoint and credential";
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::create_dir_all(&home).unwrap();
  fs::write(home.join("credentials.yaml"), "gemini:\n  api_key: synthetic-key\n").unwrap();
  write_run_log_compaction_task(&home);

  let incomplete = TRIAL.replace(r#""model": "synthetic-live","#, "");
  let absent = TRIAL.replace("gemini.api_key", "absent.api_key");
  for file in ["config.yaml", "config.star"] {
    let check = |talk: &str| {
      let mut text = format!(
        r#"{{"server": {{"enable_local_work_guard": False}},
          "backends": {{"options": [{{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude",
            "model": "claude-fable-5-1"}}], "calls": {{"new_session": "claude-synthetic"}}}},
          "voice": {{"talk": {{{talk}}}}}}}"#
      );
      if file == "config.yaml" {
        text = text.replace("False", "false").replace("True", "true");
      }
      fs::write(home.join(file), text).unwrap();
      let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
      let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
      let notices: Vec<String> =
        stderr.lines().filter(|line| line.contains("unread keys")).map(str::to_string).collect();
      (output.status.code(), notices, stderr)
    };

    let (code, notices, stderr) = check(OLD);
    assert_eq!(code, Some(0), "{file}: {stderr}");
    assert_eq!(notices, [format!("charliebot-server: {file}: {KEYS}; {NEEDS}")], "{stderr}");

    let (code, notices, stderr) = check(&format!("{OLD}, {TRIAL}"));
    assert_eq!(code, Some(0), "{file}: {stderr}");
    assert_eq!(notices, [format!("charliebot-server: {file}: {KEYS}")], "{stderr}");

    let (code, notices, stderr) = check(TRIAL);
    assert_eq!(code, Some(0), "{file}: {stderr}");
    assert!(notices.is_empty(), "{stderr}");

    let (code, _, stderr) = check(&incomplete);
    assert_ne!(code, Some(0), "{file}: {stderr}");
    assert!(stderr.contains("voice.talk.trial.model"), "{stderr}");

    let (code, _, stderr) = check(&absent);
    assert_ne!(code, Some(0), "{file}: {stderr}");
    assert!(stderr.contains("voice.talk.trial.credential"), "{stderr}");
    fs::remove_file(home.join(file)).unwrap();
  }
}

/// The launcher runs the check while no server answers, so the check must not read sessions: a v1 session and a
/// metadata path that cannot be read as a file both pass it.
#[test]
#[ignore = "integration"]
fn check_config_opens_no_session() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(home.join("sessions/legacy")).unwrap();
  fs::write(home.join("sessions/legacy/metadata.json"), r#"{"id":"legacy"}"#).unwrap();
  fs::create_dir_all(home.join("sessions/unreadable/metadata.json")).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  fs::write(home.join("config.yaml"), LIVE_BACKENDS).unwrap();

  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
#[ignore = "integration"]
fn the_local_work_guard_starts_on_a_home_without_a_runner_section() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  // The live config's keys: no `remote_run:` section and no guard switch, so the guard runs on its default.
  let backends = "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n";
  fs::write(home.join("config.yaml"), backends).unwrap();

  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
}

/// The live host config's backends in the released form: every pool names option ids, and the billing of a member
/// sits on its `backends.options` entry.
const LIVE_BACKENDS: &str = r#"backends:
  routing:
    command: [charliebot, router]
  pools:
  - id: auto
    label: Auto
    members: [claude-opus-5, devin-swe2-flash, claude-code-gemini-4-argon, codex-gpt-sol, claude-code-glm53-flash]
  - id: light
    label: Light
    members: [claude-code-deepseek-flash, claude-haiku, claude-code-glm53-flash]
  - id: implement
    label: Implement
    members: [claude-code-deepseek-flash, claude-code-glm53-flash, claude-haiku]
  - id: review
    label: Review
    members: [claude-code-kimi-k3.1-pro, claude-code-glm53, claude-code-gemini-4-argon]
  - id: verify
    label: Verify
    members: [claude-code-gemini-3.8-flash, claude-code-deepseek-flash, claude-code-glm53-flash]
  - id: cold-read
    label: Cold read
    members: [claude-haiku, claude-code-gemini-3.8-flash, claude-code-deepseek-flash]
  calls:
    worker: implement
    improve: implement
    verify: verify
    review: review
    cold_read: cold-read
    probe: cold-read
    autoname: light
    triage: light
    thread: auto
    new_session: claude-opus-5
  options:
    - {id: claude-opus-5, label: Opus 5, type: cc-claude, model: claude-opus-5-5, billing: subscription}
    - {id: devin-swe2-flash, label: Devin SWE 2 Flash, type: devin, model: swe-2-flash, billing: subscription}
    - {id: claude-code-gemini-4-argon, label: Gemini 4 Argon, type: cc-claude, model: gemini-4-argon, billing: payg}
    - {id: codex-gpt-sol, label: GPT Sol, type: codex, model: gpt-sol, billing: payg}
    - {id: claude-code-glm53-flash, label: GLM 5.3 Flash, type: cc-claude, model: glm-5.3-flash, billing: payg}
    - {id: claude-code-deepseek-flash, label: DeepSeek Flash, type: cc-claude, billing: payg, model: deepseek-flash}
    - {id: claude-haiku, label: Haiku, type: cc-claude, billing: payg, model: claude-haiku-5-5}
    - {id: claude-code-kimi-k3.1-pro, label: Kimi K3.1 Pro, type: cc-claude, billing: payg, model: kimi-k3.1-pro}
    - {id: claude-code-glm53, label: GLM 5.3, type: cc-claude, billing: payg, model: glm-5.3}
    - {id: claude-code-gemini-3.8-flash, label: Gemini 3.8 Flash, type: cc-claude, billing: payg, model: gemini-3.8-flash}
"#;

#[test]
#[ignore = "integration"]
fn the_live_option_form_passes_check_config_on_this_release() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  fs::write(home.join("config.yaml"), LIVE_BACKENDS).unwrap();

  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");
}

#[test]
#[ignore = "integration"]
fn check_config_refuses_a_home_that_lost_its_run_log_compaction_task() {
  // JSON is both YAML and Starlark, so one text serves both files.
  let config = r#"{"backends": {"options": [{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude",
    "model": "claude-fable-5-1"}], "calls": {"new_session": "claude-synthetic"}}}"#;
  for file in ["config.yaml", "config.star"] {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
    fs::write(home.join("credentials.yaml"), "").unwrap();
    fs::write(home.join(file), config).unwrap();
    // An earlier start named the handler, so the instance had its task and no cron file names it now.
    let record = charliebot_core::home::cron_handlers_seen_path(&home);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(&record, serde_json::to_string(&["run_log_compaction"]).unwrap()).unwrap();

    let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{file}: {stderr}");
    assert!(stderr.contains("`run_log_compaction`"), "the refusal names the handler: {stderr}");
  }
}

#[test]
#[ignore = "integration"]
fn check_config_accepts_a_home_that_never_had_run_log_compaction_task() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  fs::write(home.join("config.yaml"), LIVE_BACKENDS).unwrap();

  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");
}

#[test]
#[ignore = "integration"]
fn a_mapping_pool_member_fails_check_config_through_the_ordinary_member_error() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      model: \
     claude-fable-5-1\n      billing: subscription\n  pools:\n    - id: auto\n      label: Auto\n      \
     members:\n      - {backend: claude-synthetic, billing: subscription}\n",
  )
  .unwrap();

  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{stderr}");
  // One line: the ordinary members-list error, with no second case named for the mapping form.
  let lines: Vec<&str> = stderr.trim_end().lines().collect();
  assert_eq!(lines.len(), 1, "{stderr}");
  assert!(
    lines[0].contains("backends.pools[0].members[0]")
      && lines[0].contains("a pool member is a backends.options id, got a mapping"),
    "{stderr}"
  );
}

/// The check-config home's backends with the visibility field: one option and one pool hidden from the
/// web pickers, the rest left at the default.
const VISIBILITY_BACKENDS: &str = r#"backends:
  options:
    - {id: claude-synthetic, label: Synthetic, type: cc-claude, model: claude-fable-5-1, billing: subscription, visible: false}
    - {id: codex-synthetic, label: Codex, type: codex, billing: payg, model: codex-synthetic}
  pools:
    - id: auto
      label: Auto
      visible: false
      members: [claude-synthetic]
  calls:
    new_session: claude-synthetic
"#;

#[test]
#[ignore = "integration"]
fn check_config_accepts_the_visibility_field_and_refuses_a_non_boolean() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);

  fs::write(home.join("config.yaml"), VISIBILITY_BACKENDS).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");

  fs::write(
    home.join("config.yaml"),
    VISIBILITY_BACKENDS.replace(
      "billing: subscription, visible: false",
      "billing: subscription, visible: certainly",
    ),
  )
  .unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{stderr}");
  assert!(
    stderr.contains("backends.options[0].visible") && stderr.contains("expected a boolean"),
    "{stderr}"
  );
}

#[test]
#[ignore = "integration"]
fn check_config_asks_a_config_star_for_its_credentials_and_programs() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  // JSON is both YAML and Starlark, so one text serves both files.
  let config = r#"{"backends": {"options": [{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude",
    "model": "claude-fable-5-1"}, {"id": "claude-upstream", "label": "Upstream", "type": "cc-anthropic-compatible",
    "model": "synthetic-model", "api_base": "http://localhost:1/api", "context_window": 100000, "credential": "upstream"}],
    "calls": {"new_session": "claude-synthetic"}},
    "publish": {"command": ["synthetic-missing-program"]}}"#;

  fs::write(home.join("config.yaml"), config).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));

  fs::write(home.join("config.star"), config).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(i32::from(CHECK_CONFIG_LACKING_EXIT)), "{stderr}");
  assert!(stderr.contains("backends.options[1].credential: credentials.upstream"), "{stderr}");
  assert!(stderr.contains("publish.command[0]: program \"synthetic-missing-program\""), "{stderr}");
}

/// The launcher starts a server on this one exit code, so no other fault may take it.
#[test]
#[ignore = "integration"]
fn check_config_gives_its_own_exit_code_to_a_home_that_only_lacks_what_it_names() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  let backends = r#""backends": {"options": [{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude",
    "model": "claude-fable-5-1"}], "calls": {"new_session": "claude-synthetic"}}"#;
  let publish = r#""publish": {"command": ["synthetic-missing-program"]}"#;
  let lacking = i32::from(CHECK_CONFIG_LACKING_EXIT);
  for (rest, code) in [
    (publish.to_string(), lacking),
    // A value that `config.proto` refuses.
    (format!(r#"{publish}, "server": {{"port": "not-a-port"}}"#), 1),
    (format!(r#"{publish}, "unknown_check_key": true"#), 1),
    (format!(r#"{publish}, "github": {{"user_token_command": "'unclosed"}}"#), 1),
  ] {
    fs::write(home.join("config.star"), format!("{{{backends}, {rest}}}")).unwrap();
    let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{rest}: {stderr}");
  }
  // A value that a startup check refuses: no `backends.calls.new_session`.
  let no_target = backends.replace(r#", "calls": {"new_session": "claude-synthetic"}"#, "");
  fs::write(home.join("config.star"), format!("{{{no_target}, {publish}}}")).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(1), "{stderr}");
  assert!(stderr.contains("backends.calls.new_session"), "{stderr}");
}

/// The voice menu shows an entry without its key as a disabled row, so only the default entry's key is asked for.
#[test]
#[ignore = "integration"]
fn check_config_asks_a_config_star_for_the_key_of_the_default_voice_backend_only() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  let server_bin_dir = prepare_server_bin_dir(temporary.path(), true);
  fs::write(home.join("credentials.yaml"), "gemini:\n  api_key: synthetic-value\n").unwrap();
  write_run_log_compaction_task(&home);
  let config = r#"{"backends": {"options": [{"id": "claude-synthetic", "label": "Synthetic", "type": "cc-claude",
    "model": "claude-fable-5-1"}], "calls": {"new_session": "claude-synthetic"}},
    "voice": {"default_backend": "gemini", "backends": {
      "gemini": {"label": "Gemini", "model": "synthetic-live", "endpoint": "wss://synthetic.invalid/gemini",
        "credential": "gemini.api_key"},
      "muse": {"label": "Muse", "model": "synthetic-muse", "endpoint": "wss://synthetic.invalid/muse",
        "credential": "meta.model_api_key"}}}}"#;

  fs::write(home.join("config.star"), config).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");

  let muse_default =
    config.replace(r#""default_backend": "gemini""#, r#""default_backend": "muse""#);
  fs::write(home.join("config.star"), muse_default).unwrap();
  let output = run_server(&home, &["--check-config"], true, &server_bin_dir);
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert_eq!(output.status.code(), Some(i32::from(CHECK_CONFIG_LACKING_EXIT)), "{stderr}");
  assert!(stderr.contains("voice.backends.muse.credential: credentials.meta"), "{stderr}");
}

/// A check-config command whose launch path, `argv[0]`, the test chooses.
fn release_server_command(server: &Path, argv0: &OsStr, temporary: &Path) -> Command {
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let mut command = Command::new(server);
  command.arg0(argv0);
  command
    .args(["--check-config"])
    .current_dir(&repo_root)
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", temporary)
    .env("CHARLIEBOT_HOME", temporary.join("home"))
    .env("CHARLIEBOT_REPO_ROOT", &repo_root);
  command
}

/// The server takes its agent PATH entry from the launch path, `argv[0]`, not from the symlink-resolved executable:
/// started through the `current` link, a later release switch moves the entry to the release that serves. The launch
/// directory is what the agent environment checks, and a bare command name determines no launch path: the server
/// refuses with the named input instead of falling back to the resolved path.
#[test]
#[ignore = "integration"]
fn check_config_runs_through_a_release_link_and_takes_the_agent_path_entry_from_argv0() {
  let temporary = tempfile::tempdir().unwrap();
  let home = temporary.path().join("home");
  fs::create_dir_all(&home).unwrap();
  fs::write(home.join("credentials.yaml"), "").unwrap();
  write_run_log_compaction_task(&home);
  fs::write(
    home.join("config.yaml"),
    "backends:\n  options:\n    - id: claude-synthetic\n      label: Synthetic\n      type: cc-claude\n      billing: payg\n      model: claude-fable-5-1\n  calls:\n    new_session: claude-synthetic\n",
  )
  .unwrap();
  let releases = temporary.path().join("releases");
  let release = releases.join("0e876cb17");
  fs::create_dir_all(&release).unwrap();
  let server = release.join("charliebot-server");
  copy_file(Path::new(env!("CARGO_BIN_EXE_charliebot-server")), &server);
  write_fake_cli(&release);
  let current = releases.join("current");
  std::os::unix::fs::symlink(&release, &current).unwrap();

  let output = release_server_command(
    &server,
    current.join("charliebot-server").as_os_str(),
    temporary.path(),
  )
  .output()
  .unwrap();
  assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(output.stdout, b"config ok\n");

  // Without a CLI in the release, the refusal names the path through the link: the launch directory, not the
  // resolved release directory, is what the agent environment checks.
  fs::remove_file(release.join("charliebot")).unwrap();
  let output = release_server_command(
    &server,
    current.join("charliebot-server").as_os_str(),
    temporary.path(),
  )
  .output()
  .unwrap();
  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  let through_link = current.join("charliebot");
  let resolved = release.join("charliebot");
  assert!(stderr.contains(&through_link.display().to_string()), "{stderr}");
  assert!(!stderr.contains(&resolved.display().to_string()), "{stderr}");

  let output = release_server_command(&server, OsStr::new("charliebot-server"), temporary.path())
    .output()
    .unwrap();
  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("cannot determine the server launch path"), "{stderr}");
  assert!(stderr.contains("charliebot-server"), "{stderr}");
}
