//! The readback rules: what a login row's check may run. One rule set serves two points. The load check reads each
//! `readback_command` as its words spell it, through wrappers and `sh -c` scripts. The sandbox's exec gate judges each
//! exec a check starts, with its real argv and environment.
//!
//! The rules, each refusal naming its rule:
//!
//! - R0: a check never runs a login command, its own or another row's. An `env -S` string, which the load check cannot
//!   read, is refused too.
//! - R1: an `ssh`, `scp` or `sftp` call has `BatchMode` yes as OpenSSH reads it. The load check reads the command line
//!   alone (`ssh -G -F none`); the gate reads the ssh configuration as well (`ssh -G`). OpenSSH keeps the first value of a
//!   repeated option, and `ssh -G` only evaluates the options, so it connects nothing.
//! - R1h: an `ssh` call to a host in `host_auth.tailscale_check_hosts` reuses an open master only: its `ControlMaster` is
//!   off, its `ControlPath` names a socket, and its `ProxyCommand` is `false`, so a call with no master opens no
//!   connection. A `scp` or `sftp` call that names such a host is refused.
//! - R2: a `kubectl` call reads the read-only kubeconfig first in `KUBECONFIG`, and names no `--kubeconfig`.
//! - R3: at load, a readback element that runs `rancher`, `kubelogin` or `kubectl-oidc_login` directly is refused.
//! - R4: the login forms: `aws sso login`, `aws login`, `aws configure sso`, `gh auth login|refresh`,
//!   `databricks auth login|token`, `claude auth login`, `claude setup-token`, `hibe.py login`, `rancher login`, a
//!   `rancher token` without `--auth-provider readbackNoLogin`, and a `kubelogin get-token` whose effective
//!   `--grant-type` is not `authcode-keyboard`. The effective grant is the last one on the command line, `auto` by default.
//!   A remote command of `ssh` is read as a script too, for R0 and R4.
//!
//! The gate also refuses a `bind` of a TCP stream socket. That rule is `port`, and it is the sandbox's own.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use charliebot_core::config::{BrowserLoginConfig, CharlieBotConfig};
use charliebot_core::gh::GH_PROGRAM;
use charliebot_core::paths::HOME_ENV;
use charliebot_core::ssh::SSH_PROGRAM;
use serde::{Deserialize, Serialize};

use crate::config::browser_logins;
use crate::process_tree;
use crate::readback_shell;

/// The read-only kubeconfig, under the profile home. A `kubectl` readback names it first in `KUBECONFIG`.
pub const READBACK_KUBECONFIG: &str = "scripts/host-auth/readback_kube_users.yaml";

/// What a readback check reads about the configuration: the profile home that places the read-only kubeconfig, and each
/// login's command and approval pattern. The supervisor receives it as JSON, so the gate judges with the facts the load
/// check used, and the log reads the same approval patterns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleFacts {
  pub profile_home: PathBuf,
  pub logins: Vec<LoginFacts>,
  /// The ssh aliases of the hosts in Tailscale's check mode: an ssh call to one of them may only reuse an open master.
  pub tailscale_hosts: Vec<String>,
}

/// One login's name, its `login_command`, and the pattern that matches its approval link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginFacts {
  pub name: String,
  pub argv: Vec<String>,
  pub approval_url_pattern: String,
}

impl RuleFacts {
  pub fn new(
    profile_home: PathBuf,
    logins: &[BrowserLoginConfig],
    tailscale_hosts: &[String],
  ) -> Self {
    let logins = logins
      .iter()
      .map(|login| LoginFacts {
        name: login.name.clone(),
        argv: login.login_command.clone(),
        approval_url_pattern: login.approval_url_pattern.clone(),
      })
      .collect();
    RuleFacts { profile_home, logins, tailscale_hosts: tailscale_hosts.to_vec() }
  }
}

/// The facts of the running profile: its home, from the environment, and the logins.
pub fn profile_facts(
  logins: &[BrowserLoginConfig],
  tailscale_hosts: &[String],
) -> Result<RuleFacts, String> {
  let home = charliebot_core::home::charliebot_home_dir().map_err(|error| format!("{error}"))?;
  Ok(RuleFacts::new(home, logins, tailscale_hosts))
}

/// The rule names a refusal carries, as the report line spells them.
/// An environment as an ordered list of assignments: a later assignment of a name replaces an earlier one.
type Env = Vec<(String, String)>;

const RULE_NAMES: [&str; 7] = ["R0", "R1", "R1h", "R2", "R3", "R4", "port"];

/// `rule_named`: the rule of `name`, one of the names a refusal carries, or `None`.
pub fn rule_named(name: &str) -> Option<&'static str> {
  RULE_NAMES.into_iter().find(|rule| *rule == name)
}

/// A refused command: the rule, what the check ran in words, and the program the rule judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
  pub rule: &'static str,
  pub what: String,
  pub program: String,
}

impl Refusal {
  /// The row's Broken text for a check that the sandbox refused before it ran.
  pub fn check_text(&self) -> String {
    format!(
      "the check ran {} (rule {}), so the sandbox refused it before it ran",
      self.what, self.rule
    )
  }
}

/// How a `ssh` call reads its effective options: the command line alone at load, the ssh configuration at run time.
#[derive(Clone, Copy)]
enum SshView {
  CommandLine,
  Config,
}

/// Where a command runs: on this host, with the ssh view the rule reads, or as the remote command of an `ssh` call.
#[derive(Clone, Copy)]
enum Scope {
  Local(SshView),
  Remote,
}

/// `check_load`: the load check of every login's `readback_command`. The first refusal fails the load, and names the
/// row's index and name, the command, and the rule.
pub fn check_load(facts: &RuleFacts, logins: &[BrowserLoginConfig]) -> Result<(), String> {
  let indexed_logins = logins.iter().enumerate();
  for (index, login) in indexed_logins {
    let scope = Scope::Local(SshView::CommandLine);
    if let Err(refusal) = walk(facts, &login.readback_command, Vec::new(), scope) {
      return Err(format!(
        "browser_logins[{index}].readback_command: login '{}' runs {} (rule {}); a readback runs on every page view, so it must fail rather than ask for a login",
        login.name, refusal.what, refusal.rule
      ));
    }
  }
  Ok(())
}

/// `check_config`: the config check the registry runs on every load of `config.yaml`.
pub fn check_config(cfg: &CharlieBotConfig) -> Result<(), String> {
  let logins = browser_logins(cfg).map_err(|error| error.to_string())?;
  let tailscale_hosts = crate::config::tailscale_check_hosts(cfg);
  check_load(&RuleFacts::new(cfg.charliebot_home.clone(), &logins, &tailscale_hosts), &logins)
}

/// `judge_exec`: the gate's verdict on one exec. `program` is the file the exec names, `args` its argv after argv[0],
/// `env` its environment, and `cwd` the process's working directory when it called exec. A wrapper is not unwrapped here:
/// the wrapper's own exec is judged, and the program it runs is judged when the gate sees that exec.
pub fn judge_exec(
  facts: &RuleFacts,
  program: &str,
  args: &[String],
  env: &[(String, String)],
  cwd: Option<&Path>,
) -> Result<(), Refusal> {
  let mut argv = Vec::with_capacity(args.len() + 1);
  argv.push(program.to_string());
  argv.extend(args.iter().cloned());
  judge_one(facts, &argv, env, Scope::Local(SshView::Config), cwd)
}

/// `walk`: judge one command, then the commands its wrapper or script runs, with the environment they inherit.
fn walk(
  facts: &RuleFacts,
  argv: &[String],
  env: Vec<(String, String)>,
  scope: Scope,
) -> Result<(), Refusal> {
  judge_one(facts, argv, &env, scope, None)?;
  let Some(program) = argv.first() else { return Ok(()) };
  let (name, _) = program_and_args(argv);
  if matches!(name, "rancher" | "kubelogin" | "kubectl-oidc_login") {
    return Err(refusal("R3", format!("{name} directly"), program));
  }
  match name {
    "env" => {
      let (inner, inner_env) = env_wrapped(argv, env)?;
      walk_if_any(facts, inner, inner_env, scope)
    }
    "timeout" => walk_if_any(facts, timeout_wrapped(argv), env, scope),
    "sh" | "bash" | "dash" => match shell_script(argv) {
      Some(script) => walk_script(facts, script, &env, scope),
      None => Ok(()),
    },
    _ => Ok(()),
  }
}

fn walk_if_any(
  facts: &RuleFacts,
  argv: Vec<String>,
  env: Vec<(String, String)>,
  scope: Scope,
) -> Result<(), Refusal> {
  if argv.is_empty() { Ok(()) } else { walk(facts, &argv, env, scope) }
}

/// `walk_script`: each simple command of a script, with the environment it inherits and its own assignments.
fn walk_script(
  facts: &RuleFacts,
  script: &str,
  base_env: &[(String, String)],
  scope: Scope,
) -> Result<(), Refusal> {
  let commands = readback_shell::commands(script).map_err(|error| {
    refusal("R0", format!("a script the load check cannot read ({error})"), "sh")
  })?;
  for command in commands {
    let mut env = base_env.to_vec();
    env.extend(command.assignments);
    walk(facts, &command.words, env, scope)?;
  }
  Ok(())
}

/// `judge_one`: the rules for one command that runs as written. The remote command of an `ssh` call is walked here too.
fn judge_one(
  facts: &RuleFacts,
  argv: &[String],
  env: &[(String, String)],
  scope: Scope,
  cwd: Option<&Path>,
) -> Result<(), Refusal> {
  let Some(program) = argv.first() else { return Ok(()) };
  if let Some(login) = facts.logins.iter().find(|login| starts_with_login(argv, &login.argv)) {
    return Err(refusal("R0", format!("the login command of '{}'", login.name), program));
  }
  let (name, args) = program_and_args(argv);
  if let Some(what) = login_form(name, args) {
    return Err(refusal("R4", what, program));
  }
  if let Some(what) = kubelogin_form(name, args) {
    return Err(refusal("R4", what, program));
  }
  if let Scope::Local(view) = scope {
    match name {
      SSH_PROGRAM | "scp" | "sftp" => {
        let text = ssh_config_text(program, name, args, view, env, cwd).map_err(|error| {
          refusal("R1", format!("{name} whose options cannot be read ({error})"), program)
        })?;
        if ssh_value(&text, "batchmode") != Some("yes") {
          return Err(refusal("R1", format!("{name} with BatchMode no"), program));
        }
        if let Some(what) = tailscale_reuse_refusal(name, args, &text, &facts.tailscale_hosts) {
          return Err(refusal("R1h", what, program));
        }
      }
      "kubectl" => {
        if let Some(what) = kubectl_form(facts, env, args) {
          return Err(refusal("R2", what, program));
        }
      }
      _ => {}
    }
  }
  if name == SSH_PROGRAM {
    let remote = ssh_command_words(args);
    if !remote.is_empty() {
      walk_script(facts, &remote.join(" "), &[], Scope::Remote)?;
    }
  }
  Ok(())
}

fn refusal(rule: &'static str, what: String, program: &str) -> Refusal {
  Refusal { rule, what, program: program.to_string() }
}

/// The program's basename, and the arguments after it. A `python` call of a `hibe.py` script names the script as the
/// program, which is the form R4 names.
pub(crate) fn program_and_args(argv: &[String]) -> (&str, &[String]) {
  let Some(program) = argv.first() else { return ("", &[]) };
  let name = basename(program);
  let args = &argv[1..];
  if name.starts_with("python") && args.first().is_some_and(|script| basename(script) == "hibe.py")
  {
    return ("hibe.py", &args[1..]);
  }
  (name, args)
}

fn basename(program: &str) -> &str {
  Path::new(program).file_name().and_then(|name| name.to_str()).unwrap_or(program)
}

/// The R4 login form that `args` of the program `name` runs, as the check text, or `None`.
fn login_form(name: &str, args: &[String]) -> Option<String> {
  let form = match name {
    "aws" if contains_run(args, &["sso", "login"]) => "aws sso login",
    "aws" if contains_run(args, &["configure", "sso"]) => "aws configure sso",
    "aws" if contains_run(args, &["login"]) => "aws login",
    GH_PROGRAM if contains_run(args, &["auth", "login"]) => "gh auth login",
    GH_PROGRAM if contains_run(args, &["auth", "refresh"]) => "gh auth refresh",
    "databricks" if contains_run(args, &["auth", "login"]) => "databricks auth login",
    "databricks" if contains_run(args, &["auth", "token"]) => "databricks auth token",
    "claude" if contains_run(args, &["auth", "login"]) => "claude auth login",
    "claude" if args.iter().any(|arg| arg == "setup-token") => "claude setup-token",
    "rancher" if contains_run(args, &["login"]) => "rancher login",
    "rancher"
      if contains_run(args, &["token"]) && auth_provider(args) != Some("readbackNoLogin") =>
    {
      "rancher token without --auth-provider readbackNoLogin"
    }
    "hibe.py" if args.first().is_some_and(|arg| arg == "login") => "hibe.py login",
    _ => return None,
  };
  Some(form.to_string())
}

/// The R4 kubelogin form: a `get-token` whose effective grant is not `authcode-keyboard`. `kubectl oidc-login get-token`
/// is the same plugin, which kubectl runs for an exec entry.
fn kubelogin_form(name: &str, args: &[String]) -> Option<String> {
  let get_token_args = match name {
    "kubelogin" | "kubectl-oidc_login" if args.first().is_some_and(|arg| arg == "get-token") => {
      &args[1..]
    }
    "kubectl"
      if args.first().is_some_and(|arg| arg == "oidc-login")
        && args.get(1).is_some_and(|arg| arg == "get-token") =>
    {
      &args[2..]
    }
    _ => return None,
  };
  let grant = effective_grant(get_token_args);
  (grant != "authcode-keyboard").then(|| format!("kubelogin get-token with grant-type {grant}"))
}

/// The R2 kubectl form, or `None`: no `--kubeconfig`, and the read-only file first in `KUBECONFIG`.
fn kubectl_form(facts: &RuleFacts, env: &[(String, String)], args: &[String]) -> Option<String> {
  if args.iter().any(|arg| arg == "--kubeconfig" || arg.starts_with("--kubeconfig=")) {
    return Some("kubectl with --kubeconfig".to_string());
  }
  let expected = facts.profile_home.join(READBACK_KUBECONFIG);
  let first = env_value(env, "KUBECONFIG").and_then(|value| value.split(':').next());
  match first {
    Some(path) if !path.is_empty() && same_file(path, &expected) => None,
    _ => Some("kubectl without the read-only kubeconfig first in KUBECONFIG".to_string()),
  }
}

/// The value of `key` in an environment: the last assignment wins, as `env` and the shell give it.
fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
  env.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
}

/// The effective `--grant-type` of a kubelogin argv: the last one on the line, `auto` when none is given.
fn effective_grant(args: &[String]) -> String {
  let mut grant = "auto".to_string();
  let mut index = 0;
  while index < args.len() {
    if let Some(value) = args[index].strip_prefix("--grant-type=") {
      grant = value.to_string();
    } else if args[index] == "--grant-type"
      && let Some(value) = args.get(index + 1)
    {
      grant = value.clone();
      index += 1;
    }
    index += 1;
  }
  grant
}

/// The effective `--auth-provider` of an argv: the last one on the line.
fn auth_provider(args: &[String]) -> Option<&str> {
  let mut provider = None;
  let mut index = 0;
  while index < args.len() {
    if let Some(value) = args[index].strip_prefix("--auth-provider=") {
      provider = Some(value);
    } else if args[index] == "--auth-provider"
      && let Some(value) = args.get(index + 1)
    {
      provider = Some(value.as_str());
      index += 1;
    }
    index += 1;
  }
  provider
}

/// Whether `args` holds `run` as consecutive words.
fn contains_run(args: &[String], run: &[&str]) -> bool {
  args
    .windows(run.len())
    .any(|window| window.iter().zip(run).all(|(arg, word)| arg.as_str() == *word))
}

/// Whether two paths name one file, comparing them as the file system resolves them. A path that does not exist
/// compares as written.
fn same_file(path: &str, expected: &Path) -> bool {
  canonical_or_self(Path::new(path)) == canonical_or_self(expected)
}

fn canonical_or_self(path: &Path) -> PathBuf {
  fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `argv` starts with the login's command: the same program, then the same arguments.
fn starts_with_login(argv: &[String], login: &[String]) -> bool {
  let Some((login_program, login_args)) = login.split_first() else { return false };
  argv.len() >= login.len()
    && &argv[1..login.len()] == login_args
    && same_program(&argv[0], login_program)
}

/// Whether two program names are the same file. A bare name resolves through `PATH` as an exec does.
fn same_program(program: &str, other: &str) -> bool {
  program == other || resolved_program(program) == resolved_program(other)
}

fn resolved_program(program: &str) -> PathBuf {
  if program.contains('/') {
    return canonical_or_self(Path::new(program));
  }
  let search = std::env::var_os("PATH").unwrap_or_default();
  for dir in std::env::split_paths(&search) {
    let candidate = dir.join(program);
    if candidate.is_file() {
      return canonical_or_self(&candidate);
    }
  }
  PathBuf::from(program)
}

/// The effective options of an ssh call, as `ssh -G` prints them: the call's own options, and the ssh configuration
/// unless the view reads the command line alone. For `scp` and `sftp`, which take no `-G`, the `ssh` beside them is run.
fn ssh_config_text(
  program: &str,
  name: &str,
  args: &[String],
  view: SshView,
  env: &[(String, String)],
  cwd: Option<&Path>,
) -> Result<String, String> {
  let ssh = if name == SSH_PROGRAM {
    program.to_string()
  } else if program.contains('/') {
    Path::new(program).with_file_name(SSH_PROGRAM).to_string_lossy().into_owned()
  } else {
    SSH_PROGRAM.to_string()
  };
  let mut command = Command::new(&ssh);
  command.arg("-G");
  if matches!(view, SshView::CommandLine) {
    command.args(["-F", "none"]);
  } else {
    // `ssh -G` must resolve the same per-user config as the process at the held exec.
    command
      .current_dir(cwd.expect("runtime ssh checks have the readback process's working directory"));
    for key in [HOME_ENV, "PATH"] {
      match env_value(env, key) {
        Some(value) => {
          command.env(key, value);
        }
        None => {
          command.env_remove(key);
        }
      }
    }
  }
  command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
  let output = process_tree::run_tracked(&mut command)
    .map_err(|error| format!("{ssh} -G did not run: {error}"))?;
  if !output.status.success() {
    return Err(format!("{ssh} -G exited with {}", output.status));
  }
  Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The value of one option in `ssh -G` output, or `None` when the output names no such option.
fn ssh_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
  text
    .lines()
    .find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix(' ')))
    .map(str::trim)
}

/// The refusal of an ssh call to a Tailscale check-mode host that could open a connection of its own: a call that does
/// not reuse an open master, or that copies to such a host by `scp` or `sftp`. The call reuses a master only when its
/// effective `ControlMaster` is off (`ssh -G` prints `false`), its `ControlPath` names a socket, and its `ProxyCommand`
/// is `false`, so a missing master ends the call with no connection.
fn tailscale_reuse_refusal(
  name: &str,
  args: &[String],
  text: &str,
  hosts: &[String],
) -> Option<String> {
  if name == SSH_PROGRAM {
    let host = ssh_destination(args)
      .map(strip_user)
      .filter(|host| hosts.iter().any(|known| known == host))?;
    let reuses_master = matches!(ssh_value(text, "controlmaster"), Some("no" | "false"))
      && ssh_value(text, "controlpath").is_some_and(|path| path != "none")
      && ssh_value(text, "proxycommand") == Some("false");
    return (!reuses_master).then(|| {
      format!("ssh to the Tailscale check-mode host {host} that does not only reuse an open master")
    });
  }
  args.iter().filter(|arg| !arg.starts_with('-')).find_map(|arg| {
    let (dest, _) = arg.split_once(':')?;
    let host = strip_user(dest);
    hosts
      .iter()
      .any(|known| known == host)
      .then(|| format!("{name} to the Tailscale check-mode host {host}"))
  })
}

/// The host of an ssh destination `user@host`, without its user.
pub(crate) fn strip_user(destination: &str) -> &str {
  destination.rsplit_once('@').map_or(destination, |(_, host)| host)
}

/// The destination word of an ssh call's arguments: the first word that is not an option or an option's value.
fn ssh_destination(args: &[String]) -> Option<&str> {
  args.get(ssh_destination_index(args)).map(String::as_str)
}

/// The index of the destination word in an ssh call's arguments. ssh skips the value of each option that takes one.
pub(crate) fn ssh_destination_index(args: &[String]) -> usize {
  const TAKES_VALUE: &str = "BbcDEeFIiJLlmOoPpRSWw";
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if !arg.starts_with('-') || arg == "-" {
      break;
    }
    let flags: Vec<char> = arg[1..].chars().collect();
    let takes_next = flags
      .iter()
      .position(|flag| TAKES_VALUE.contains(*flag))
      .is_some_and(|position| position + 1 == flags.len());
    index += if takes_next { 2 } else { 1 };
  }
  index
}

/// The remote command of an `ssh` call's arguments: the words after the destination. ssh skips the value of each option
/// that takes one, so a value is never read as the destination.
fn ssh_command_words(args: &[String]) -> Vec<String> {
  args.get(ssh_destination_index(args) + 1..).unwrap_or(&[]).to_vec()
}

/// The argv of the program a `env` call runs, and the environment it runs with. `-S` splits a string this check cannot
/// read, so it is refused.
fn env_wrapped(argv: &[String], base: Env) -> Result<(Vec<String>, Env), Refusal> {
  let mut env = base;
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if arg.starts_with("--split-string") {
      return Err(refusal(
        "R0",
        "env -S, which splits a string the load check cannot read".to_string(),
        "env",
      ));
    }
    if let Some(name) = arg.strip_prefix("--unset=") {
      env.retain(|(key, _)| key != name);
    } else if arg == "--ignore-environment" {
      env.clear();
    } else if let Some(cluster) =
      arg.strip_prefix('-').filter(|cluster| !cluster.starts_with('-') && !cluster.is_empty())
    {
      let flags: Vec<char> = cluster.chars().collect();
      let indexed_flags = flags.iter().enumerate();
      for (position, flag) in indexed_flags {
        match flag {
          'S' => {
            return Err(refusal(
              "R0",
              "env -S, which splits a string the load check cannot read".to_string(),
              "env",
            ));
          }
          'i' => env.clear(),
          'u' | 'C' => {
            let value = if position + 1 < flags.len() {
              flags[position + 1..].iter().collect::<String>()
            } else {
              index += 1;
              argv.get(index).cloned().unwrap_or_default()
            };
            if *flag == 'u' {
              env.retain(|(key, _)| *key != value);
            }
            break;
          }
          _ => {}
        }
      }
    } else if let Some((key, value)) = arg.split_once('=').filter(|(key, _)| is_shell_name(key)) {
      env.retain(|(name, _)| name != key);
      env.push((key.to_string(), value.to_string()));
    } else {
      break;
    }
    index += 1;
  }
  Ok((argv.get(index..).unwrap_or(&[]).to_vec(), env))
}

fn is_shell_name(text: &str) -> bool {
  let mut bytes = text.bytes();
  bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
    && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// The argv of the program a `timeout` call runs: its options and its duration are skipped.
fn timeout_wrapped(argv: &[String]) -> Vec<String> {
  let mut index = 1;
  while let Some(arg) = argv.get(index) {
    if arg == "--" {
      index += 1;
      break;
    }
    if arg == "-k" || arg == "-s" {
      index += 2;
    } else if arg.starts_with('-') && arg != "-" {
      index += 1;
    } else {
      break;
    }
  }
  argv.get(index + 1..).unwrap_or(&[]).to_vec()
}

/// The script of a `sh -c` call: the argument after `-c`.
fn shell_script(argv: &[String]) -> Option<&str> {
  let position = argv.iter().skip(1).position(|arg| arg == "-c")?;
  argv.get(position + 2).map(String::as_str)
}

#[cfg(test)]
mod tests;
