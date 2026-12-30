//! The setup-adjacent shell scripts, run for real against stub commands: the release selection they share
//! (`$CHARLIEBOT_RELEASES_DIR/current`) and the `charliebot` calls they make through it.

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use charliebot_shell_harness::{self as harness, Env, Run, Sandbox, copy_file, write_executable};

const RELEASE_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// A `charliebot` stand-in: it records every invocation's arguments, answers the two `config get` reads with
/// `$FAKE_HOME`, `config get accounts` with `$FAKE_ACCOUNTS` (an empty accounts document by default), and exits
/// `$FAKE_EXIT` for everything else.
const FAKE_CHARLIEBOT: &str = r#"printf '%s\n' "$*" >> "${RECORD:?}"
case " $* " in
  *" config get accounts "*)
    if [[ -n "${FAKE_ACCOUNTS:-}" ]]; then echo "$FAKE_ACCOUNTS"; else echo '{"antigravity":[]}'; fi
    exit "${FAKE_ACCOUNTS_EXIT:-0}"
    ;;
  *" config "*)
    echo "${FAKE_HOME:?}"
    exit 0
    ;;
esac
exit "${FAKE_EXIT:-0}"
"#;

/// The release root with one release holding the stub `charliebot`, and its `current` symlink.
fn install_release(sandbox: &Sandbox) -> PathBuf {
  let releases = sandbox.dir("releases");
  let release = releases.join(RELEASE_SHA);
  fs::create_dir_all(&release).expect("create the release directory");
  let binary = release.join("charliebot");
  write_executable(&binary, format!("#!/usr/bin/env bash\n{FAKE_CHARLIEBOT}"));
  symlink(RELEASE_SHA, releases.join("current")).expect("write the current release link");
  releases
}

/// The test environment: the release root, the recording and the home the stub answers with. A sandbox `HOME`
/// leaves every global skill directory untouched, and a system-only PATH holds no `claude`, so the sync's
/// discovery check skips itself.
fn script_environment(sandbox: &Sandbox, releases: &Path, record: &Path, fake_home: &Path) -> Env {
  let mut env = sandbox.env();
  env.remove("GIT_CONFIG_COUNT");
  env.remove("GIT_CONFIG_KEY_0");
  env.remove("GIT_CONFIG_VALUE_0");
  env.insert("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string());
  env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
  env.insert("RECORD".to_string(), record.display().to_string());
  env.insert("FAKE_HOME".to_string(), fake_home.display().to_string());
  env.insert("HOME".to_string(), sandbox.dir("sandbox-home").display().to_string());
  env.insert("XDG_RUNTIME_DIR".to_string(), sandbox.dir("runtime").display().to_string());
  env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
  env.insert(
    "PATH".to_string(),
    format!("{}:/usr/local/bin:/usr/bin:/bin", sandbox.bin().display()),
  );
  env
}

fn run_script(env: &Env, script: &str, args: &[&str]) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(harness::repo_root().join(script)).args(args);
  harness::run(&mut command)
}

fn recorded(record: &Path) -> Vec<String> {
  fs::read_to_string(record).unwrap_or_default().lines().map(String::from).collect()
}

// ---- the unit install: the commit's units, read from the commit object ----------------------------------------------

const COMMITTED_SLICE: &str = "[Slice]\nCPUWeight=100\n";
const CHECKOUT_SLICE: &str = "[Slice]\nCPUWeight=1\n";
const COMMITTED_SERVICE: &str =
  "[Service]\nExecStart=/bin/true @REPO_ROOT@/scripts/start-server.sh\n";

#[test]
#[ignore = "integration"]
fn install_units_installs_the_commits_units_with_the_repo_path_and_reloads_the_user_manager() {
  let sandbox = Sandbox::new();
  let repo = sandbox.dir("repo");
  let unit_dir = sandbox.dir("unit-dir");
  let calls = sandbox.root().join("systemctl.calls");
  let runtime = sandbox.dir("runtime");
  sandbox.stub("systemctl", "printf '%s\\n' \"$*\" >> \"$SYSTEMCTL_CALLS\"\n");
  let mut env = sandbox.env();
  env.insert("SYSTEMCTL_CALLS".to_string(), calls.display().to_string());
  env.insert("CHARLIEBOT_SYSTEMD_USER_DIR".to_string(), unit_dir.display().to_string());
  env.insert("XDG_RUNTIME_DIR".to_string(), runtime.display().to_string());
  env.insert("DBUS_SESSION_BUS_ADDRESS".to_string(), "disabled:".to_string());
  for (name, value) in [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_AUTHOR_NAME", "setup-test"),
    ("GIT_AUTHOR_EMAIL", "setup-test@example.invalid"),
    ("GIT_COMMITTER_NAME", "setup-test"),
    ("GIT_COMMITTER_EMAIL", "setup-test@example.invalid"),
  ] {
    env.insert(name.to_string(), value.to_string());
  }
  let git = |args: &[&str]| {
    let mut command = harness::command("git", &env);
    command.arg("-C").arg(&repo).args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    run.stdout.trim().to_string()
  };
  git(&["init", "-q", "-b", "main"]);
  fs::create_dir_all(repo.join("scripts/systemd")).expect("the unit directory");
  fs::write(repo.join("scripts/systemd/charliebot-agents.slice"), COMMITTED_SLICE)
    .expect("the committed unit");
  git(&["add", "scripts"]);
  git(&["commit", "-q", "-m", "the slice units"]);
  let old_commit = git(&["rev-parse", "HEAD"]);

  fs::write(repo.join("scripts/systemd/charliebot-boot.service"), COMMITTED_SERVICE)
    .expect("the committed service");
  git(&["add", "scripts"]);
  git(&["commit", "-q", "-m", "the units"]);
  let commit = git(&["rev-parse", "HEAD"]);
  // A checkout that edits the unit after the commit: the install must read the commit, not this file.
  fs::write(repo.join("scripts/systemd/charliebot-agents.slice"), CHECKOUT_SLICE)
    .expect("the edited unit");

  let mut command = harness::command("bash", &env);
  command.arg(harness::repo_root().join("scripts/install-slice-units.sh")).arg(&repo).arg(&commit);
  let run = harness::run(&mut command);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(
    fs::read_to_string(unit_dir.join("charliebot-agents.slice")).expect("the installed unit"),
    COMMITTED_SLICE
  );
  // The service names the install's checkout where the commit names @REPO_ROOT@.
  assert_eq!(
    fs::read_to_string(unit_dir.join("charliebot-boot.service")).expect("the installed service"),
    COMMITTED_SERVICE.replace("@REPO_ROOT@", &repo.display().to_string())
  );

  // A release predating service units still installs its slices successfully.
  let mut command = harness::command("bash", &env);
  command
    .arg(harness::repo_root().join("scripts/install-slice-units.sh"))
    .arg(&repo)
    .arg(&old_commit);
  let old_run = harness::run(&mut command);
  assert_eq!(old_run.code, 0, "{}", old_run.describe());
  assert_eq!(recorded(&calls), ["--user daemon-reload", "--user daemon-reload"]);
}

#[test]
#[ignore = "integration"]
fn the_rewritten_shell_entry_points_parse() {
  for script in [
    "scripts/setup.sh",
    "scripts/install-slice-units.sh",
    "scripts/systemd-user.sh",
    "scripts/preflight-charlie-code.sh",
    "scripts/sync-skills.sh",
    "dev/check-skills-host-leak.sh",
    "dev/stress-tests.sh",
  ] {
    let sandbox = Sandbox::new();
    let mut command = harness::command("bash", &sandbox.env());
    command.arg("-n").arg(harness::repo_root().join(script));
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{script}: {}", run.describe());
  }
}

/// An `ExecStart=` directive's arguments, parsed from a systemd unit with systemd's command-line quoting rules.
fn systemd_exec_start_args(unit_text: &str) -> Vec<String> {
  let mut in_exec = false;
  let mut raw = String::new();
  for line in unit_text.lines() {
    if !in_exec {
      if let Some(rest) = line.strip_prefix("ExecStart=") {
        in_exec = true;
        let trimmed = rest.strip_suffix('\\').unwrap_or(rest);
        raw.push_str(trimmed);
        if !rest.ends_with('\\') {
          break;
        }
      }
    } else {
      let trimmed = line.strip_suffix('\\').unwrap_or(line);
      raw.push(' ');
      raw.push_str(trimmed.trim_start());
      if !line.ends_with('\\') {
        break;
      }
    }
  }

  let mut words = Vec::new();
  let chars: Vec<char> = raw.chars().collect();
  let mut i = 0;
  while i < chars.len() {
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
      i += 1;
    }
    if i >= chars.len() {
      break;
    }
    let mut word = String::new();
    let mut quote: Option<char> = None;
    while i < chars.len() {
      let c = chars[i];
      match quote {
        None => {
          if c == ' ' || c == '\t' {
            break;
          } else if c == '\'' || c == '"' {
            quote = Some(c);
            i += 1;
          } else if c == '\\' && i + 1 < chars.len() {
            i += 1;
            word.push(chars[i]);
            i += 1;
          } else if c == '$' && i + 1 < chars.len() && chars[i + 1] == '$' {
            word.push('$');
            i += 2;
          } else {
            word.push(c);
            i += 1;
          }
        }
        Some('\'') => {
          if c == '\'' {
            quote = None;
            i += 1;
          } else if c == '\\'
            && i + 1 < chars.len()
            && (chars[i + 1] == '\'' || chars[i + 1] == '\\')
          {
            word.push(chars[i + 1]);
            i += 2;
          } else if c == '$' && i + 1 < chars.len() && chars[i + 1] == '$' {
            word.push('$');
            i += 2;
          } else {
            word.push(c);
            i += 1;
          }
        }
        Some('"') => {
          if c == '"' {
            quote = None;
            i += 1;
          } else if c == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            match next {
              '"' | '\\' => word.push(next),
              'n' => word.push('\n'),
              't' => word.push('\t'),
              's' => word.push(' '),
              _ => word.push(next),
            }
            i += 2;
          } else if c == '$' && i + 1 < chars.len() && chars[i + 1] == '$' {
            word.push('$');
            i += 2;
          } else {
            word.push(c);
            i += 1;
          }
        }
        _ => unreachable!(),
      }
    }
    words.push(word);
  }
  words
}

#[test]
#[ignore = "integration"]
fn the_boot_start_types_the_launcher_on_check_exit_0_and_4_only() {
  let unit_path = harness::repo_root().join("scripts/systemd/charliebot-boot.service");
  let unit_text = fs::read_to_string(&unit_path).expect("the boot service unit");
  let args = systemd_exec_start_args(&unit_text);
  assert_eq!(args.first().map(String::as_str), Some("/bin/bash"));
  assert_eq!(args.get(1).map(String::as_str), Some("-c"));
  let script = args.get(2).expect("the script argument to bash -c");

  for (check_exit, unit_exit) in [(0, 0), (4, 0), (1, 1)] {
    let sandbox = Sandbox::new();
    let record = sandbox.root().join("tmux.record");
    let clone = sandbox.dir("clone");
    fs::create_dir_all(clone.join("scripts")).expect("the clone's scripts");
    write_executable(&clone.join("scripts/start-server.sh"), "#!/bin/sh\n");
    let release = sandbox.dir("releases/current");
    // The one call of the CLI is the home's config read, whose first line is the port.
    write_executable(&release.join("charliebot"), "#!/bin/sh\necho 8000\n");
    write_executable(&release.join("charliebot-server"), "#!/bin/sh\nexit \"$CHECK_EXIT\"\n");
    sandbox.stub("ss", "exit 0\n");
    // No session exists yet, and the new one answers with its pane.
    sandbox.stub(
      "tmux",
      "case \"$1\" in\n  has-session) exit 1 ;;\n  new-session) echo %1 ;;\n  *) printf '%s\\n' \"$*\" >> \"$RECORD\" ;;\nesac\n",
    );
    let releases = sandbox.root().join("releases");
    let mut env = script_environment(&sandbox, &releases, &record, &sandbox.dir("home"));
    env.insert("CHARLIEBOT_HOME".to_string(), sandbox.dir("home").display().to_string());
    env.insert("CHECK_EXIT".to_string(), check_exit.to_string());
    let mut command = harness::command("bash", &env);
    command.args(["-c", &script.replace("@REPO_ROOT@", &clone.display().to_string())]);
    let run = harness::run(&mut command);

    assert_eq!(run.code, unit_exit, "check exit {check_exit}: {}", run.describe());
    let typed = recorded(&record);
    assert_eq!(
      typed
        .iter()
        .any(|call| call.starts_with("send-keys") && call.contains("./scripts/start-server.sh")),
      unit_exit == 0,
      "check exit {check_exit}: {typed:?}"
    );
  }
}

#[test]
#[ignore = "integration"]
fn a_script_without_a_current_release_exits_1_and_names_the_path() {
  for (script, args) in [
    ("scripts/setup.sh", vec![]),
    ("scripts/preflight-charlie-code.sh", vec!["synthetic-cc"]),
    ("scripts/sync-skills.sh", vec![]),
  ] {
    let sandbox = Sandbox::new();
    let releases = sandbox.dir("releases"); // no release, no current
    let mut env = sandbox.env();
    env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
    let run = run_script(&env, script, &args);

    assert_eq!(run.code, 1, "{script}: {}", run.describe());
    assert!(
      run.stderr.contains(&releases.join("current").display().to_string()),
      "{script}: {}",
      run.stderr
    );
  }
}

/// A scratch git checkout holding `scripts/` and `dev/git-hooks/` so `setup.sh` tests never mutate the live repo.
fn scratch_setup_repo(sandbox: &Sandbox, env: &Env) -> PathBuf {
  let repo = sandbox.dir("setup-repo");
  let src = harness::repo_root();
  for rel in [
    "scripts/home-paths.sh",
    "scripts/setup.sh",
    "scripts/sync-skills.sh",
    "scripts/install-slice-units.sh",
    "scripts/systemd-user.sh",
    "scripts/systemd/charliebot-agents.slice",
    "scripts/systemd/charliebot.slice",
    "scripts/systemd/charliebot-boot.service",
    "dev/git-hooks/pre-commit",
    "dev/git-hooks/commit-msg",
    "dev/git-hooks/pre-push",
  ] {
    let dst = repo.join(rel);
    fs::create_dir_all(dst.parent().expect("relative path has parent")).expect("create parent");
    copy_file(&src.join(rel), &dst);
  }
  fs::create_dir_all(repo.join("skills/demo")).expect("create skills dir");
  fs::write(repo.join("skills/demo/SKILL.md"), "---\nname: demo\ndescription: demo\n---\n")
    .expect("write skill");
  let git = |args: &[&str]| {
    let mut command = harness::command("git", env);
    command.arg("-C").arg(&repo).args(args);
    let run = harness::run(&mut command);
    assert_eq!(run.code, 0, "{}", run.describe());
    run.stdout.trim().to_string()
  };
  git(&["init", "-q", "-b", "main"]);
  git(&["config", "user.name", "setup-test"]);
  git(&["config", "user.email", "setup-test@example.invalid"]);
  git(&["add", "scripts", "dev", "skills"]);
  git(&["commit", "-q", "-m", "initial setup files"]);
  repo
}

fn run_repo_script(env: &Env, repo: &Path, script: &str, args: &[&str]) -> Run {
  let mut command = harness::command("bash", env);
  command.arg(repo.join(script)).args(args);
  harness::run(&mut command)
}

#[test]
#[ignore = "integration"]
fn setup_sh_runs_the_release_cli_dry_run() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  sandbox.stub("systemctl", "exit 0\n");
  let env = script_environment(&sandbox, &releases, &record, &fake_home);
  let repo = scratch_setup_repo(&sandbox, &env);
  let run = run_repo_script(&env, &repo, "scripts/setup.sh", &["--dry-run"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let expected_hooks = repo.join("dev/git-hooks");
  assert!(
    run.stdout.contains(&format!(
      "git -C {} config core.hooksPath {}",
      repo.display(),
      expected_hooks.display()
    )),
    "{}",
    run.stdout
  );
  let mut check = harness::command("git", &env);
  check.arg("-C").arg(&repo).args(["config", "--get", "core.hooksPath"]);
  assert_ne!(harness::run(&mut check).code, 0, "dry run must not write core.hooksPath");
  let calls = recorded(&record);
  assert!(
    calls.contains(&"setup --dry-run".to_string()),
    "the release CLI did not run setup --dry-run: {calls:?}"
  );
  assert!(
    !calls.contains(&"setup".to_string()),
    "the dry run must not run the real setup: {calls:?}"
  );
  assert!(calls.contains(&"config get charliebot_home".to_string()), "{calls:?}");
  assert!(run.stdout.contains("==> Syncing skills"), "{}", run.stdout);
  assert!(run.stdout.contains("Setup complete."), "{}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn setup_sh_pins_absolute_hooks_path_and_validates_hooks() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  sandbox.stub("systemctl", "exit 0\n");
  let mut env = script_environment(&sandbox, &releases, &record, &fake_home);
  env.insert(
    "CHARLIEBOT_SYSTEMD_USER_DIR".to_string(),
    sandbox.dir("unit-dir").display().to_string(),
  );
  let repo = scratch_setup_repo(&sandbox, &env);
  let run = run_repo_script(&env, &repo, "scripts/setup.sh", &[]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let mut check = harness::command("git", &env);
  check.arg("-C").arg(&repo).args(["config", "--get", "core.hooksPath"]);
  let configured = harness::run(&mut check);
  assert_eq!(configured.code, 0, "{}", configured.describe());
  assert_eq!(configured.stdout.trim(), repo.join("dev/git-hooks").display().to_string());

  let pre_push = repo.join("dev/git-hooks/pre-push");
  fs::set_permissions(&pre_push, Permissions::from_mode(0o644)).expect("strip execute bit");
  let refused = run_repo_script(&env, &repo, "scripts/setup.sh", &[]);
  assert_ne!(refused.code, 0, "{}", refused.describe());
  assert!(refused.stderr.contains("pre-push"), "{}", refused.stderr);
}

#[test]
#[ignore = "integration"]
fn setup_sh_propagates_a_failing_setup_call() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  sandbox.stub("systemctl", "exit 0\n");
  let mut env = script_environment(&sandbox, &releases, &record, &fake_home);
  env.insert(
    "CHARLIEBOT_SYSTEMD_USER_DIR".to_string(),
    sandbox.dir("unit-dir").display().to_string(),
  );
  let repo = scratch_setup_repo(&sandbox, &env);
  env.insert("FAKE_EXIT".to_string(), "3".to_string());
  let run = run_repo_script(&env, &repo, "scripts/setup.sh", &[]);

  assert_eq!(run.code, 3, "{}", run.describe());
  assert!(recorded(&record).contains(&"setup".to_string()), "{:?}", recorded(&record));
  assert!(!run.stdout.contains("Setup complete."), "{}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn preflight_charlie_code_sh_execs_the_release_cli_with_the_option_id() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  let env = script_environment(&sandbox, &releases, &record, &fake_home);
  let run = run_script(&env, "scripts/preflight-charlie-code.sh", &["synthetic-cc"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert_eq!(recorded(&record), ["preflight-charlie-code synthetic-cc"]);
}

#[test]
#[ignore = "integration"]
fn preflight_charlie_code_sh_keeps_its_usage_exit_code() {
  let sandbox = Sandbox::new();
  let releases = sandbox.dir("releases");
  let mut env = sandbox.env();
  env.insert("CHARLIEBOT_RELEASES_DIR".to_string(), releases.display().to_string());
  let run = run_script(&env, "scripts/preflight-charlie-code.sh", &[]);

  assert_eq!(run.code, 2, "{}", run.describe());
  assert!(run.stderr.contains("Usage:"), "{}", run.stderr);
}

#[test]
#[ignore = "integration"]
fn sync_skills_sh_reads_both_homes_through_the_release_cli() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  let env = script_environment(&sandbox, &releases, &record, &fake_home);
  let run = run_script(&env, "scripts/sync-skills.sh", &["-n"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = recorded(&record);
  assert!(
    calls.contains(&"config get charliebot_home".to_string())
      && calls.contains(&"config get default_charliebot_home".to_string()),
    "{calls:?}"
  );
  // The dry run syncs into the home the CLI answered with and skips the discovery probe.
  assert!(run.stdout.contains("[dry-run]"), "{}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn sync_skills_sh_syncs_each_accounts_antigravity_login_dir() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  let mut env = script_environment(&sandbox, &releases, &record, &fake_home);
  // Both home reads answer the same path, so the sync takes the default-home branch that owns the shared targets.
  let gemini_two = std::path::PathBuf::from(&env["HOME"]).join("gemini-two");
  env.insert(
    "FAKE_ACCOUNTS".to_string(),
    r#"{"antigravity":[{"label":"second","config_dir":"~/gemini-two"}]}"#.into(),
  );
  let run = run_script(&env, "scripts/sync-skills.sh", &["-n"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  let calls = recorded(&record);
  assert!(calls.contains(&"config get accounts".to_string()), "{calls:?}");
  let extra = format!("{}/antigravity-cli/skills", gemini_two.display());
  assert!(run.stdout.contains(&format!("=== Syncing to {extra} ===")), "{}", run.stdout);
  // The default login's own root is still a target beside the extra login's.
  assert!(run.stdout.contains(".gemini/antigravity-cli/skills"), "{}", run.stdout);
}

#[test]
#[ignore = "integration"]
fn sync_skills_sh_takes_no_extra_target_when_accounts_antigravity_is_empty() {
  let sandbox = Sandbox::new();
  let record = sandbox.root().join("charliebot.record");
  let fake_home = sandbox.dir("home");
  let releases = install_release(&sandbox);
  let mut env = script_environment(&sandbox, &releases, &record, &fake_home);
  let run = run_script(&env, "scripts/sync-skills.sh", &["-n"]);

  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(!run.stderr.contains("accounts.antigravity"), "{}", run.stderr);
  // The default fake answers an empty antigravity list: only the four default-home targets sync.
  assert_eq!(run.stdout.matches("=== Syncing to ").count(), 4, "{}", run.stdout);

  env.insert("FAKE_ACCOUNTS_EXIT".into(), "1".into());
  let run = run_script(&env, "scripts/sync-skills.sh", &["-n"]);
  assert_eq!(run.code, 0, "{}", run.describe());
  assert!(run.stderr.contains("accounts.antigravity"), "{}", run.stderr);
  assert_eq!(run.stdout.matches("=== Syncing to ").count(), 4, "{}", run.stdout);
}
