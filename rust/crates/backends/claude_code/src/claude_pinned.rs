//! Placement on the login that holds a conversation's transcript. A run that continues a conversation takes the login
//! whose copy of the transcript is the newest, reserves that login, and moves nothing: no login is chosen for it, and no
//! transcript is copied between logins.

use charliebot_agents::backend_pool::BackendPool;
use charliebot_registry::backend::{LaunchContext, LaunchRefused, MemberFailure};

use super::claude_pool::{self, Placement};
use super::{claude_account_session, claude_accounts};

/// The placement on the login whose newest transcript copy holds `session_id`, with the run's reservation on that login.
/// A conversation with no transcript on any pool login is refused: no other login is picked for it.
pub async fn holder_placement(
  pool: &BackendPool,
  ctx: &LaunchContext,
  session_id: &str,
) -> Result<Placement, LaunchRefused> {
  let now = claude_accounts::now_or(None);
  let run_key = claude_accounts::run_key(ctx);
  let holder =
    claude_accounts::newest_transcript_copy(&ctx.cfg, session_id).map_err(refused)?.map(|(account, _path)| account);
  let Some(holder) = holder else {
    let labels = claude_accounts::pool(&ctx.cfg).map_err(refused)?.into_iter().map(|account| account.label);
    return Err(LaunchRefused {
      message: format!(
        "the held conversation {session_id} has no transcript on any pool login ({})",
        labels.collect::<Vec<_>>().join(", ")
      ),
      failure: MemberFailure::Other,
      resets_at: None,
    });
  };
  let slot = claude_pool::login_slot(&ctx.option, &holder.label);
  let handle = claude_pool::reserve(pool, &ctx.cfg, &slot, &run_key, now).map_err(refused)?;
  let placement = Placement { account: holder, handle, skipped: Vec::new() };
  claude_account_session::record_selected_account(ctx, &placement.account.label).await.map_err(refused)?;
  Ok(placement)
}

/// The placement of a resumed manager turn: the login its survivor process ran on. The survivor's process has already
/// ended, so the turn continues on that login and no other login is chosen for it. A resumed turn with no conversation
/// id is refused, as is one whose conversation has no transcript on any pool login.
pub async fn resumed_turn_placement(pool: &BackendPool, ctx: &LaunchContext) -> Result<Placement, LaunchRefused> {
  let session_id = ctx.held_native_id.as_deref().filter(|id| !id.is_empty()).ok_or_else(|| LaunchRefused {
    message: "a resumed manager turn names no conversation id, so its survivor login is unknown".to_string(),
    failure: MemberFailure::Other,
    resets_at: None,
  })?;
  holder_placement(pool, ctx, session_id).await
}

fn refused(error: anyhow::Error) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure: MemberFailure::Other, resets_at: None }
}
