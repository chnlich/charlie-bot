//! The bot's own user id: the identity `auth.test` reports for the configured bot token. The trigger search's hits
//! for the bot's posts carry it as `user` without the bot fields a read message has, so the hit alone can say the
//! post is the bot's.

use std::sync::Arc;

use anyhow::Result;
use charliebot_services::FeatureContext;

use super::context::Run;
use crate::platforms::slack::config;
use crate::platforms::slack::slack_client::API_BASE;
use crate::platforms::slack::token;

/// The bot's user id, read at most once per run: the first trigger that can be the bot's post asks for it, and a
/// failed read is kept, so no trigger is judged against a guess.
pub(super) async fn user_id<'r>(run: &'r Run<'_>) -> Result<&'r str> {
  run
    .bot_user
    .get_or_init(|| async { read(run.features).await.map_err(|error| format!("{error:#}")) })
    .await
    .as_deref()
    .map_err(|error| anyhow::anyhow!("{error}"))
}

async fn read(features: &Arc<FeatureContext>) -> Result<String> {
  let api_base = features.hooks.api_base_override(config::NAME).unwrap_or(API_BASE);
  token::bot_user_id(&features.credentials, api_base.to_string()).await
}
