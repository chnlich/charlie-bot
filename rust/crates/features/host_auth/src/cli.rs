//! The `charliebot host-auth` commands: `sudo-request` registers one root command for the operator's approval, and
//! `sudo-list` reads back the session's requests. Both take the session from `CHARLIEBOT_SESSION_ID` and print JSON.

use std::ffi::OsString;

use charliebot_cli_common::args as cli_args;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::{client, json_out, resolve};
use clap::{Args, Parser, Subcommand};
use serde_json::json;

use crate::sudo_api::REQUESTS_PATH;

#[derive(Parser)]
struct HostAuthCli {
  #[command(subcommand)]
  command: HostAuthCommand,
}

#[derive(Subcommand)]
enum HostAuthCommand {
  /// Register one command to run as root on a host, for the operator to approve on /host-auth.
  SudoRequest(SudoRequestArgs),
  /// List this session's sudo requests, active and recently finished.
  SudoList,
}

#[derive(Args)]
struct SudoRequestArgs {
  /// The host the command runs on. It must be listed in host_auth.sudo_hosts.
  #[arg(long)]
  host: String,
  /// The full shell command, run as root with /bin/sh -c.
  #[arg(long)]
  command: String,
  /// Why the command is needed.
  #[arg(long)]
  reason: String,
  /// How to undo the command.
  #[arg(long)]
  rollback: String,
  /// The change ticket that a production host or a kernel change requires.
  #[arg(long = "change-ticket")]
  change_ticket: Option<String>,
  /// The command timeout in seconds, from 1 to 1800. Defaults to 300.
  #[arg(long = "timeout-sec")]
  timeout_sec: Option<u64>,
}

/// The `host-auth` command entry point: parses the arguments and runs one verb.
pub fn main(args: &[OsString]) -> Result<(), CliExit> {
  let cli: HostAuthCli = cli_args::parse("charliebot host-auth", args);
  match cli.command {
    HostAuthCommand::SudoRequest(args) => sudo_request(&args),
    HostAuthCommand::SudoList => sudo_list(),
  }
}

fn sudo_request(args: &SudoRequestArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let payload = json!({
    "session_id": session_id,
    "host": args.host,
    "command": args.command,
    "reason": args.reason,
    "rollback": args.rollback,
    "change_ticket": args.change_ticket,
    "timeout_sec": args.timeout_sec,
  });
  let created = client::post(REQUESTS_PATH, payload, None, &[])?;
  print!("{}", json_out::render(&created, None));
  Ok(())
}

fn sudo_list() -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let listed = client::get(REQUESTS_PATH, Some(vec![("session_id".to_string(), session_id)]))?;
  print!("{}", json_out::render(&listed, None));
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sudo_request_takes_the_optional_ticket_and_timeout_and_no_ttl() {
    let cli = HostAuthCli::try_parse_from([
      "host-auth",
      "sudo-request",
      "--host",
      "neptune",
      "--command",
      "swapon --show",
      "--reason",
      "check swap",
      "--rollback",
      "none",
      "--change-ticket",
      "CHG-7",
      "--timeout-sec",
      "60",
    ])
    .expect("the flags parse");
    let HostAuthCommand::SudoRequest(args) = cli.command else {
      panic!("sudo-request selects the request verb");
    };
    assert_eq!(args.change_ticket.as_deref(), Some("CHG-7"));
    assert_eq!(args.timeout_sec, Some(60));
    assert!(HostAuthCli::try_parse_from(["host-auth", "sudo-request", "--ttl-sec", "60"]).is_err());
  }
}
