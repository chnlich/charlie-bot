//! `push-guard`: the internal subcommand of the Git hooks that agent runs receive.
//!
//! Git runs the `pre-push` wrapper with `<remote-name> <remote-url>` and one `<local-ref> <local-sha> <remote-ref>
//! <remote-sha>` line per pushed ref on stdin. The guard identifies its run from `CHARLIEBOT_RUN_TOKEN`, refuses a
//! push the work-run rule forbids, and otherwise runs the repository's own `pre-push` hook with the same arguments,
//! stdin, output and exit code. A push that the landing queue makes carries `CHARLIEBOT_LAND_QUEUE_PUSH=1`, which the
//! guard reads to judge the push by the queue rule.
//!
//! `push-guard --hook <name> [args...]` is the commit hooks' entry. The run identity decides first whether the commit
//! is allowed: a script-run task creates no commits, except in the profile's memory repository. An allowed commit runs
//! the repository's own hook with Git's arguments, environment and stdio, and the entry returns the hook's exit code.
//!
//! `push-guard <profile-home> <remote-name> <remote-url>` is the `pre-push` of every run that is not a
//! repository work run (`outbound_hooks_env`). It reads no run identity and refuses no ref: it makes the outbound check
//! and runs the repository's own hook.

use std::ffi::OsString;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};

use charliebot_core::git::GIT_PROGRAM;
use charliebot_core::git::{PRE_PUSH_HOOK, common_dir_args, top_level_args};
use charliebot_core::home::{CHARLIEBOT_HOME_ENV, MEMORY_DIR_NAME, explicit_charliebot_home};
use charliebot_core::paths;
use charliebot_core::run_token::RUN_TOKEN_ENV;
use charliebot_tasks::caller_identity::{self, CallerIdentity};
use charliebot_tasks::outbound;
use charliebot_tasks::push_guard;
use charliebot_tasks::push_guard_env::{
  CONFIG_COUNT, CONFIG_KEY_PREFIX, CONFIG_VALUE_PREFIX, FORWARD_HOOKS, HOOKS_DIR, HOOKS_PATH_KEY,
  LAND_QUEUE_PUSH_ENV, LAND_QUEUE_PUSH_SET,
};
use tokio::runtime::Builder;

/// Run one hook invocation and exit with the code Git reads.
pub fn main(args: &[OsString]) {
  let code = match execute(args) {
    Ok(code) => code,
    Err(error) => {
      eprintln!("push-guard: {error:#}");
      1
    }
  };
  exit(code);
}

fn execute(args: &[OsString]) -> anyhow::Result<i32> {
  if args.first().is_some_and(|arg| arg == "--hook") {
    return forward_entry(&args[1..]);
  }
  if let [home, remote_name, remote_url] = args {
    return scan_and_forward(
      Path::new(home),
      &hook_directory()?,
      &remote_name.to_string_lossy(),
      &remote_url.to_string_lossy(),
      &read_push_input()?,
    );
  }
  let (remote_name, remote_url) = match args {
    [remote_name, remote_url] => {
      (remote_name.to_string_lossy().into_owned(), remote_url.to_string_lossy().into_owned())
    }
    _ => {
      eprintln!("usage: push-guard <remote-name> <remote-url>");
      return Ok(2);
    }
  };
  let input = read_push_input()?;
  let home = charliebot_home()?;
  let caller = verified_caller(&home)?;
  let repo = hook_directory()?;
  let landing_queue =
    std::env::var(LAND_QUEUE_PUSH_ENV).is_ok_and(|value| value == LAND_QUEUE_PUSH_SET);
  let direct_land_repos = || -> anyhow::Result<Option<Vec<String>>> {
    Ok(charliebot_wiring::hooks()?.load_config(&home)?.github.direct_land_repos)
  };
  if let Some(refusal) = push_guard::refusal(
    &caller,
    &remote_name,
    &remote_url,
    &input,
    &repo,
    landing_queue,
    &direct_land_repos,
  )? {
    eprintln!("{refusal}");
    return Ok(1);
  }
  scan_and_forward(&home, &repo, &remote_name, &remote_url, &input)
}

fn read_push_input() -> anyhow::Result<Vec<u8>> {
  let mut input = Vec::new();
  std::io::stdin()
    .read_to_end(&mut input)
    .map_err(|error| anyhow::anyhow!("reading the pre-push input: {error}"))?;
  Ok(input)
}

fn hook_directory() -> anyhow::Result<PathBuf> {
  std::env::current_dir().map_err(|error| anyhow::anyhow!("reading the hook's directory: {error}"))
}

/// Make the outbound check of an allowed push, then run the repository's own `pre-push` hook.
fn scan_and_forward(
  home: &Path,
  repo: &Path,
  remote_name: &str,
  remote_url: &str,
  input: &[u8],
) -> anyhow::Result<i32> {
  let own_hook = forward_target(home, PRE_PUSH_HOOK)?;
  // The outbound check scans the commits this push publishes when the remote is a public GitHub repository. A
  // repository whose own hook runs the shared scan — charlie-bot's pre-push — is scanned once, by that hook.
  if let Some(owner_repo) = outbound::github_owner_repo(remote_url)
    && !own_hook.as_deref().is_some_and(outbound::hook_scans_outbound)
  {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    if let Err(error) = runtime.block_on(outbound::check_push(home, repo, input, &owner_repo)) {
      eprintln!("{error:#}");
      eprintln!("push-guard: nothing was pushed");
      return Ok(1);
    }
  }
  forward_resolved(home, own_hook.as_deref(), remote_name, remote_url, input)
}

/// `push-guard --hook <name> [args...]`: refuse the commit the run's identity forbids, or forward Git's call to the
/// repository's own commit hook.
fn forward_entry(args: &[OsString]) -> anyhow::Result<i32> {
  let Some((name, hook_args)) = args.split_first() else {
    eprintln!("usage: push-guard --hook <hook-name> [args...]");
    return Ok(2);
  };
  let name = name.to_string_lossy().into_owned();
  if !FORWARD_HOOKS.contains(&name.as_str()) {
    anyhow::bail!("push-guard --hook forwards only {}, not {name:?}", FORWARD_HOOKS.join(", "));
  }
  let home = charliebot_home()?;
  let caller = verified_caller(&home)?;
  let repo = paths::realpath(&repo_top_level()?);
  let memory = paths::realpath(&home.join(MEMORY_DIR_NAME));
  if let Some(refusal) = push_guard::commit_refusal(&caller, &repo, &memory) {
    eprintln!("{refusal}");
    return Ok(1);
  }
  forward_hook(&home, &name, hook_args)
}

/// The run that Git's hook serves, verified from `CHARLIEBOT_RUN_TOKEN`. A hook without a token cannot name its run.
fn verified_caller(home: &Path) -> anyhow::Result<CallerIdentity> {
  let token = std::env::var(RUN_TOKEN_ENV).map_err(|_| {
    anyhow::anyhow!("{RUN_TOKEN_ENV} is not set, so push-guard cannot identify its run")
  })?;
  caller_identity::verify(home, &token)
}

/// The profile home `push-guard` needs to locate its wrapper hooks and its run record.
fn charliebot_home() -> anyhow::Result<PathBuf> {
  explicit_charliebot_home().map_err(|error| anyhow::anyhow!("{error}"))?.ok_or_else(|| {
    anyhow::anyhow!("{CHARLIEBOT_HOME_ENV} is not set, so push-guard cannot find its run data")
  })
}

/// Run the repository's own `pre-push` hook `hook`, or pass when it has none, and return the hook's exit code.
fn forward_resolved(
  home: &Path,
  hook: Option<&Path>,
  remote_name: &str,
  remote_url: &str,
  input: &[u8],
) -> anyhow::Result<i32> {
  let Some(hook) = hook else {
    return Ok(0);
  };
  let mut stdin = tempfile::tempfile()
    .map_err(|error| anyhow::anyhow!("opening the hook input buffer: {error}"))?;
  stdin.write_all(input).map_err(|error| anyhow::anyhow!("buffering the hook input: {error}"))?;
  stdin
    .seek(SeekFrom::Start(0))
    .map_err(|error| anyhow::anyhow!("rewinding the hook input: {error}"))?;
  let mut command = Command::new(hook);
  command.arg(remote_name).arg(remote_url).stdin(Stdio::from(stdin));
  strip_wrapper_entry(&mut command, home)?;
  let status =
    command.status().map_err(|error| anyhow::anyhow!("running {}: {error}", hook.display()))?;
  Ok(status.code().unwrap_or(1))
}

/// Run the repository's own commit hook `hook_name` with Git's `args`, or pass when it has none, and return the
/// hook's exit code. The hook inherits the wrapper's stdin, stdout and stderr unchanged.
fn forward_hook(home: &Path, hook_name: &str, args: &[OsString]) -> anyhow::Result<i32> {
  let Some(hook) = forward_target(home, hook_name)? else {
    return Ok(0);
  };
  let mut command = Command::new(&hook);
  command.args(args);
  strip_wrapper_entry(&mut command, home)?;
  let status =
    command.status().map_err(|error| anyhow::anyhow!("running {}: {error}", hook.display()))?;
  Ok(status.code().unwrap_or(1))
}

/// The repository's own `<hook_name>` hook when it is not the wrapper itself, or `None` to pass.
fn forward_target(home: &Path, hook_name: &str) -> anyhow::Result<Option<PathBuf>> {
  let Some(hook) = original_hook(hook_name)? else {
    return Ok(None);
  };
  if is_wrapper(&hook, &home.join(HOOKS_DIR).join(hook_name))? {
    return Ok(None);
  }
  Ok(Some(hook))
}

/// The repository's own `<hook_name>` hook: its configured `core.hooksPath`, or the common Git directory's `hooks`.
fn original_hook(hook_name: &str) -> anyhow::Result<Option<PathBuf>> {
  let configured = local_config(HOOKS_PATH_KEY)?;
  let hooks_dir = match configured.as_deref() {
    Some(value) if !value.is_empty() => {
      let path = PathBuf::from(value);
      if path.is_absolute() { path } else { repo_top_level()?.join(path) }
    }
    _ => git_common_dir()?.join("hooks"),
  };
  let hook = hooks_dir.join(hook_name);
  Ok(paths::is_executable(&hook).then_some(hook))
}

/// Whether `hook` resolves to the wrapper itself, which would run the guard in a loop.
fn is_wrapper(hook: &Path, wrapper: &Path) -> anyhow::Result<bool> {
  let hook = std::fs::canonicalize(hook).map_err(|error| {
    anyhow::anyhow!("resolving the repository hook {}: {error}", hook.display())
  })?;
  let wrapper = match std::fs::canonicalize(wrapper) {
    Ok(path) => path,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
    Err(error) => {
      return Err(anyhow::anyhow!("resolving the wrapper {}: {error}", wrapper.display()));
    }
  };
  Ok(hook == wrapper)
}

/// The repository's local value of `key`, or `None` when its configuration does not set it.
fn local_config(key: &str) -> anyhow::Result<Option<String>> {
  let output = Command::new(GIT_PROGRAM)
    .args(["config", "--local", "--get", key])
    .output()
    .map_err(|error| anyhow::anyhow!("running git config --local --get {key}: {error}"))?;
  match output.status.code() {
    Some(0) => Ok(Some(String::from_utf8_lossy(&output.stdout).trim_end().to_string())),
    Some(1) => Ok(None),
    _ => Err(anyhow::anyhow!(
      "git config --local --get {key} failed: {}",
      String::from_utf8_lossy(&output.stderr).trim()
    )),
  }
}

/// The working tree's root, or the common Git directory when the repository is bare.
fn repo_top_level() -> anyhow::Result<PathBuf> {
  let output = Command::new(GIT_PROGRAM)
    .args(top_level_args())
    .output()
    .map_err(|error| anyhow::anyhow!("running git rev-parse --show-toplevel: {error}"))?;
  if output.status.success() {
    return Ok(PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end()));
  }
  git_common_dir()
}

/// The repository's common Git directory.
fn git_common_dir() -> anyhow::Result<PathBuf> {
  let args = common_dir_args();
  let command = args.join(" ");
  let output = Command::new(GIT_PROGRAM)
    .args(args)
    .output()
    .map_err(|error| anyhow::anyhow!("running git {command}: {error}"))?;
  if !output.status.success() {
    return Err(anyhow::anyhow!(
      "git {command} failed: {}",
      String::from_utf8_lossy(&output.stderr).trim()
    ));
  }
  Ok(PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end()))
}

/// Remove the wrapper's own `GIT_CONFIG_*` entry from the hook's environment, keeping every other entry. The original
/// hook then reads the repository's configured hook path, as it did before the wrapper existed.
fn strip_wrapper_entry(command: &mut Command, home: &Path) -> anyhow::Result<()> {
  let Ok(raw_count) = std::env::var(CONFIG_COUNT) else {
    return Ok(());
  };
  let count = raw_count
    .parse::<usize>()
    .map_err(|_| anyhow::anyhow!("{CONFIG_COUNT} is not a count: {raw_count:?}"))?;
  let wrapper = home.join(HOOKS_DIR).to_string_lossy().into_owned();
  let Some(index) = (0..count).find(|index| {
    std::env::var(format!("{CONFIG_KEY_PREFIX}{index}")).ok().as_deref() == Some(HOOKS_PATH_KEY)
      && std::env::var(format!("{CONFIG_VALUE_PREFIX}{index}")).ok().as_deref()
        == Some(wrapper.as_str())
  }) else {
    return Ok(());
  };
  for moved in index..count.saturating_sub(1) {
    for prefix in [CONFIG_KEY_PREFIX, CONFIG_VALUE_PREFIX] {
      let next = format!("{prefix}{}", moved + 1);
      match std::env::var(&next) {
        Ok(value) => command.env(format!("{prefix}{moved}"), value),
        Err(_) => command.env_remove(format!("{prefix}{moved}")),
      };
    }
  }
  command.env_remove(format!("{CONFIG_KEY_PREFIX}{}", count - 1));
  command.env_remove(format!("{CONFIG_VALUE_PREFIX}{}", count - 1));
  command.env(CONFIG_COUNT, (count - 1).to_string());
  Ok(())
}
