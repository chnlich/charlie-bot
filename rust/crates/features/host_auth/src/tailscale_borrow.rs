//! The checks of a Tailscale check-mode host borrow its ssh master and never open a connection.
//!
//! The host's check mode answers each new connection with a wait for a person, so a check of such a host runs only while
//! a master that is already open answers it. A check that finds no open master runs nothing and writes nothing, so the
//! row keeps its last result. The readback's own rule (`R1h`) refuses any ssh call to the host that could open a
//! connection of its own.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::readback_rule::{self, RuleFacts};

/// The limit of the master probe in seconds. A master that does not answer within it is an error of the check.
const MASTER_PROBE_LIMIT_SEC: u64 = 10;

/// `master_closed`: whether `argv` is an ssh call to a Tailscale check-mode host whose master is not open. The probe is
/// `ssh -O check` with the call's own options: it asks the master's socket, and opens no connection to the host.
pub async fn master_closed(argv: &[String], facts: &RuleFacts) -> std::io::Result<bool> {
  let Some(probe) = master_probe_argv(argv, facts) else {
    return Ok(false);
  };
  let mut command = Command::new(&probe[0]);
  command.args(&probe[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
  let status = tokio::time::timeout(Duration::from_secs(MASTER_PROBE_LIMIT_SEC), command.status())
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the ssh master probe did not answer"))??;
  Ok(!status.success())
}

/// The master probe's argv for `argv`, when `argv` is an ssh call to a Tailscale check-mode host: the call's program and
/// options, then `-O check` and the destination.
fn master_probe_argv(argv: &[String], facts: &RuleFacts) -> Option<Vec<String>> {
  let (name, args) = readback_rule::program_and_args(argv);
  if name != "ssh" {
    return None;
  }
  let index = readback_rule::ssh_destination_index(args);
  let destination = args.get(index)?;
  if !facts.tailscale_hosts.iter().any(|host| host == readback_rule::strip_user(destination)) {
    return None;
  }
  // `argv[0]` is the program, so the destination sits at `index + 1` of `argv`.
  let mut probe = argv[..=index].to_vec();
  probe.extend(["-O".to_string(), "check".to_string(), destination.clone()]);
  Some(probe)
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use super::*;

  fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
  }

  fn facts(hosts: &[&str]) -> RuleFacts {
    RuleFacts {
      profile_home: PathBuf::from("/home/user/.charliebot"),
      logins: Vec::new(),
      tailscale_hosts: hosts.iter().map(|host| host.to_string()).collect(),
    }
  }

  #[test]
  fn the_probe_names_the_master_of_a_listed_host_and_nothing_else() {
    let call = argv(&[
      "ssh",
      "-T",
      "-o",
      "BatchMode=yes",
      "-o",
      "ControlMaster=no",
      "-o",
      "ControlPath=/s/%C",
      "-o",
      "ProxyCommand=false",
      "-n",
      "host3",
      "databricks",
      "current-user",
    ]);
    assert_eq!(
      master_probe_argv(&call, &facts(&["host3"])),
      Some(argv(&[
        "ssh",
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=/s/%C",
        "-o",
        "ProxyCommand=false",
        "-n",
        "-O",
        "check",
        "host3",
      ]))
    );
  }

  #[test]
  fn a_call_to_an_unlisted_host_or_a_program_other_than_ssh_has_no_probe() {
    assert_eq!(master_probe_argv(&argv(&["ssh", "-n", "host1", "true"]), &facts(&["host3"])), None);
    assert_eq!(master_probe_argv(&argv(&["aws", "sts", "get-caller-identity"]), &facts(&["host3"])), None);
    assert_eq!(
      master_probe_argv(&argv(&["ssh", "-n", "user@host3", "true"]), &facts(&["host3"])).map(|p| p.len()),
      Some(5)
    );
  }
}
