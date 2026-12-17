//! The placement of a resumed run on its option's login. A resumed conversation continues on the login its option names;
//! when another login holds the conversation's newest transcript copy, that copy moves to the option's login first.

use charliebot_agents::backend_pool::BackendPool;
use charliebot_core::accounts::ClaudeAccount;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_services::backend::{LaunchContext, LaunchRefused, MemberFailure};

use super::claude_pool::{self, Placement};
use super::{claude_account_session, claude_accounts, master_cc_relay, options};

/// The login whose newest transcript copy holds `session_id`. A conversation with no transcript on any pool login is
/// refused.
pub fn transcript_holder(
  cfg: &CharlieBotConfig,
  session_id: &str,
) -> Result<ClaudeAccount, LaunchRefused> {
  let holder = claude_accounts::newest_transcript_copy(cfg, session_id)
    .map_err(refused)?
    .map(|(account, _path)| account);
  holder.ok_or_else(|| {
    let labels = claude_accounts::pool(cfg)
      .map(|pool| pool.into_iter().map(|account| account.label).collect::<Vec<_>>());
    LaunchRefused {
      message: format!(
        "the held conversation {session_id} has no transcript on any pool login ({})",
        labels.map(|labels| labels.join(", ")).unwrap_or_default()
      ),
      failure: MemberFailure::Other,
      resets_at: None,
    }
  })
}

/// The placement of a resumed manager turn's survivor. The survivor's process has already ended, so the turn continues on
/// its option's login with that login's reservation, and no other login is chosen. A resumed turn with no conversation id
/// is refused, as is one whose conversation has no transcript on any pool login.
pub async fn resumed_turn_placement(
  pool: &BackendPool,
  ctx: &LaunchContext,
) -> Result<Placement, LaunchRefused> {
  let session_id =
    ctx.held_native_id.as_deref().filter(|id| !id.is_empty()).ok_or_else(|| LaunchRefused {
      message: "a resumed manager turn names no conversation id, so its survivor login is unknown"
        .to_string(),
      failure: MemberFailure::Other,
      resets_at: None,
    })?;
  let holder = transcript_holder(&ctx.cfg, session_id)?;
  let account = option_login(&ctx.cfg, &ctx.option)?;
  let slot = claude_pool::login_slot(&ctx.option, &account.label);
  let run_key = claude_accounts::run_key(ctx);
  // A resumed manager turn is never a keyed round.
  let handle = claude_pool::reserve(
    pool,
    &ctx.cfg,
    &slot,
    &run_key,
    false,
    None,
    claude_accounts::now_or(None),
  )
  .map_err(refused)?;
  if holder.label != account.label {
    master_cc_relay::move_transcript_to_login(ctx, session_id, &holder, &account).await?;
  }
  claude_account_session::record_selected_account(ctx, &account.label).await.map_err(refused)?;
  Ok(Placement { account, handle, skipped: Vec::new() })
}

/// The login the option names with its `account`.
fn option_login(
  cfg: &CharlieBotConfig,
  option: &BackendOption,
) -> Result<ClaudeAccount, LaunchRefused> {
  let label = options::account(&option.type_fields)
    .map_err(|message| LaunchRefused { message, failure: MemberFailure::Other, resets_at: None })?
    .ok_or_else(|| LaunchRefused {
      message: format!("backend {:?} names no account", option.id),
      failure: MemberFailure::Other,
      resets_at: None,
    })?;
  claude_accounts::account_by_label(cfg, Some(&label)).map_err(refused)?.ok_or_else(|| {
    LaunchRefused {
      message: format!(
        "backend {:?} names account {label:?}, which accounts.claude does not list",
        option.id
      ),
      failure: MemberFailure::Other,
      resets_at: None,
    }
  })
}

fn refused(error: anyhow::Error) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure: MemberFailure::Other, resets_at: None }
}
