//! The free space of the filesystem that holds the repository: over ssh for an `sftp:` repository, locally for a path.

use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use charliebot_core::{shell_word, ssh};

/// The bytes free to this user where `repository` lives. A repository of another kind has no readable floor.
pub(super) fn free_bytes(repository: &str) -> Result<u64> {
  if repository.starts_with('/') {
    let stat = nix::sys::statvfs::statvfs(repository)
      .context("the free space at the repository cannot be read")?;
    #[allow(clippy::useless_conversion)]
    return Ok(u64::from(stat.blocks_available()) * u64::from(stat.fragment_size()));
  }
  let Some(rest) = repository.strip_prefix("sftp:") else {
    bail!(
      "the free space at the repository cannot be read: it is neither a path nor an sftp: repository"
    );
  };
  let (host, port, path) = match rest.strip_prefix("//") {
    Some(url) => {
      let (authority, path) =
        url.split_once('/').ok_or_else(|| anyhow!("the sftp repository names no path"))?;
      match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port), path),
        None => (authority, None, path),
      }
    }
    None => {
      let (host, path) =
        rest.split_once(':').ok_or_else(|| anyhow!("the sftp repository names no path"))?;
      (host, None, path)
    }
  };
  if host.is_empty() || host.starts_with('-') {
    bail!("the sftp repository names no usable host");
  }
  let path = if path.is_empty() { "." } else { path };
  let mut command = Command::new(ssh::SSH_PROGRAM);
  command.args(["-o", ssh::BATCH_MODE_OPTION, "-o", &ssh::connect_timeout_option()]);
  command.args(["-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=3"]);
  if let Some(port) = port {
    command.args(["-p", port]);
  }
  command.arg(host).arg(format!("df -Pk -- {}", shell_word::quoted(path)));
  let output = command.output().context("running ssh for the free space at the repository")?;
  if !output.status.success() {
    bail!(
      "the free space at the repository cannot be read: ssh df failed: {}",
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  parse_df(&String::from_utf8_lossy(&output.stdout))
}

pub(super) fn parse_df(output: &str) -> Result<u64> {
  let available = output
    .lines()
    .nth(1)
    .and_then(|line| line.split_whitespace().nth(3))
    .and_then(|field| field.parse::<u64>().ok())
    .ok_or_else(|| {
      anyhow!("the free space at the repository cannot be read: unexpected df output")
    })?;
  Ok(available * 1024)
}
