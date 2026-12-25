//! `session set-brief`: the calling session writes its project brief through the session PATCH.

use std::path::Path;

use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::{client, files, json_out, resolve, route};
use charliebot_session_api::api as session_routes;
use clap::Args;
use serde::Serialize;
use serde_json::Value;

#[derive(Args)]
pub struct SetBriefArgs {
  /// File with the brief's text; an empty file removes the brief
  #[arg(long)]
  file: String,
}

/// `PATCH /api/sessions/{session_id}`; a null `subtree_prompt` removes the brief.
#[derive(Serialize)]
struct SetBriefRequest<'a> {
  subtree_prompt: Option<&'a str>,
}

pub fn set_brief(args: &SetBriefArgs) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(None)?;
  let path = Path::new(&args.file);
  if !path.is_file() {
    return Err(CliExit::usage(format!("--file not found: {}", args.file)));
  }
  let text = files::read_text_mode(path)?;
  let request =
    SetBriefRequest { subtree_prompt: (!text.trim().is_empty()).then_some(text.as_str()) };
  let result: Value = client::patch_typed(
    &route::fill(session_routes::SESSION_PATH, &[session_id.as_str()]),
    &request,
    None,
    &[],
  )?;
  json_out::print_result(&result);
  Ok(())
}
