//! `slack request`'s send step, for the tests that call it below the token read.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::request::{Hosts, RequestArgs};

use crate::platforms::slack::cli::execute_request;
use crate::platforms::slack::token::TokenKind;

/// `execute_request` behind a loopback admission.
pub(super) fn send_request(
  home_dir: &Path,
  args: &RequestArgs,
  kind: TokenKind,
  token: &str,
  from_session: bool,
) -> Result<Vec<u8>, CliExit> {
  let request = args.prepare(Hosts::loopback())?;
  execute_request(home_dir, args, request, kind, token, from_session)
}
