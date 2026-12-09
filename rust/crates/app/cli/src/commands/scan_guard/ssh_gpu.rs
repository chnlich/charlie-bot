//! The ssh GPU guard: refuses a Bash command that launches GPU work on a configured pool host over ssh.
//!
//! The pool hosts, the launchers and the refusal text come from the `ssh_gpu_guard:` config section, so the repository
//! holds only this mechanism. A command passes when it submits through the queue, reads the GPUs with `nvidia-smi`, or
//! runs on the CPU with `CUDA_VISIBLE_DEVICES` empty or `-1`. An ssh call to another host is not inspected.
//!
//! The local command is split into its simple commands. Each ssh call to a configured host hands its remote words and
//! its stdin to the same check, one level down, so a wrapper, a `bash -c` text or a script on stdin is read as the
//! remote shell reads it.

mod command;
#[cfg(test)]
mod tests;

use std::path::Path;

use charliebot_core::config::CONFIG_FILENAME;
use charliebot_core::home::explicit_charliebot_home;
use charliebot_core::paths;
use charliebot_tasks::ssh_gpu_guard::{CONFIG_SECTION, SshGpuGuardConfig};

use super::command::{self as words, Invocation, base_name, ssh_call, ssh_host};
use crate::commands::shell_lexer::{self, Command};

/// The refusal text for a command that the guard refuses, or `None` when the guard lets it run. An unconfigured guard
/// lets every command run. A config that fails to load, or a command that does not read, refuses the command with the
/// error, so the guard never lets a command through unread.
pub fn refusal(command: &str) -> Option<String> {
  match check(command) {
    Ok(refusal) => refusal,
    Err(error) => Some(format!("ssh_gpu_guard could not check this command, so it refuses it: {error}")),
  }
}

fn check(command: &str) -> Result<Option<String>, String> {
  let Some(home) = explicit_charliebot_home().map_err(|error| error.to_string())? else {
    return Ok(None);
  };
  let Some(config) = configured_guard(&home)? else {
    return Ok(None);
  };
  if !command.contains("ssh") {
    return Ok(None);
  }
  let refusal = config.refusal.as_deref().ok_or_else(|| format!("{CONFIG_SECTION}.refusal is unset"))?;
  let guard = Guard { hosts: &config.hosts, launchers: &config.launchers };
  Ok(guard.check_text(command, None)?.map(|found| refusal_text(&found, refusal)))
}

/// The guard's config for the profile home `home` when its `config.yaml` exists and the guard has hosts. A missing file
/// leaves the guard off. A file that fails to load is an error.
fn configured_guard(home: &Path) -> Result<Option<SshGpuGuardConfig>, String> {
  let config_path = home.join(CONFIG_FILENAME);
  let present = config_path.try_exists().map_err(|error| format!("{}: {error}", paths::display(&config_path)))?;
  if !present {
    return Ok(None);
  }
  let registry = charliebot_packages::registry().map_err(|error| error.to_string())?;
  let cfg = registry.load_config(home).map_err(|error| error.to_string())?;
  let guard = cfg.section::<SshGpuGuardConfig>(CONFIG_SECTION).clone();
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
    for command in shell_lexer::commands(text)? {
      if let Some(found) = self.check_command(&command, host, inherited_env)? {
        return Ok(Some(found));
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
    let invocation = words::unwrap(&command.words)?;
    if invocation.argv.first().is_some_and(|name| base_name(name) == "ssh") {
      return self.check_ssh(&invocation.argv[1..], command.stdin.as_deref());
    }
    let mut child_env = inherited_env.to_vec();
    child_env.extend(invocation.env.iter().cloned());
    if let Some(host) = host
      && let Some(found) = self.check_gpu(&invocation, host, inherited_env)
    {
      return Ok(Some(found));
    }
    if let Some(text) = words::nested_text(&invocation.argv)
      && let Some(found) = self.check_text_with_env(&text, host, &child_env)?
    {
      return Ok(Some(found));
    }
    let runs_shell = invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name)));
    match command.stdin.as_deref() {
      Some(script) if runs_shell => self.check_text_with_env(script, host, &child_env),
      _ => Ok(None),
    }
  }

  /// The remote command of one ssh call: its remote words, then its stdin, read by the configured host's shell.
  fn check_ssh(&self, args: &[String], stdin: Option<&str>) -> Result<Option<Found>, String> {
    let Some((destination, remote)) = ssh_call(args)? else {
      return Ok(None);
    };
    let Some(host) = self.hosts.iter().find(|host| host.eq_ignore_ascii_case(ssh_host(&destination))) else {
      return Ok(None);
    };
    let host = host.as_str();
    let mut remote_commands = shell_lexer::commands(&remote.join(" "))?;
    let mut stdin_attached = false;
    if stdin.is_some() {
      let reversed = remote_commands.iter_mut().rev();
      for remote_command in reversed {
        let invocation = words::unwrap(&remote_command.words)?;
        let runs_shell = invocation.argv.first().is_some_and(|name| words::SHELLS.contains(&base_name(name)));
        if runs_shell {
          remote_command.stdin = stdin.map(str::to_string);
          stdin_attached = true;
          break;
        }
      }
    }
    for command in remote_commands {
      if let Some(found) = self.check_command(&command, Some(host), &[])? {
        return Ok(Some(found));
      }
    }
    match stdin.filter(|_| !stdin_attached) {
      Some(script) => self.check_text(script, Some(host)),
      None => Ok(None),
    }
  }

  /// The GPU rules for one command on a configured host: a non-empty `CUDA_VISIBLE_DEVICES` assignment, and a GPU
  /// launcher in command position unless the same command clears the GPUs.
  fn check_gpu(&self, invocation: &Invocation, host: &str, inherited_env: &[(String, String)]) -> Option<Found> {
    let mut assignments = inherited_env.to_vec();
    assignments.extend(invocation.env.iter().cloned());
    assignments.extend(words::export_assignments(&invocation.argv));
    if let Some(trigger) = command::selected_gpus(&assignments) {
      return Some(Found { host: host.to_string(), trigger });
    }
    if command::clears_gpus(&assignments) {
      return None;
    }
    command::gpu_launch(&invocation.argv, self.launchers).map(|trigger| Found { host: host.to_string(), trigger })
  }
}
