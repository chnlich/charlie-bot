//! `charliebot git-read <repository> <log|show|blame|diff|grep|ls-tree> [arguments]`: reads one repository. Whatever
//! the arguments and the repository's own configuration, it writes no file and starts no other program.
//!
//! The kernel holds that rule ([`sandbox`]): git runs with no right to write, to execute anything but itself, to open
//! a TCP connection, or to read a file outside the repository and the system directories. The git options added here
//! keep a repository's configured programs from being tried at all, so a read does not fail on them.

mod sandbox;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use charliebot_cli_common::exit::CliExit;
use charliebot_core::config::CREDENTIALS_FILENAME;
use charliebot_core::git::{
  GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF, GIT_PROGRAM, GIT_TERMINAL_PROMPT_ENV,
  GIT_TERMINAL_PROMPT_OFF, common_dir_args, git_dir_args, top_level_args,
};
use charliebot_core::ssh::ssh_dir;

const USAGE: &str =
  "usage: charliebot git-read <repository> <log|show|blame|diff|grep|ls-tree> [arguments]";
const SUBCOMMANDS: [&str; 6] = ["log", "show", "blame", "diff", "grep", "ls-tree"];
/// Settings that name a program, or that reach one, overridden on every call.
const OVERRIDES: [&str; 11] = [
  "core.fsmonitor=false",
  "core.hooksPath=/dev/null",
  "core.pager=cat",
  "core.attributesFile=/dev/null",
  "core.excludesFile=/dev/null",
  "log.showSignature=false",
  "gpg.program=charliebot-no-program",
  "gpg.openpgp.program=charliebot-no-program",
  "gpg.x509.program=charliebot-no-program",
  "gpg.ssh.program=charliebot-no-program",
  "protocol.allow=never",
];

pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  if args.first().is_some_and(|arg| arg == "-h" || arg == "--help") {
    println!("{USAGE}");
    return Ok(());
  }
  let [repository, subcommand, rest @ ..] = args else {
    return Err(CliExit::usage(USAGE));
  };
  let subcommand = subcommand
    .to_str()
    .filter(|name| SUBCOMMANDS.contains(name))
    .ok_or_else(|| CliExit::usage(USAGE))?;
  refuse_program_options(subcommand, rest)?;
  let git = find_git()?;
  let repository = Path::new(repository);
  let read_roots = read_roots(&git, repository)?;
  let drivers = driver_overrides(&git, repository)?;

  let mut command = git_command(&git, repository);
  for setting in OVERRIDES.iter().map(|setting| setting.to_string()).chain(drivers) {
    command.args(["-c", &setting]);
  }
  command.arg(subcommand);
  match subcommand {
    "log" | "show" | "diff" => {
      command.args(["--no-ext-diff", "--no-textconv"]);
    }
    "blame" | "grep" => {
      command.arg("--no-textconv");
    }
    _ => {}
  }
  command.args(rest);
  sandbox::restrict(&git, &read_roots).map_err(|error| {
    CliExit::error(format!("git-read cannot confine git, so it runs nothing: {error}"))
  })?;
  let error = command.exec();
  Err(CliExit::error(format!("git-read cannot start git: {error}")))
}

/// The options that ask git to start a program. A prefix of the long name counts, as git accepts it. The words after
/// `--` count too: `-e --` makes it the pattern, and git reads options past it.
fn refuse_program_options(subcommand: &str, args: &[OsString]) -> Result<(), CliExit> {
  for arg in args.iter().filter_map(|arg| arg.to_str()) {
    let cluster = arg.starts_with('-') && !arg.starts_with("--");
    // `--op` is the shortest prefix of `--open-files-in-pager` that git does not call ambiguous.
    let pager = subcommand == "grep" && (arg.starts_with("--op") || (cluster && arg.contains('O')));
    if pager || arg.starts_with("--ext") || arg.starts_with("--textc") {
      return Err(CliExit::usage(format!("git-read refuses {arg}: it starts another program")));
    }
  }
  Ok(())
}

/// The `git` binary on `PATH`. A wrapper script of the same name is passed over: it would need a shell, which the
/// sandbox does not start.
fn find_git() -> Result<PathBuf, CliExit> {
  let path = std::env::var_os("PATH").unwrap_or_default();
  std::env::split_paths(&path)
    .map(|dir| dir.join(GIT_PROGRAM))
    .find(|candidate| sandbox::is_elf(candidate))
    .and_then(|candidate| fs::canonicalize(candidate).ok())
    .ok_or_else(|| CliExit::error("git-read found no git binary on PATH"))
}

/// `git -C <repository>` with no inherited git settings, no user or system configuration, no lock and no lazy fetch.
fn git_command(git: &Path, repository: &Path) -> Command {
  let mut command = Command::new(git);
  for (name, _) in std::env::vars_os() {
    if name.to_str().is_some_and(|name| name.starts_with("GIT_")) {
      command.env_remove(name);
    }
  }
  command
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", "/dev/null")
    .env(GIT_OPTIONAL_LOCKS_ENV, GIT_OPTIONAL_LOCKS_OFF)
    .env("GIT_NO_LAZY_FETCH", "1")
    .env(GIT_TERMINAL_PROMPT_ENV, GIT_TERMINAL_PROMPT_OFF)
    .args(["--no-pager", "--no-optional-locks"])
    .args([OsStr::new("-C"), repository.as_os_str()]);
  command
}

fn git_output(git: &Path, repository: &Path, args: &[&str]) -> Result<Output, CliExit> {
  git_command(git, repository)
    .args(args)
    .output()
    .map_err(|error| CliExit::error(format!("git-read cannot start git: {error}")))
}

fn git_failed(output: &Output) -> CliExit {
  CliExit::error(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

/// The directories git may read: the work tree, the git directory, the common one and its object alternates. A
/// repository that holds the CharlieBot credentials or the SSH keys is refused.
fn read_roots(git: &Path, repository: &Path) -> Result<Vec<PathBuf>, CliExit> {
  let printed = |args: &[&str]| -> Result<PathBuf, CliExit> {
    let found = git_output(git, repository, args)?;
    if !found.status.success() {
      return Err(git_failed(&found));
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&found.stdout).trim_end_matches('\n')))
  };
  let common_dir = printed(&common_dir_args())?;
  let mut roots = vec![printed(&git_dir_args())?, common_dir.clone()];
  // A bare repository has no work tree.
  roots.extend(printed(&top_level_args()).ok());
  let alternates = common_dir.join("objects/info/alternates");
  if let Ok(listed) = fs::read_to_string(alternates) {
    roots.extend(listed.lines().filter(|line| line.starts_with('/')).map(PathBuf::from));
  }
  let private: Vec<PathBuf> = [
    charliebot_core::home::charliebot_home_dir().ok().map(|home| home.join(CREDENTIALS_FILENAME)),
    Some(ssh_dir()),
  ]
  .into_iter()
  .flatten()
  .map(|path| fs::canonicalize(&path).unwrap_or(path))
  .collect();
  for root in &roots {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
    if private.iter().any(|path| path.starts_with(&root)) {
      return Err(CliExit::error(format!(
        "git-read refuses {}: it holds credential files",
        root.display()
      )));
    }
  }
  Ok(roots)
}

/// Every content filter and diff or merge driver that the configuration names, set to nothing.
fn driver_overrides(git: &Path, repository: &Path) -> Result<Vec<String>, CliExit> {
  let pattern = r"^(filter|diff|merge)\..*\.(clean|smudge|process|textconv|command|driver)$";
  let found = git_output(git, repository, &["config", "--name-only", "--get-regexp", pattern])?;
  // Exit 1: no such key.
  if !found.status.success() && found.status.code() != Some(1) {
    return Err(git_failed(&found));
  }
  let mut overrides = Vec::new();
  for key in String::from_utf8_lossy(&found.stdout).lines() {
    overrides.push(format!("{key}="));
    if let Some((name, _)) = key.strip_prefix("filter.").and_then(|rest| rest.rsplit_once('.')) {
      overrides.push(format!("filter.{name}.required=false"));
    }
  }
  Ok(overrides)
}
