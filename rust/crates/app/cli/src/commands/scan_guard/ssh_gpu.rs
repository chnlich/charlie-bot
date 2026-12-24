//! The ssh GPU guard: refuses a Bash command that launches GPU work on a configured pool host over ssh.
//!
//! The pool hosts, the launchers and the refusal text come from the `ssh_gpu_guard:` config section, so the repository
//! holds only this mechanism. A command passes when it submits through the queue, reads the GPUs with `nvidia-smi`, or
//! runs on the CPU with `CUDA_VISIBLE_DEVICES` empty or `-1`. An ssh call to another host is not inspected.
//!
//! The guard reads only its own section, and only for a command that mentions ssh. A defect in another section of
//! `config.yaml` does not refuse a command here; the server's hot reload still refuses that file as a whole.
//!
//! The local command is split into its simple commands. Each ssh call to a configured host hands its remote words and
//! its stdin to the same check, one level down, so a wrapper, a `bash -c` text or a script on stdin is read as the
//! remote shell reads it. An `export` or `unset` earlier in the same shell text changes the environment the commands
//! after it run with, so a later interpreter sees the clear it made — and a later non-empty assignment overrides it.

mod command;
#[cfg(test)]
mod tests;

use std::path::Path;

use charliebot_core::config_section::load_section;
use charliebot_core::home::explicit_charliebot_home;
use charliebot_core::ssh::SSH_PROGRAM;
use charliebot_tasks::ssh_gpu_guard::{self, CONFIG_SECTION, SshGpuGuardConfig};

use super::command::{self as words, Invocation, base_name, ssh_call, ssh_host};
use crate::commands::shell_lexer::{self, Command};

/// The refusal text for a command that the guard refuses, or `None` when the guard lets it run. An unconfigured guard
/// lets every command run. A section that fails to load, or a command that does not read, refuses the command with the
/// error, so the guard never lets an ssh command through unread.
pub fn refusal(command: &str) -> Option<String> {
  match check(command) {
    Ok(refusal) => refusal,
    Err(error) => {
      Some(format!("ssh_gpu_guard could not check this command, so it refuses it: {error}"))
    }
  }
}

/// The verdict for `command` under the profile home that `CHARLIEBOT_HOME` names. A command without ssh is not
/// inspected, so it reads no config.
fn check(command: &str) -> Result<Option<String>, String> {
  if !command.contains(SSH_PROGRAM) {
    return Ok(None);
  }
  let Some(home) = explicit_charliebot_home().map_err(|error| error.to_string())? else {
    return Ok(None);
  };
  check_in_home(&home, command)
}

/// The verdict for the ssh command `command` under the profile home `home`.
pub(super) fn check_in_home(home: &Path, command: &str) -> Result<Option<String>, String> {
  let Some(config) = configured_guard(home)? else {
    return Ok(None);
  };
  let refusal =
    config.refusal.as_deref().ok_or_else(|| format!("{CONFIG_SECTION}.refusal is unset"))?;
  let guard = Guard { hosts: &config.hosts, launchers: &config.launchers };
  Ok(guard.check_text(command, None)?.map(|found| refusal_text(&found, refusal)))
}

/// The guard's settings from the `ssh_gpu_guard:` section of `<home>/config.yaml`, when the guard has hosts. A missing
/// file or an omitted section leaves the guard off. Only this section is read, so a defect in another section does not
/// reach the guard; a defect in this section is an error.
fn configured_guard(home: &Path) -> Result<Option<SshGpuGuardConfig>, String> {
  let section = ssh_gpu_guard::section();
  let value = load_section(home, &section).map_err(|error| error.to_string())?;
  let guard = value
    .downcast_ref::<SshGpuGuardConfig>()
    .expect("the ssh_gpu_guard section parses as its model")
    .clone();
  Ok((!guard.hosts.is_empty()).then_some(guard))
}

/// The refusal a matched command gets: the host, the trigger, and the configured refusal text verbatim.
fn refusal_text(found: &Found, refusal: &str) -> String {
  format!(
    "ssh_gpu_guard refused this command: it launches GPU work over ssh on the configured host {} ({}). {refusal}",
    found.host, found.trigger
  )
}

/// The configured host and the trigger that a refused command matched.
#[derive(Debug, PartialEq, Eq)]
struct Found {
  host: String,
  trigger: String,
}

/// The guard's settings, checked against the commands of one text.
struct Guard<'a> {
  hosts: &'a [String],
  launchers: &'a [String],
}

impl Guard<'_> {
  /// The first refused command in `text`. `host` is the configured host whose remote shell runs `text`, or `None` for
  /// the local shell, where only ssh calls to a configured host are read.
  fn check_text(&self, text: &str, host: Option<&str>) -> Result<Option<Found>, String> {
    self.check_text_with_env(text, host, &[])
  }

  /// The first refused command in `text`, with the environment inherited from the shell that runs it.
  fn check_text_with_env(
    &self,
    text: &str,
    host: Option<&str>,
    inherited_env: &[(String, String)],
  ) -> Result<Option<Found>, String> {
    self.check_lexed(shell_lexer::commands(text)?, host, inherited_env)
  }

  /// The first refused command in `commands`. `export` and `unset` at the text's own level update the environment the
  /// commands after them run with; a command inside a substitution or subshell scope cannot change it.
  fn check_lexed(
    &self,
    commands: Vec<Command>,
    host: Option<&str>,
    inherited_env: &[(String, String)],
  ) -> Result<Option<Found>, String> {
    let mut env = inherited_env.to_vec();
    for (index, command) in commands.iter().enumerate() {
      if let Some(found) = self.check_command(command, host, &env)? {
        return Ok(Some(found));
      }
      if command.scope.is_empty()
        && !command.piped
        && !commands[index + 1..]
          .iter()
          .find(|next| next.scope.is_empty())
          .is_some_and(|next| next.piped)
      {
        env_export(command, &mut env)?;
      }
    }
    Ok(None)
  }

  fn check_command(
    &self,
    command: &Command,
    host: Option<&str>,
    inherited_env: &[(String, String)],
  ) -> Result<Option<Found>, String> {
    let invocation = words::unwrap_with_env(&command.words, inherited_env.to_vec())?;
    if invocation.argv.first().is_some_and(|name| base_name(name) == SSH_PROGRAM) {
      return self.check_ssh(&invocation.argv[1..], command.stdin.as_deref());
    }
    let child_env = &invocation.env;
    if let Some(host) = host
      && let Some(found) = self.check_gpu(&invocation, host)
    {
      return Ok(Some(found));
    }
    if let Some(text) = words::nested_text(&invocation.argv)
      && let Some(found) = self.check_text_with_env(&text, host, child_env)?
    {
      return Ok(Some(found));
    }
    let runs_shell =
      invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name)));
    match command.stdin.as_deref() {
      Some(script) if runs_shell => self.check_text_with_env(script, host, child_env),
      _ => Ok(None),
    }
  }

  /// The remote command of one ssh call: its remote words, then its stdin, read by the configured host's shell.
  fn check_ssh(&self, args: &[String], stdin: Option<&str>) -> Result<Option<Found>, String> {
    let Some((destination, remote)) = ssh_call(args)? else {
      return Ok(None);
    };
    let Some(host) =
      self.hosts.iter().find(|host| host.eq_ignore_ascii_case(ssh_host(&destination)))
    else {
      return Ok(None);
    };
    let host = host.as_str();
    let mut remote_commands = shell_lexer::commands(&remote.join(" "))?;
    let mut stdin_attached = false;
    if stdin.is_some() {
      let reversed = remote_commands.iter_mut().rev();
      for remote_command in reversed {
        let invocation = words::unwrap(&remote_command.words)?;
        let runs_shell =
          invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name)));
        if runs_shell {
          remote_command.stdin = stdin.map(str::to_string);
          stdin_attached = true;
          break;
        }
      }
    }
    self.check_lexed(remote_commands, Some(host), &[]).and_then(|found| match found {
      Some(found) => Ok(Some(found)),
      None => match stdin.filter(|_| !stdin_attached) {
        Some(script) => self.check_text(script, Some(host)),
        None => Ok(None),
      },
    })
  }

  /// The GPU rules for one command on a configured host: a non-empty `CUDA_VISIBLE_DEVICES` assignment, and a GPU
  /// launcher in command position unless the same command clears the GPUs.
  fn check_gpu(&self, invocation: &Invocation, host: &str) -> Option<Found> {
    let mut assignments = invocation.env.clone();
    assignments.extend(words::export_assignments(&invocation.argv));
    if let Some(trigger) = command::selected_gpus(&assignments) {
      return Some(Found { host: host.to_string(), trigger });
    }
    if command::clears_gpus(&assignments) {
      return None;
    }
    command::gpu_launch(&invocation.argv, self.launchers)
      .or_else(|| command::direct_compute(invocation))
      .map(|trigger| Found { host: host.to_string(), trigger })
  }
}

/// The environment a command leaves for the commands after it in the same shell. An export-family command
/// (`export`, `declare`, ...) sets or overrides a name, `unset` removes one, and a bare assignment command sets only
/// a name the shell already exports. Any other command leaves the environment as it was.
fn env_export(command: &Command, env: &mut Vec<(String, String)>) -> Result<(), String> {
  let invocation = words::unwrap(&command.words)?;
  let argv = invocation.argv.as_slice();
  match argv.first().map(|word| base_name(word)) {
    Some("export" | "declare" | "typeset" | "local" | "readonly") => {
      for (name, value) in words::export_assignments(argv) {
        if argv[0] == "export"
          || argv.iter().any(|arg| arg == "-x")
          || env.iter().any(|(held, _)| held == &name)
        {
          set_env(env, name, value);
        }
      }
    }
    Some("unset") => {
      for name in &argv[1..] {
        if !name.starts_with('-') {
          env.retain(|(held, _)| held != name);
        }
      }
    }
    _ if argv.is_empty() => {
      for (name, value) in &invocation.env {
        if let Some((_, held)) = env.iter_mut().find(|(held, _)| held == name) {
          *held = value.clone();
        }
      }
    }
    _ => {}
  }
  Ok(())
}

fn set_env(env: &mut Vec<(String, String)>, name: String, value: String) {
  match env.iter_mut().find(|(held, _)| *held == name) {
    Some((_, held)) => *held = value,
    None => env.push((name, value)),
  }
}
