use std::process::{Command, Output};

use charliebot_shell_harness::write_executable;
use tempfile::TempDir;

use super::*;

mod gate;
mod listen;
mod outbound;
mod verdict;

/// The wrapper script of this checkout, as the tests run it for real.
fn script() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../").join(WRAPPER_REPO_DIR).join("gh")
}

fn env_with(pairs: &[(&str, String)]) -> Env {
  pairs.iter().map(|(name, value)| (name.to_string(), value.clone())).collect()
}

// --- spawn check ---

#[test]
fn spawn_check_passes_when_path_resolves_the_wrapper() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  fs::create_dir(&wrapper_dir).unwrap();
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", format!("{}:/bin", wrapper_dir.display())),
  ]);

  require_gh_wrapper(&mut env).unwrap();
}

/// A backend that prepends a directory holding another `gh` (the personal `~/.local/bin`) must not win. The wrapper
/// directory goes back to the front, and the other entries keep their order.
#[test]
fn spawn_check_moves_the_wrapper_directory_back_to_the_front() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  let other_dir = root.path().join("other");
  fs::create_dir(&wrapper_dir).unwrap();
  fs::create_dir(&other_dir).unwrap();
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  write_executable(&other_dir.join("gh"), "#!/bin/sh\n");
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", format!("{}:{}:/bin", other_dir.display(), wrapper_dir.display())),
  ]);

  require_gh_wrapper(&mut env).unwrap();

  let entries: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
  assert_eq!(entries, [wrapper_dir, other_dir, PathBuf::from("/bin")]);
}

#[test]
fn spawn_check_names_the_resolved_path_when_the_wrapper_is_not_on_path() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  let other_dir = root.path().join("other");
  fs::create_dir(&wrapper_dir).unwrap();
  fs::create_dir(&other_dir).unwrap();
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  write_executable(&other_dir.join("gh"), "#!/bin/sh\n");
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", format!("{}:/bin", other_dir.display())),
  ]);

  let error = require_gh_wrapper(&mut env).unwrap_err();

  let message = format!("{error:#}");
  assert!(message.contains(&other_dir.join("gh").display().to_string()), "{message}");
  assert!(message.contains(&wrapper_dir.join("gh").display().to_string()), "{message}");
}

#[test]
fn spawn_check_names_the_wrapper_when_no_gh_resolves() {
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, "/synthetic/wrapper/gh".to_string()),
    ("PATH", "/bin".to_string()),
  ]);

  let error = require_gh_wrapper(&mut env).unwrap_err();

  assert!(format!("{error:#}").contains("/synthetic/wrapper/gh"), "{error:#}");
}

#[test]
fn spawn_check_fails_without_the_wrapper_variable() {
  let mut env = env_with(&[("PATH", "/home/operator/.local/bin:/bin".to_string())]);

  let error = require_gh_wrapper(&mut env).unwrap_err();

  let message = format!("{error:#}");
  assert!(message.contains(WRAPPER_PATH_VAR), "{message}");
  assert!(message.contains("refusing to start"), "{message}");
}

// --- command PATH repair ---

/// An environment without the wrapper variable carries no contract: the repair leaves it alone.
#[test]
fn command_path_repair_leaves_an_environment_without_the_contract_alone() {
  let mut env = env_with(&[("PATH", "/home/operator/.local/bin:/bin".to_string())]);

  repair_command_path(&mut env).unwrap();

  assert_eq!(env["PATH"], "/home/operator/.local/bin:/bin");
}

/// A PATH that already leads with the wrapper directory keeps its order.
#[test]
fn command_path_repair_keeps_a_clean_path() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  let guard_dir = root.path().join("guard");
  fs::create_dir(&wrapper_dir).unwrap();
  fs::create_dir(&guard_dir).unwrap();
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  let clean = format!("{}:{}:/usr/bin:/bin", wrapper_dir.display(), guard_dir.display());
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", clean.clone()),
  ]);

  repair_command_path(&mut env).unwrap();

  assert_eq!(env["PATH"], clean);
}

/// The shell-tool fault: a backend's shell tool hands each command a PATH with the profile's bin
/// directories ahead of the guard directories the spawn built — the shape a Devin command's shell
/// carries, whatever puts them there. The repair moves them behind the whole guard prefix again, so
/// `gh` resolves to the wrapper and every guard keeps its place.
#[test]
fn command_path_repair_rotates_prepended_directories_to_the_end() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("gh-wrapper");
  let git_guard_dir = root.path().join("git-stash-guard");
  let server_dir = root.path().join("server-bin");
  let personal_dir = root.path().join("personal-bin");
  let pixi_dir = root.path().join("pixi-bin");
  for dir in [&wrapper_dir, &git_guard_dir, &server_dir, &personal_dir, &pixi_dir] {
    fs::create_dir_all(dir).unwrap();
  }
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  write_executable(&personal_dir.join("gh"), "#!/bin/sh\n");
  let spawn_path = format!(
    "{}:{}:{}:/usr/bin:/bin",
    wrapper_dir.display(),
    git_guard_dir.display(),
    server_dir.display()
  );
  // The shell tool's PATH shape: the profile's directories, the personal bin twice, then the spawn PATH.
  let polluted = format!(
    "{}:{}:{}:{}",
    personal_dir.display(),
    pixi_dir.display(),
    personal_dir.display(),
    spawn_path
  );
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", polluted),
  ]);

  repair_command_path(&mut env).unwrap();

  let entries: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
  assert_eq!(
    entries[..4],
    [wrapper_dir.clone(), git_guard_dir.clone(), server_dir.clone(), PathBuf::from("/usr/bin")]
  );
  assert_eq!(entries[4], PathBuf::from("/bin"));
  assert_eq!(entries[5], personal_dir);
  assert_eq!(entries[6], pixi_dir);
  assert_eq!(entries[7], personal_dir);
  assert_eq!(resolve_gh(&env["PATH"]).unwrap(), wrapper_dir.join("gh"));
}

/// A directory ahead of the wrapper that holds no `gh` is a backend's own guard: it keeps its place, also when a
/// directory with another `gh` was prepended ahead of it.
#[test]
fn command_path_repair_keeps_a_directory_without_gh_ahead_of_the_wrapper() {
  let root = tempfile::tempdir().unwrap();
  let [wrapper_dir, rm_guard_dir, personal_dir] =
    ["wrapper", "rm-guard", "personal-bin"].map(|name| root.path().join(name));
  for dir in [&wrapper_dir, &rm_guard_dir, &personal_dir] {
    fs::create_dir(dir).unwrap();
  }
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  write_executable(&personal_dir.join("gh"), "#!/bin/sh\n");
  let clean = format!("{}:{}:/usr/bin:/bin", rm_guard_dir.display(), wrapper_dir.display());

  for (path, repaired) in [
    (clean.clone(), clean.clone()),
    (format!("{}:{clean}", personal_dir.display()), format!("{clean}:{}", personal_dir.display())),
  ] {
    let mut env =
      env_with(&[(WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()), ("PATH", path)]);

    repair_command_path(&mut env).unwrap();

    assert_eq!(env["PATH"], repaired);
  }
}

/// A PATH that lost the wrapper directory gets it back at the front.
#[test]
fn command_path_repair_prepends_a_missing_wrapper_directory() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  fs::create_dir(&wrapper_dir).unwrap();
  write_executable(&wrapper_dir.join("gh"), "#!/bin/sh\n");
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", "/usr/bin:/bin".to_string()),
  ]);

  repair_command_path(&mut env).unwrap();

  let entries: Vec<PathBuf> = std::env::split_paths(&env["PATH"]).collect();
  assert_eq!(entries[0], wrapper_dir);
}

/// A PATH whose `gh` cannot resolve to the wrapper fails and names the program it found: the check a
/// backend whose shell tool cannot be repaired meets before its runs can write.
#[test]
fn command_path_repair_names_the_gh_it_resolves_when_the_wrapper_is_gone() {
  let root = tempfile::tempdir().unwrap();
  let personal_dir = root.path().join("personal-bin");
  fs::create_dir(&personal_dir).unwrap();
  write_executable(&personal_dir.join("gh"), "#!/bin/sh\n");
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, root.path().join("missing/wrapper/gh").display().to_string()),
    ("PATH", format!("{}:/usr/bin:/bin", personal_dir.display())),
  ]);

  let error = repair_command_path(&mut env).unwrap_err();

  let message = format!("{error:#}");
  assert!(message.contains(&personal_dir.join("gh").display().to_string()), "{message}");
  assert!(message.contains("missing/wrapper/gh"), "{message}");
}

/// A PATH whose wrapper directory holds no `gh` fails the same way, naming the wrapper it wanted.
#[test]
fn command_path_repair_names_the_wrapper_when_no_gh_resolves() {
  let root = tempfile::tempdir().unwrap();
  let wrapper_dir = root.path().join("wrapper");
  fs::create_dir(&wrapper_dir).unwrap();
  let mut env = env_with(&[
    (WRAPPER_PATH_VAR, wrapper_dir.join("gh").display().to_string()),
    ("PATH", "/definitely-no-gh-here".to_string()),
  ]);

  let error = repair_command_path(&mut env).unwrap_err();

  let message = format!("{error:#}");
  assert!(message.contains("no gh"), "{message}");
  assert!(message.contains(&wrapper_dir.join("gh").display().to_string()), "{message}");
}

// --- token command ---

#[test]
fn apply_token_command_sets_and_clears_the_agent_variable() {
  let mut env = Env::from([("KEPT".to_string(), "value".to_string())]);

  apply_token_command(&mut env, Some("/synthetic/app-token-command"));
  assert_eq!(env[TOKEN_COMMAND_VAR], "/synthetic/app-token-command");

  apply_token_command(&mut env, None);
  assert!(!env.contains_key(TOKEN_COMMAND_VAR));

  env.insert(TOKEN_COMMAND_VAR.to_string(), "/synthetic/stale".to_string());
  apply_token_command(&mut env, Some(""));
  assert!(!env.contains_key(TOKEN_COMMAND_VAR));
  assert_eq!(env["KEPT"], "value");
}

// --- wrapper script classification ---

/// The real `git` on PATH, which the fixtures run and the stub git forwards to.
fn real_git() -> PathBuf {
  std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
    .map(|dir| dir.join("git"))
    .find(|candidate| candidate.is_file())
    .expect("git is on PATH")
}

/// Run real git in `dir` and return its stdout; a failing git call fails the test.
fn git_in(dir: &Path, args: &[&str]) -> String {
  let output = Command::new(real_git()).args(args).current_dir(dir).output().expect("git runs");
  assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
  String::from_utf8(output.stdout).unwrap()
}

/// One stub environment: a real `gh` that records its argv and `GH_TOKEN` (and resolves the current directory to
/// `stub-owner/stub-repo`), a token command whose exit the test sets, and a real git checkout of the CharlieBot
/// repository (`stub-owner/stub-repo`) that `CHARLIEBOT_REPO_ROOT` names. Only `git diff` in the stub git directory is
/// stubbed; every other git call is the real one.
struct Stubs {
  root: TempDir,
  record: PathBuf,
  token_record: PathBuf,
  bin: PathBuf,
  stub_git: PathBuf,
  checkout: PathBuf,
}

impl Stubs {
  fn start() -> Self {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let stub_git = root.path().join("stub-git");
    fs::create_dir(&stub_git).unwrap();
    let record = root.path().join("gh.record");
    let token_record = root.path().join("token.record");
    write_executable(
      &bin.join("gh"),
      format!(
        r#"#!/bin/sh
if [ "$1 $2 $3 $4 $5 $6" = 'repo view --json nameWithOwner -q .nameWithOwner' ]; then
  printf '%s\n' "${{CWD_REPO-stub-owner/stub-repo}}"
  exit 0
fi
case "$*" in
  'pr view'*'--json url'*)
    printf '%s\n' "${{PR_URL-https://github.com/stub-owner/stub-repo/pull/12}}"
    exit 0
    ;;
  'pr view'*RefOid*)
    case "$*" in
      *baseRefOid*) printf '%s\n' "${{BASE_SHA-base-sha}}" ;;
      *) printf '%s\n' "${{HEAD_SHA-head-sha}}" ;;
    esac
    exit 0
    ;;
  'api repos/stub-owner/stub-repo/commits/head-sha/statuses'*)
    printf '%s' "${{STATUS_STATE-}}"
    exit 0
    ;;
esac
for a in "$@"; do
  printf 'argv:%s\n' "$a" >> '{record}'
done
printf 'token:%s\n' "${{GH_TOKEN-}}" >> '{record}'
[ -z "${{GH_OUT-}}" ] || printf '%s\n' "$GH_OUT"
exit ${{GH_EXIT:-0}}
"#,
        record = record.display()
      ),
    );
    write_executable(
      &stub_git.join("git"),
      format!(
        r#"#!/bin/sh
if [ "$1" = diff ]; then
  cat '{changed}'
  exit $?
fi
exec '{real_git}' "$@"
"#,
        changed = root.path().join("changed.txt").display(),
        real_git = real_git().display()
      ),
    );
    write_executable(
      &bin.join("charliebot"),
      format!(
        r#"#!/bin/sh
case "$1" in
  outbound-guard)
    printf '%s\n' "$*" >> '{outbound_record}'
    list=$3
    if [ -n "$list" ] && [ -f "$list" ]; then
      cat -- "$list" >> '{outbound_record}'
      awk -F '\t' '{{print $2}}' "$list" | while IFS= read -r p; do
        if [ -f "$p" ]; then
          printf -- '-- text of %s --\n' "$p" >> '{outbound_record}'
          cat -- "$p" >> '{outbound_record}'
        fi
      done
    fi
    [ -z "${{OUTBOUND_ERR-}}" ] || printf '%s\n' "$OUTBOUND_ERR" >&2
    exit ${{OUTBOUND_EXIT:-0}}
    ;;
  config)
    printf '%s' "${{CONFIG_GET_OUT-}}"
    exit ${{CONFIG_GET_EXIT:-0}}
    ;;
esac
printf '%s\n' "$*" >> '{record}'
[ -z "${{SCREENSHOTS_OUT-}}" ] || printf '%s\n' "$SCREENSHOTS_OUT"
exit ${{SCREENSHOTS_EXIT:-0}}
"#,
        record = root.path().join("charliebot.record").display(),
        outbound_record = root.path().join("outbound.record").display()
      ),
    );
    write_executable(
      &bin.join("token-cmd"),
      format!(
        r#"#!/bin/sh
for a in "$@"; do
  printf 'argv:%s\n' "$a" >> '{token_record}'
done
case ${{TOKEN_EXIT:-0}} in
  0) printf 'stub-app-token\n' ;;
  3) exit 3 ;;
  *) printf 'token boom\n' >&2; exit 7 ;;
esac
"#,
        token_record = token_record.display()
      ),
    );
    fs::write(root.path().join("changed.txt"), "README.md\n").unwrap();
    let checkout = root.path().join("checkout");
    fs::create_dir(&checkout).unwrap();
    git_in(&checkout, &["init", "-q"]);
    git_in(&checkout, &["remote", "add", "origin", "https://github.com/stub-owner/stub-repo.git"]);
    Self { root, record, token_record, bin, stub_git, checkout }
  }

  /// The test process's own GitHub credentials stay out of the wrapper's environment, so a run sees only what the
  /// test sets. `extra` may replace `CHARLIEBOT_REPO_ROOT`; an empty value leaves it unset for the gate.
  fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(script());
    command
      .args(args)
      .current_dir(self.root.path())
      .env("PATH", format!("{}:{}:/usr/bin:/bin", self.stub_git.display(), self.bin.display()))
      .env_remove("GH_TOKEN")
      .env_remove("GITHUB_TOKEN")
      .env(TOKEN_COMMAND_VAR, self.bin.join("token-cmd"))
      .env("CHARLIEBOT_REPO_ROOT", &self.checkout);
    for (name, value) in extra {
      command.env(name, value);
    }
    command.output().expect("the wrapper script runs")
  }

  /// The same call with the token command unset, as the server leaves it without the config key.
  fn run_without_token_command(&self, args: &[&str]) -> Output {
    self.run_without_token_command_env(args, &[])
  }

  /// The same call with the token command unset and `extra` variables set, as a host-config answer the
  /// wrapper's `charliebot config get` reads.
  fn run_without_token_command_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(script());
    command
      .args(args)
      .current_dir(self.root.path())
      .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
      .env_remove("GH_TOKEN")
      .env_remove("GITHUB_TOKEN")
      .env_remove(TOKEN_COMMAND_VAR);
    for (name, value) in extra {
      command.env(name, value);
    }
    command.output().expect("the wrapper script runs")
  }

  fn run_agent_gh_without_token_command(
    &self,
    args: &[&str],
    initial_path: &str,
  ) -> (Output, String) {
    let wrapper = script();
    let mut environment = env_with(&[
      (WRAPPER_PATH_VAR, wrapper.display().to_string()),
      ("PATH", initial_path.to_string()),
    ]);
    require_gh_wrapper(&mut environment).unwrap();
    let path = environment["PATH"].clone();
    let agent_gh = resolve_gh(&path).expect("the agent PATH resolves gh");
    let output = Command::new(agent_gh)
      .args(args)
      .current_dir(self.root.path())
      .envs(&environment)
      .env_remove("GH_TOKEN")
      .env_remove("GITHUB_TOKEN")
      .env_remove(TOKEN_COMMAND_VAR)
      .output()
      .expect("the agent gh wrapper runs");
    (output, path)
  }

  /// The PATH a backend's shell tool hands a command: the profile's bin directories — a personal bin
  /// holding another `gh`, a tool directory, the personal bin again — ahead of the spawn-built PATH
  /// (the wrapper directory, the stub bin, the system entries).
  fn shell_tool_path(&self) -> String {
    let personal_dir = self.root.path().join("personal-bin");
    let pixi_dir = self.root.path().join("pixi-bin");
    fs::create_dir(&personal_dir).unwrap();
    fs::create_dir(&pixi_dir).unwrap();
    write_executable(&personal_dir.join("gh"), "#!/bin/sh\nexit 99\n");
    let wrapper = script();
    let wrapper_dir = wrapper.parent().unwrap();
    format!(
      "{}:{}:{}:{}:{}:/usr/bin:/bin",
      personal_dir.display(),
      pixi_dir.display(),
      personal_dir.display(),
      wrapper_dir.display(),
      self.bin.display()
    )
  }

  /// Run `gh` as the agent's shell runs it after [`repair_command_path`] repaired `polluted_path`:
  /// the resolved gh, the repaired PATH and the token command the spawn set. Returns the output and
  /// the PATH the command saw.
  fn run_agent_gh_repaired(&self, args: &[&str], polluted_path: &str) -> (Output, String) {
    let wrapper = script();
    let mut environment = env_with(&[
      (WRAPPER_PATH_VAR, wrapper.display().to_string()),
      ("PATH", polluted_path.to_string()),
    ]);
    repair_command_path(&mut environment).unwrap();
    let path = environment["PATH"].clone();
    let agent_gh = resolve_gh(&path).expect("the agent PATH resolves gh");
    let output = Command::new(agent_gh)
      .args(args)
      .current_dir(self.root.path())
      .envs(&environment)
      .env_remove("GH_TOKEN")
      .env_remove("GITHUB_TOKEN")
      .env(TOKEN_COMMAND_VAR, self.bin.join("token-cmd"))
      .env("CHARLIEBOT_REPO_ROOT", &self.checkout)
      .output()
      .expect("the agent gh wrapper runs");
    (output, path)
  }

  fn record(&self) -> String {
    fs::read_to_string(&self.record).unwrap_or_default()
  }

  fn token_record(&self) -> String {
    fs::read_to_string(&self.token_record).unwrap_or_default()
  }

  /// What the stub `charliebot` saw of the outbound check: the call line, the `field<TAB>path` list and each listed
  /// text's content.
  fn outbound_record(&self) -> String {
    fs::read_to_string(self.root.path().join("outbound.record")).unwrap_or_default()
  }
}

fn stdout_of(output: &Output) -> String {
  String::from_utf8(output.stdout.clone()).unwrap()
}

/// Claude Code's Haiku environment leaves PATH as built. Codex prepends its local bin. Both go through the same
/// runner spawn check before invoking `gh`.
#[test]
#[ignore = "integration"]
fn agent_gh_uses_the_host_login_without_an_app_command_for_haiku_and_codex() {
  let wrapper_dir = script().parent().unwrap().to_path_buf();
  for (backend, prepends_local_bin) in [("haiku", false), ("codex", true)] {
    let stubs = Stubs::start();
    let initial_path = if prepends_local_bin {
      format!("{}:{}:/usr/bin:/bin", stubs.bin.display(), wrapper_dir.display())
    } else {
      format!("{}:{}:/usr/bin:/bin", wrapper_dir.display(), stubs.bin.display())
    };

    let (output, path) = stubs.run_agent_gh_without_token_command(
      &["pr", "create", "-R", "o/r", "--title", "t"],
      &initial_path,
    );

    assert!(output.status.success(), "{backend}: {}", String::from_utf8_lossy(&output.stderr));
    let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
    assert_eq!(entries[0], wrapper_dir, "{backend}");
    assert!(stubs.token_record().is_empty(), "{backend}: {}", stubs.token_record());
    let record = stubs.record();
    assert!(record.contains("token:\n"), "{backend}: {record}");
    for arg in ["pr", "create", "-R", "o/r", "--title", "t"] {
      assert!(record.contains(&format!("argv:{arg}\n")), "{backend}: {record}");
    }
  }
}

#[test]
#[ignore = "integration"]
fn agent_gh_uses_the_configured_app_token_for_text_writes() {
  let stubs = Stubs::start();

  let output = stubs.run(&["pr", "create", "-R", "o/r", "--title", "t"], &[("TOKEN_EXIT", "0")]);

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(stubs.token_record(), "argv:--write\nargv:o/r\n");
  assert!(stubs.record().contains("token:stub-app-token\n"), "{}", stubs.record());
}

/// The text-carrying forms: each one mints the App token for its target and runs gh with `GH_TOKEN` set. The
/// file arguments point at the snapshots the guard checked.
#[test]
#[ignore = "integration"]
fn text_writes_mint_an_app_token_for_their_target() {
  let cases: Vec<(Vec<&str>, &str)> = vec![
    (vec!["pr", "create", "-R", "o/r", "--title", "t"], "o/r"),
    (vec!["pr", "new", "-R", "o/r", "--title", "t"], "o/r"),
    (vec!["issue", "new", "-R", "o/r", "--title", "t"], "o/r"),
    (vec!["pr", "edit", "-R", "o/r", "12", "--body", "b"], "o/r"),
    (vec!["pr", "comment", "-R", "o/r", "12", "--body-file", "f"], "o/r"),
    (vec!["pr", "review", "12", "--comment", "-R", "o/r", "-b", "--approve"], "o/r"),
    (vec!["pr", "close", "-R", "o/r", "12", "-c", "done"], "o/r"),
    (vec!["pr", "close", "-R", "o/r", "12", "--comment=done"], "o/r"),
    (vec!["pr", "reopen", "-R", "o/r", "12", "-c", "reopening"], "o/r"),
    (vec!["issue", "close", "-R", "o/r", "3", "-c", "closing"], "o/r"),
    (vec!["issue", "reopen", "-R", "o/r", "3", "--comment=reopening"], "o/r"),
    (vec!["pr", "merge", "-R", "o/r", "12", "-b", "subject line"], "o/r"),
    (vec!["pr", "merge", "-R", "o/r", "12", "--subject=squash title"], "o/r"),
    (vec!["pr", "merge", "-R", "o/r", "12", "-F", "body.md"], "o/r"),
    (vec!["pr", "merge", "-R", "o/r", "12", "--body-file=body.md"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "-n", "release notes"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "--notes=release notes"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "-F", "notes.md"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "--notes-file=notes.md"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "--generate-notes"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "--notes-from-tag"], "o/r"),
    (vec!["release", "create", "-R", "o/r", "v1", "-t", "release title"], "o/r"),
    (vec!["release", "edit", "-R", "o/r", "v1", "-n", "release notes"], "o/r"),
    (vec!["release", "edit", "-R", "o/r", "v1", "-F", "notes.md"], "o/r"),
    (vec!["discussion", "create", "-R", "o/r", "-t", "topic", "-b", "body"], "o/r"),
    (vec!["discussion", "create", "-R", "o/r", "-F", "body.md"], "o/r"),
    (vec!["discussion", "edit", "-R", "o/r", "12", "--title=topic"], "o/r"),
    (vec!["discussion", "comment", "-R", "o/r", "12", "-b", "reply"], "o/r"),
    (vec!["discussion", "comment", "-R", "o/r", "12", "--body-file=reply.md"], "o/r"),
    (vec!["issue", "create", "-R", "o/r", "--title", "t"], "o/r"),
    (vec!["issue", "edit", "-R", "o/r", "3", "--add-assignee", "@me"], "o/r"),
    (vec!["issue", "comment", "-R", "o/r", "3", "-b", "text"], "o/r"),
    (vec!["api", "-f", "k=v", "repos/o/r/issues"], "o/r"),
    (vec!["api", "-X", "POST", "repos/o/r/issues/1"], "o/r"),
    (vec!["api", "--method=PUT", "repos/o/r/labels/x"], "o/r"),
    (vec!["api", "-XDELETE", "https://api.github.com/repos/o/r/issues/1"], "o/r"),
    (vec!["api", "-X", "POST", "repos/{owner}/{repo}/issues"], "stub-owner/stub-repo"),
    (vec!["api", "--silent", "-f", "k=v", "repos/o/r/issues"], "o/r"),
    (vec!["api", "-q", ".id", "-f", "k=v", "repos/o/r/issues"], "o/r"),
    (vec!["api", "--verbose", "-X", "PATCH", "-p", "preview", "repos/o/r/issues/1"], "o/r"),
    (vec!["api", "-X", "POST", "repos/o/r?per_page=1"], "o/r"),
    (vec!["pr", "merge", "-R", "o/r", "12", "-db", "subject line"], "o/r"),
    (vec!["pr", "close", "-R", "o/r", "12", "-dc", "done"], "o/r"),
    (vec!["api", "-iXDELETE", "repos/o/r/git/refs/heads/x"], "o/r"),
    (vec!["api", "graphql", "-f", "query=mutation { x }"], "stub-owner/stub-repo"),
    (vec!["api", "-X", "POST", "graphql", "-f", "query=mutation { x }"], "stub-owner/stub-repo"),
    (vec!["api", "-X", "GET", "graphql", "-f", "query=mutation { x }"], "stub-owner/stub-repo"),
    (vec!["api", "graphql", "-f", "query=query { a } mutation { b }"], "stub-owner/stub-repo"),
  ];

  for (args, target) in &cases {
    let stubs = Stubs::start();
    for name in ["f", "body.md", "notes.md", "reply.md"] {
      fs::write(stubs.root.path().join(name), "sample").unwrap();
    }
    let output = stubs.run(args, &[("TOKEN_EXIT", "0")]);

    assert!(output.status.success(), "{args:?}: {}", stdout_of(&output));
    assert_eq!(stubs.token_record(), format!("argv:--write\nargv:{target}\n"), "{args:?}");
    let record = stubs.record();
    assert!(record.contains("token:stub-app-token\n"), "{args:?}: {record}");
    for arg in args {
      if *arg == "f" || arg.ends_with(".md") {
        assert!(record.contains("/file-"), "{record}");
        continue;
      }
      assert!(record.contains(&format!("argv:{arg}\n")), "{args:?}: {record}");
    }
  }
}

/// The passthrough forms: no token lookup, no `GH_TOKEN`, argv unchanged.
#[test]
#[ignore = "integration"]
fn every_other_call_passes_through_without_a_token_lookup() {
  let cases: Vec<Vec<&str>> = vec![
    vec!["pr", "view", "-R", "o/r", "12"],
    vec!["pr", "close", "-R", "o/r", "12"],
    vec!["pr", "merge", "-R", "o/r", "12", "--squash"],
    vec!["pr", "list", "--state", "open"],
    vec!["issue", "view", "-R", "o/r", "3"],
    vec!["issue", "close", "-R", "o/r", "3"],
    vec!["issue", "reopen", "-R", "o/r", "3"],
    vec!["pr", "reopen", "-R", "o/r", "12"],
    // A release without notes or a title publishes no agent text.
    vec!["release", "create", "-R", "o/r", "v1"],
    vec!["release", "edit", "-R", "o/r", "v1", "--draft=false"],
    // Discussion calls that carry no title or body.
    vec!["discussion", "comment", "-R", "o/r", "12", "--delete"],
    vec!["discussion", "create", "-R", "o/r", "-c", "Announcements"],
    vec!["discussion", "edit", "-R", "o/r", "12", "--add-label", "topic"],
    // Writes whose target is not a repository.
    vec!["gist", "create", "-d", "description", "file.txt"],
    vec!["gist", "edit", "-d", "description", "abc123"],
    vec!["repo", "view"],
    vec!["run", "watch"],
    vec!["api", "repos/o/r/pulls"],
    vec!["api", "--paginate", "repos/o/r/pulls"],
    vec!["api", "-X", "GET", "-f", "k=v", "repos/o/r/issues"],
    vec!["api", "user", "--jq", ".login"],
    vec!["api", "repos/{owner}/{repo}/pulls"],
    // GraphQL documents whose operations are all queries.
    vec!["api", "graphql", "-f", "query={viewer{login}}"],
    vec!["api", "graphql", "-f", "query=query Q($mutation: Int) { viewer { login } }"],
    // An operation named mutation is still a query.
    vec!["api", "graphql", "-f", "query=query mutation { viewer { login } }"],
    vec!["api", "graphql", "-F", "query=query { viewer { login } }"],
    vec![
      "api",
      "-X",
      "POST",
      "graphql",
      "-f",
      "query=# mutation in a comment\nquery { viewer { login } }",
    ],
    vec![
      "api",
      "-X",
      "POST",
      "graphql",
      "-f",
      "query=query { search(type: ISSUE, query: \"mutation\") { x } }",
    ],
    vec!["api", "-X", "GET", "graphql", "-f", "query={viewer{login}}"],
    // Bool-only clusters and clusters whose value letter is not a text flag read no text.
    vec!["pr", "merge", "-R", "o/r", "12", "-sd"],
    vec!["api", "-iq", ".x", "repos/o/r/pulls"],
  ];

  for args in &cases {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[]);

    assert!(output.status.success(), "{args:?}: {}", stdout_of(&output));
    assert!(stubs.token_record().is_empty(), "{args:?}: {}", stubs.token_record());
    let record = stubs.record();
    assert!(record.contains("token:\n"), "{args:?}: {record}");
    for arg in args {
      assert!(record.contains(&format!("argv:{arg}\n")), "{args:?}: {record}");
    }
  }
}

#[test]
#[ignore = "integration"]
fn exit_three_runs_the_personal_login_without_a_token() {
  let stubs = Stubs::start();
  let output = stubs.run(&["pr", "create", "-R", "o/r"], &[("TOKEN_EXIT", "3")]);

  assert!(output.status.success(), "{}", stdout_of(&output));
  assert_eq!(stubs.token_record(), "argv:--write\nargv:o/r\n");
  assert!(stubs.record().contains("token:\n"), "{}", stubs.record());
}

/// Each newly classified form keeps today's behavior when the App is not installed on the target: the real gh runs
/// as the personal login, with no `GH_TOKEN`.
#[test]
#[ignore = "integration"]
fn newly_classified_forms_run_unchanged_when_the_app_is_not_installed() {
  let cases: Vec<Vec<&str>> = vec![
    vec!["issue", "close", "-R", "o/r", "3", "-c", "closing"],
    vec!["issue", "reopen", "-R", "o/r", "3", "-c", "reopening"],
    vec!["pr", "reopen", "-R", "o/r", "12", "-c", "reopening"],
    vec!["pr", "merge", "-R", "o/r", "12", "-F", "body.md"],
    vec!["release", "create", "-R", "o/r", "v1", "-n", "release notes"],
    vec!["release", "create", "-R", "o/r", "v1", "-F", "notes.md"],
    vec!["release", "create", "-R", "o/r", "v1", "--generate-notes"],
    vec!["release", "edit", "-R", "o/r", "v1", "--notes=release notes"],
    vec!["discussion", "create", "-R", "o/r", "-t", "topic", "-b", "body"],
    vec!["discussion", "comment", "-R", "o/r", "12", "-b", "reply"],
  ];

  for args in &cases {
    let stubs = Stubs::start();
    for name in ["body.md", "notes.md"] {
      fs::write(stubs.root.path().join(name), "sample").unwrap();
    }
    let output = stubs.run(args, &[("TOKEN_EXIT", "3")]);

    assert!(output.status.success(), "{args:?}: {}", stdout_of(&output));
    assert_eq!(stubs.token_record(), "argv:--write\nargv:o/r\n", "{args:?}");
    assert!(stubs.record().contains("token:\n"), "{args:?}: {}", stubs.record());
    for arg in args {
      if arg.ends_with(".md") {
        assert!(stubs.record().contains("/file-"));
        continue;
      }
      assert!(stubs.record().contains(&format!("argv:{arg}\n")), "{args:?}: {}", stubs.record());
    }
  }
}

/// A write whose target is not a repository never looks up the App token.
#[test]
#[ignore = "integration"]
fn non_repository_writes_pass_through() {
  for args in [
    vec!["gist", "create", "-d", "description", "file.txt"],
    vec!["gist", "edit", "-d", "description", "abc123"],
    vec!["gist", "create", "file.txt"],
  ] {
    let stubs = Stubs::start();
    let output = stubs.run(&args, &[]);

    assert!(output.status.success(), "{args:?}: {}", stdout_of(&output));
    assert!(stubs.token_record().is_empty(), "{args:?}");
    assert!(stubs.record().contains("token:\n"), "{args:?}: {}", stubs.record());
  }
}

#[test]
#[ignore = "integration"]
fn a_token_error_runs_nothing() {
  let stubs = Stubs::start();
  let output = stubs.run(&["pr", "create", "-R", "o/r"], &[("TOKEN_EXIT", "7")]);

  assert_eq!(output.status.code(), Some(7));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("token boom"), "{stderr}");
  assert!(stderr.contains("nothing was run"), "{stderr}");
  assert!(stubs.record().is_empty(), "{}", stubs.record());
}

#[test]
#[ignore = "integration"]
fn an_unresolvable_target_is_refused_before_anything_runs() {
  for args in [
    vec!["api", "-X", "POST", "/user"],
    vec!["api", "-f", "k=v"],
    vec!["pr", "create", "-R", "github.com/o/r", "--title", "t"],
    vec!["pr", "comment", "-R", "o", "12", "-b", "x"],
  ] {
    let stubs = Stubs::start();
    let output = stubs.run(&args, &[]);

    assert_eq!(output.status.code(), Some(1), "{args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("-R"), "{args:?}: {stderr}");
    assert!(stderr.contains("repos/<owner>/<repo>"), "{args:?}: {stderr}");
    assert!(stubs.record().is_empty(), "{args:?}");
    assert!(stubs.token_record().is_empty(), "{args:?}");
  }
}

/// A GraphQL document that is neither a query nor a mutation is refused before anything runs, and the error names
/// the operation type the wrapper read.
#[test]
#[ignore = "integration"]
fn graphql_documents_that_are_neither_query_nor_mutation_are_refused() {
  let cases: Vec<(Vec<&str>, &str)> = vec![
    (vec!["api", "graphql", "-f", "query=subscription { x }"], "subscription"),
    (vec!["api", "-X", "POST", "graphql", "-f", "query=subscription { x }"], "subscription"),
    (vec!["api", "graphql", "-f", "query=mutation { x } subscription { y }"], "subscription"),
    (vec!["api", "graphql", "-f", "query=foo mutation { x }"], "unknown"),
    (vec!["api", "graphql", "-X", "POST"], "unknown"),
    (vec!["api", "graphql", "--input", "body.json"], "unknown"),
    (vec!["api", "graphql", "-f", "query=query { a }", "--input", "body.json"], "unknown"),
    (vec!["api", "graphql", "-F", "query=@/synthetic/unreadable-query.graphql"], "unknown"),
    // Two query fields: gh's order for them is not read, so the document is unknown whichever one is a mutation.
    (
      vec![
        "api",
        "graphql",
        "-f",
        "query={viewer{login}}",
        "-F",
        "query=@/synthetic/mutation.graphql",
      ],
      "unknown",
    ),
    (
      vec!["api", "graphql", "-f", "query={viewer{login}}", "-f", "query={viewer{name}}"],
      "unknown",
    ),
  ];

  for (args, operation) in &cases {
    let stubs = Stubs::start();
    let output = stubs.run(args, &[]);

    assert_eq!(output.status.code(), Some(1), "{args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(&format!("operation type as {operation};")), "{args:?}: {stderr}");
    assert!(!stderr.contains("-R"), "{args:?}: {stderr}");
    assert!(stubs.record().is_empty(), "{args:?}");
    assert!(stubs.token_record().is_empty(), "{args:?}");
  }
}

/// A query document in an @file is read like one passed inline.
#[test]
#[ignore = "integration"]
fn a_graphql_query_in_a_file_passes_through() {
  let stubs = Stubs::start();
  let query_file = stubs.root.path().join("query.graphql");
  fs::write(&query_file, "query Viewer {\n  viewer { login }\n}\n").unwrap();
  let argument = format!("query=@{}", query_file.display());

  let output = stubs.run(&["api", "graphql", "-F", &argument], &[]);

  assert!(output.status.success(), "{}", stdout_of(&output));
  assert!(stubs.token_record().is_empty(), "{}", stubs.token_record());
  assert!(stubs.record().contains(&format!("argv:{argument}\n")), "{}", stubs.record());
}

/// A PATH entry that reaches the wrapper's own directory through a symlink must not make the wrapper exec itself. The
/// search skips that directory and takes the next real gh.
#[test]
#[ignore = "integration"]
fn an_aliased_wrapper_directory_is_skipped_rather_than_executed() {
  let stubs = Stubs::start();
  let alias = stubs.root.path().join("wrapper-alias");
  std::os::unix::fs::symlink(script().parent().unwrap(), &alias).unwrap();

  let output = Command::new(script())
    .args(["pr", "view", "-R", "o/r", "12"])
    .current_dir(stubs.root.path())
    .env("PATH", format!("{}:{}:/usr/bin:/bin", alias.display(), stubs.bin.display()))
    .env(TOKEN_COMMAND_VAR, stubs.bin.join("token-cmd"))
    .output()
    .expect("the wrapper script runs");

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert!(stubs.record().contains("argv:pr\n"), "the real gh ran: {}", stubs.record());
}

#[test]
#[ignore = "integration"]
fn text_writes_without_the_token_command_use_the_host_login() {
  for args in [vec!["pr", "create", "-R", "o/r"], vec!["api", "-f", "k=v", "repos/o/r/issues"]] {
    let stubs = Stubs::start();
    let output = stubs.run_without_token_command(&args);

    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    assert!(stubs.record().contains("token:\n"), "{args:?}: {}", stubs.record());
    assert!(stubs.token_record().is_empty(), "{args:?}");
  }
}

#[test]
#[ignore = "integration"]
fn a_pass_through_call_needs_no_token_command() {
  for args in
    [vec!["pr", "view", "-R", "o/r", "12"], vec!["api", "graphql", "-f", "query={viewer{login}}"]]
  {
    let stubs = Stubs::start();
    let output = stubs.run_without_token_command(&args);

    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    assert!(stubs.token_record().is_empty(), "{args:?}");
  }
}

#[test]
#[ignore = "integration"]
fn without_r_the_target_comes_from_the_current_directory() {
  let stubs = Stubs::start();
  let output = stubs.run(&["pr", "create", "--title", "t"], &[]);

  assert!(output.status.success(), "{}", stdout_of(&output));
  assert!(
    stubs.token_record().contains("argv:--write\nargv:stub-owner/stub-repo\n"),
    "{}",
    stubs.token_record()
  );
}

#[test]
#[ignore = "integration"]
fn a_failed_cwd_resolution_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let bin = root.path().join("bin");
  fs::create_dir(&bin).unwrap();
  write_executable(&bin.join("gh"), "#!/bin/sh\nexit 4\n");
  write_executable(&bin.join("token-cmd"), "#!/bin/sh\nprintf 'stub-app-token\\n'\n");
  let output = Command::new(script())
    .args(["pr", "create", "--title", "t"])
    .current_dir(root.path())
    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
    .env("CHARLIEBOT_GH_APP_TOKEN_CMD", bin.join("token-cmd"))
    .output()
    .unwrap();

  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("-R"), "{stderr}");
}

/// A GraphQL mutation whose checkout resolves no repository is refused before the token command or real gh runs.
/// The message names GraphQL and the checkout, and gives no -R advice.
#[test]
#[ignore = "integration"]
fn a_graphql_mutation_without_a_checkout_is_refused() {
  let root = tempfile::tempdir().unwrap();
  let bin = root.path().join("bin");
  fs::create_dir(&bin).unwrap();
  let record = root.path().join("gh.record");
  let token_record = root.path().join("token.record");
  write_executable(
    &bin.join("gh"),
    format!(
      r#"#!/bin/sh
if [ "$1 $2" = 'repo view' ]; then
  exit 4
fi
for a in "$@"; do
  printf 'argv:%s\n' "$a" >> '{record}'
done
"#,
      record = record.display()
    ),
  );
  write_executable(
    &bin.join("token-cmd"),
    format!(
      r#"#!/bin/sh
for a in "$@"; do
  printf 'argv:%s\n' "$a" >> '{token_record}'
done
printf 'stub-app-token\n'
"#,
      token_record = token_record.display()
    ),
  );

  let output = Command::new(script())
    .args(["api", "graphql", "-f", "query=mutation { x }"])
    .current_dir(root.path())
    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
    .env(TOKEN_COMMAND_VAR, bin.join("token-cmd"))
    .output()
    .expect("the wrapper script runs");

  assert_eq!(output.status.code(), Some(1));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(stderr.contains("GraphQL"), "{stderr}");
  assert!(stderr.contains("checkout"), "{stderr}");
  assert!(!stderr.contains("-R"), "{stderr}");
  assert!(fs::read_to_string(&record).unwrap_or_default().is_empty(), "the real gh ran");
  assert!(
    fs::read_to_string(&token_record).unwrap_or_default().is_empty(),
    "the token command ran"
  );
}

/// A write that resolves its repository from the current directory reads the local origin remote and spends no
/// GraphQL quota: the stub gh here fails every `repo view`.
#[test]
#[ignore = "integration"]
fn a_write_in_a_github_checkout_resolves_its_repository_from_the_origin_remote() {
  let stubs = Stubs::start();
  write_executable(
    &stubs.bin.join("gh"),
    "#!/bin/sh\ncase \"$1 $2\" in 'repo view') exit 4 ;; esac\nexit 0\n",
  );

  let output = Command::new(script())
    .args(["api", "-X", "POST", "repos/{owner}/{repo}/issues"])
    .current_dir(&stubs.checkout)
    .env("PATH", format!("{}:{}:/usr/bin:/bin", stubs.stub_git.display(), stubs.bin.display()))
    .env_remove("GH_TOKEN")
    .env_remove("GITHUB_TOKEN")
    .env(TOKEN_COMMAND_VAR, stubs.bin.join("token-cmd"))
    .env("CHARLIEBOT_REPO_ROOT", &stubs.checkout)
    .output()
    .expect("the wrapper script runs");

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(stubs.token_record(), "argv:--write\nargv:stub-owner/stub-repo\n");
}

/// The shell-tool fault, replayed end to end: a backend hands each command a PATH whose profile bin
/// directories — one holding another `gh` — precede the guard directories, the shape a Devin command's
/// shell carries. The command PATH repair rotates them back, and each recorded text write takes the
/// App's path.
#[test]
#[ignore = "integration"]
fn the_shell_tool_path_is_repaired_before_the_agent_gh_runs() {
  let cases: Vec<(Vec<&str>, &str)> = vec![
    // gh api graphql with a mutation document.
    (
      vec![
        "api",
        "graphql",
        "-f",
        "query=mutation { addPullRequestReviewThreadReply { clientMutationId } }",
      ],
      "stub-owner/stub-repo",
    ),
    // gh api repos/<owner>/<repo>/pulls/<n>/comments with typed and string fields.
    (
      vec!["api", "repos/o/r/pulls/12/comments", "-F", "in_reply_to=34", "-f", "body=reply text"],
      "o/r",
    ),
    // gh pr create.
    (vec!["pr", "create", "-R", "o/r", "--title", "t"], "o/r"),
  ];

  for (args, target) in &cases {
    let stubs = Stubs::start();
    let polluted_path = stubs.shell_tool_path();
    let wrapper_dir = script().parent().unwrap().to_path_buf();
    // Before the repair the polluted PATH resolves gh to the personal program.
    let personal_dir = stubs.root.path().join("personal-bin");
    assert_eq!(resolve_gh(&polluted_path).unwrap(), personal_dir.join("gh"));

    let (output, path) = stubs.run_agent_gh_repaired(args, &polluted_path);

    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    let entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
    assert_eq!(entries[0], wrapper_dir, "{args:?}: {path}");
    assert_eq!(resolve_gh(&path).unwrap(), wrapper_dir.join("gh"), "{args:?}");
    assert_eq!(stubs.token_record(), format!("argv:--write\nargv:{target}\n"), "{args:?}");
    assert!(stubs.record().contains("token:stub-app-token\n"), "{args:?}: {}", stubs.record());
  }
}

/// The `bash-env` file leaves a non-login bash alone: a directory a script put first for its child
/// scripts (a test stub, an activated environment) stays first.
#[test]
#[ignore = "integration"]
fn the_bash_env_file_keeps_the_path_of_a_non_login_shell() {
  let stubs = Stubs::start();
  let prepended_path = stubs.shell_tool_path();
  let bash_env = script().parent().unwrap().join(BASH_ENV_FILE_NAME);

  let output = Command::new("bash")
    .args(["-c", "printf '%s' \"$PATH\""])
    .env("PATH", &prepended_path)
    .env(WRAPPER_PATH_VAR, script())
    .env("BASH_ENV", &bash_env)
    .output()
    .expect("bash runs");

  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  assert_eq!(String::from_utf8_lossy(&output.stdout), prepended_path);
}

/// Inside a login shell the profile prepends its directories again after the call entry's
/// repair, and `BASH_ENV` — which bash sources after the profile files — puts the guard directories
/// back. The profile here prepends unconditionally, the shape the conditional checks cannot catch.
#[test]
#[ignore = "integration"]
fn the_bash_env_file_repairs_the_path_inside_a_login_shell() {
  let stubs = Stubs::start();
  let home = stubs.root.path().join("home");
  let personal = home.join(".local/bin");
  fs::create_dir_all(&personal).unwrap();
  write_executable(&personal.join("gh"), "#!/bin/sh\nexit 99\n");
  fs::write(home.join(".profile"), "export PATH=\"$HOME/.local/bin:$PATH\"\n").unwrap();
  let bash_env = script().parent().unwrap().join(BASH_ENV_FILE_NAME);
  let rm_guard = stubs.root.path().join("rm-guard");
  fs::create_dir(&rm_guard).unwrap();
  write_executable(&rm_guard.join("rm"), "#!/bin/sh\n");
  let spawn_path = format!(
    "{}:{}:{}:/usr/bin:/bin",
    rm_guard.display(),
    script().parent().unwrap().display(),
    stubs.bin.display()
  );

  for args in [vec!["-c", "command -v gh rm"], vec!["-lc", "command -v gh rm"]] {
    let output = Command::new("bash")
      .args(&args)
      .env("HOME", &home)
      .env("PATH", &spawn_path)
      .env(WRAPPER_PATH_VAR, script())
      .env("BASH_ENV", &bash_env)
      .output()
      .expect("bash runs");

    assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("{}\n{}", script().display(), rm_guard.join("rm").display());
    assert_eq!(stdout.trim(), expected, "{args:?}: {stdout}");
  }
}

/// A text-carrying write that reaches the wrapper without the token command on a host whose
/// configuration names one is refused: it would go out as the host login past the checks.
#[test]
#[ignore = "integration"]
fn a_text_write_without_the_token_command_is_refused_when_the_host_config_names_one() {
  let cases: Vec<Vec<&str>> = vec![
    vec!["pr", "create", "-R", "o/r", "--title", "t"],
    vec!["api", "repos/o/r/pulls/12/comments", "-F", "in_reply_to=34", "-f", "body=reply"],
    vec!["api", "graphql", "-f", "query=mutation { x }"],
  ];

  for args in &cases {
    let stubs = Stubs::start();
    let output = stubs.run_without_token_command_env(
      args,
      &[("CONFIG_GET_OUT", "{\"app_token_command\":\"/synthetic/mint-token\"}")],
    );

    assert_eq!(output.status.code(), Some(1), "{args:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("CHARLIEBOT_GH_APP_TOKEN_CMD"), "{args:?}: {stderr}");
    assert!(stderr.contains("github.app_token_command"), "{args:?}: {stderr}");
    assert!(stubs.record().is_empty(), "{args:?}: {}", stubs.record());
    assert!(stubs.token_record().is_empty(), "{args:?}");
  }
}

/// The same write on a host whose configuration names no command — an absent field, an empty one, a
/// null one, or a `config get` that fails — keeps today's pass-through as the host login.
#[test]
#[ignore = "integration"]
fn a_text_write_without_the_token_command_passes_through_when_the_host_config_names_none() {
  for (config_out, config_exit) in [
    ("{}", "0"),
    ("{\"app_token_command\":\"\"}", "0"),
    ("{\"app_token_command\":null}", "0"),
    ("", "2"),
  ] {
    let stubs = Stubs::start();
    let output = stubs.run_without_token_command_env(
      &["pr", "create", "-R", "o/r", "--title", "t"],
      &[("CONFIG_GET_OUT", config_out), ("CONFIG_GET_EXIT", config_exit)],
    );

    assert!(
      output.status.success(),
      "{config_out}/{config_exit}: {}",
      String::from_utf8_lossy(&output.stderr)
    );
    assert!(stubs.record().contains("token:\n"), "{config_out}/{config_exit}");
    assert!(stubs.token_record().is_empty(), "{config_out}/{config_exit}");
  }
}
