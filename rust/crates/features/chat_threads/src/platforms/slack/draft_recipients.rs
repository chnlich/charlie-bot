//! Who receives a Slack draft, read for its cold read: the user id and Slack names of each person that a direct
//! message or a `--users` target sends to. A channel, a thread in a channel and a group direct message given by its
//! channel id name no particular reader, so they have no recipients and read nothing.
//!
//! The names are read with the operator's token. A lookup that fails or gives no name is an error for the caller to
//! report, never a refusal of the draft: a partial list would call an unresolved recipient someone else.

use anyhow::{Context, Result};
use charliebot_agents::cli_host::CliHost;
use charliebot_compat::http_client::{self, Settings};
use charliebot_core::home;
use charliebot_tasks::cold_read_draft::Recipient;
use charliebot_tasks::cold_read_probe::block_on;
use serde_json::Value;

use crate::platforms::slack::config;
use crate::platforms::slack::draft_display::NameReader;
use crate::platforms::slack::slack_client::{API_BASE, CHANNEL, CONVERSATIONS_INFO};
use crate::platforms::slack::token::{self, TokenKind};

/// The recipients of a validated draft target, empty when the target is not people.
pub(crate) fn recipients(host: &CliHost, target: &Value) -> Result<Vec<Recipient>> {
  let channel = target.get("channel").and_then(Value::as_str);
  // Slack opens a direct message's channel id with `D`; a channel's and a group direct message's open otherwise.
  if channel.is_some_and(|channel| !channel.starts_with('D')) {
    return Ok(Vec::new());
  }
  let token = token::token(&home::charliebot_home_dir()?, TokenKind::User)?;
  let api_base = host.registry.api_base_override(config::NAME).unwrap_or(API_BASE).to_string();
  let reader = NameReader::new(http_client::client(&Settings::from_env())?, api_base, token);
  block_on(async {
    let ids: Vec<String> = match channel {
      Some(channel) => {
        let user = reader
          .read(CONVERSATIONS_INFO, &[(CHANNEL, channel)])
          .await
          .and_then(|payload| payload.pointer("/channel/user")?.as_str().map(str::to_string))
          .with_context(|| format!("conversations.info gave no user for {channel}"))?;
        vec![user]
      }
      None => target["users"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect(),
    };
    let mut recipients = Vec::with_capacity(ids.len());
    for id in ids {
      let names = reader
        .user_names(&id)
        .await
        .filter(|names| !names.is_empty())
        .with_context(|| format!("users.info gave no name for {id}"))?;
      recipients.push(Recipient { id, names });
    }
    Ok(recipients)
  })
}

#[cfg(test)]
#[path = "draft_recipients_tests.rs"]
mod tests;
