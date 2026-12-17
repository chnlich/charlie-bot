//! The credential of a landing's GitHub write. A write goes out under the agent GitHub App's installation token where
//! the App is installed on the repository, and under the host's own GitHub login where it is not. This module owns
//! that choice: a landing's GitHub write that needs a token calls `write_token`, and no other code in the landing runs
//! a token command.
//!
//! The choice follows the exit contract of the agent gh wrapper (`rust/crates/runtime/agents/gh_wrapper/gh`). The App
//! token command exits 0 and prints the token where the App is installed. It exits 3 where the App is not installed,
//! and the write then takes the host identity: the token that `github.user_token_command` prints, the login the wrapper
//! leaves to the host's gh. Any other exit stops the write with its error, so no write falls back to the host identity.

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context as _, bail};
use charliebot_services::RuntimeHooks;
use tokio::process::Command;

/// The App token command's exit status for "the App is not installed on this repository": the wrapper's exit 3.
const APP_NOT_INSTALLED: i32 = 3;
const TOKEN_TIMEOUT: Duration = Duration::from_secs(60);

/// The host config's two token commands for a landing's GitHub writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TokenCommands {
  /// `github.app_token_command`, run as `<app> --write <owner>/<repo>`.
  pub(super) app: String,
  /// `github.user_token_command`, the host identity's token. A write to a repository without the App stops when
  /// it is unset.
  pub(super) host: Option<String>,
}

/// Where a landing's `charliebot/screenshots` status goes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum StatusRoute {
  /// The origin is not GitHub, so the landing names no commit status.
  NoGithub,
  /// The origin is GitHub and the host sets no App token command: the landing writes no status.
  Unset,
  /// The landing writes the status with these token commands.
  Write(TokenCommands),
}

/// The status route of a landing. The origin decides whether a status applies; the host's config under `home` decides
/// whether the landing writes one, and the token commands that write it. The gh gate reads the status only where the
/// App token command is set, so a GitHub origin without it writes no status.
pub(super) fn status_route(
  origin_on_github: bool,
  registry: &RuntimeHooks,
  home: &Path,
) -> anyhow::Result<StatusRoute> {
  if !origin_on_github {
    return Ok(StatusRoute::NoGithub);
  }
  let github = registry.load_config(home)?.github;
  Ok(match github.app_token_command {
    Some(app) => StatusRoute::Write(TokenCommands { app, host: github.user_token_command }),
    None => StatusRoute::Unset,
  })
}

/// The token that a write to `repo` (`owner/name`) goes out with: the App's where the App is installed, the host
/// identity's where it is not. Any other exit of the App token command stops the write with its error.
pub(super) async fn write_token(commands: &TokenCommands, repo: &str) -> anyhow::Result<String> {
  let output = run_token_command(&commands.app, &["--write", repo]).await?;
  match output.status.code() {
    Some(0) => token_from(&output.stdout, &format!("{} --write {repo}", commands.app)),
    Some(APP_NOT_INSTALLED) => {
      let host = commands.host.as_deref().with_context(|| {
        format!(
          "the App is not installed on {repo}, so its write takes the host identity, \
           and github.user_token_command is not configured"
        )
      })?;
      host_token(host).await
    }
    _ => bail!("the App token command {} --write {repo} exited {}", commands.app, output.status),
  }
}

/// The host identity's token. `command` is a command line run without a shell, as the draft sender runs the same key.
pub async fn host_token(command: &str) -> anyhow::Result<String> {
  let parts = shlex::split(command)
    .filter(|parts| !parts.is_empty())
    .context("github.user_token_command is not a valid command line")?;
  let args: Vec<&str> = parts[1..].iter().map(String::as_str).collect();
  let output = run_token_command(&parts[0], &args).await?;
  anyhow::ensure!(output.status.success(), "github.user_token_command exited {}", output.status);
  token_from(&output.stdout, "github.user_token_command")
}

/// Runs `program` with `args` and returns its output. Its stdin is empty, and its stderr is not kept: a token command's
/// stderr may name a credential.
async fn run_token_command(program: &str, args: &[&str]) -> anyhow::Result<Output> {
  let output = tokio::time::timeout(
    TOKEN_TIMEOUT,
    Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output(),
  )
  .await
  .with_context(|| format!("the token command {program} timed out after {}s", TOKEN_TIMEOUT.as_secs()))?
  .with_context(|| format!("the token command {program} failed to start"))?;
  Ok(output)
}

/// The token that a command printed on stdout, trimmed. `label` names the command in the error.
fn token_from(stdout: &[u8], label: &str) -> anyhow::Result<String> {
  let token =
    std::str::from_utf8(stdout).with_context(|| format!("the token command {label} printed no UTF-8 token"))?.trim();
  anyhow::ensure!(!token.is_empty(), "the token command {label} printed no token");
  Ok(token.to_string())
}
