//! The `listen` verb the listener platforms share: `charliebot <platform> listen <link> [--move]` attaches the session to the
//! place the link names. The server resolves the link, reads the place and answers the listener it attached
//! (`PUT /api/sessions/{id}/listener`). A place another session holds moves only with `--move`; without it the server
//! answers 409 and names the holder.

use clap::Args;
use serde_json::json;

use crate::client;
use crate::exit::CliExit;
use crate::json_out;
use crate::resolve;
use crate::route;

/// The listen verb's arguments: the link of the place, whether to move it from the session that holds it, and the session.
#[derive(Args)]
pub struct ListenArgs {
  /// The link of the channel, thread or pull request to listen to
  pub link: String,
  /// Move the place here from the session that holds it. Without it, a place another session holds is refused.
  #[arg(long = "move")]
  pub move_place: bool,
  /// Session ID (optional). Taken from the CHARLIEBOT_SESSION_ID the server writes into the master environment.
  #[arg(long)]
  pub session: Option<String>,
}

/// Attach the session to the place `link` names on `platform`, and print the server's answer. The session is `session`
/// when given, else the one the server wrote into the environment.
pub fn listen(
  platform: &str,
  link: &str,
  move_place: bool,
  session: Option<&str>,
) -> Result<(), CliExit> {
  let session_id = resolve::resolve_from_env(session)?;
  let payload = json!({"platform": platform, "link": link, "move": move_place});
  let result = client::put(&route::fill(route::LISTENER_PATH, &[&session_id]), payload, &[])?;
  print!("{}", json_out::render(&result, None));
  Ok(())
}
