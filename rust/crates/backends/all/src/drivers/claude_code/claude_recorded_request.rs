//! The newest model request of a Claude conversation, read from the transcripts the login directories hold.

use std::path::Path;

use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_services::backend::RecordedRequest;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_event_scan::visit_events_from_end;
use serde_json::Value;

use super::claude_accounts;

/// The last thing one transcript copy records about the conversation's prompt cache.
struct Newest {
  at: UtcDateTime,
  /// The request's model. `None` for a compaction, which leaves a prefix that no request has cached.
  model: Option<String>,
}

/// The conversation's newest request and its login. A login switch copies the transcript, so the login is proven only
/// while one copy alone holds that request: a second copy means the conversation moved, to or from that login, and
/// which way is not recorded.
pub fn read(cfg: &CharlieBotConfig, native_id: &str) -> anyhow::Result<Option<RecordedRequest>> {
  let mut copies = Vec::new();
  for account in claude_accounts::pool(cfg)? {
    for path in claude_accounts::transcript_matches(Path::new(&account.config_dir), native_id)? {
      if let Some(newest) = newest_in(&path)? {
        copies.push((account.label.clone(), newest));
      }
    }
  }
  let Some(at) = copies.iter().map(|(_, newest)| newest.at.into_inner()).max() else {
    return Ok(None);
  };
  let mut holders = copies.into_iter().filter(|(_, newest)| newest.at.into_inner() == at);
  let (Some((account_label, newest)), None) = (holders.next(), holders.next()) else {
    return Ok(None);
  };
  Ok(newest.model.map(|model| RecordedRequest {
    account_label: Some(account_label),
    model,
    at: newest.at,
  }))
}

/// The newest request of a conversation that runs on no login, from the one config directory the CLI keeps it in.
pub fn read_without_login(
  config_dir: &Path,
  native_id: &str,
) -> anyhow::Result<Option<RecordedRequest>> {
  let Some(path) = claude_accounts::transcript_path(config_dir, native_id)? else {
    return Ok(None);
  };
  Ok(newest_in(&path)?.and_then(|newest| {
    newest.model.map(|model| RecordedRequest { account_label: None, model, at: newest.at })
  }))
}

/// Walks the transcript from its end to the newest main-conversation request or compaction.
fn newest_in(path: &Path) -> anyhow::Result<Option<Newest>> {
  let (newest, _) =
    visit_events_from_end(path, &[event_types::ASSISTANT, event_types::SYSTEM], |row| {
      let text = |pointer: &str| row.pointer(pointer).and_then(Value::as_str);
      let model = match text("/type") {
        Some(event_types::SYSTEM) if text("/subtype") == Some(event_types::COMPACT_BOUNDARY) => {
          None
        }
        Some(event_types::ASSISTANT)
          if row["isSidechain"] != Value::Bool(true) && has_input_tokens(&row) =>
        {
          Some(text(event_types::MESSAGE_MODEL_POINTER)?.to_string())
        }
        _ => return None,
      };
      Some(UtcDateTime::parse(text("/timestamp")?).ok().map(|at| Newest { at, model }))
    })?;
  Ok(newest.flatten())
}

/// Whether the row's usage shows input: a request ran. The rows the CLI writes itself for an error show none.
fn has_input_tokens(row: &Value) -> bool {
  [
    event_types::USAGE_INPUT_TOKENS,
    event_types::USAGE_CACHE_CREATION_INPUT_TOKENS,
    event_types::USAGE_CACHE_READ_INPUT_TOKENS,
  ]
  .iter()
  .any(|key| row["message"]["usage"][*key].as_i64().is_some_and(|tokens| tokens > 0))
}
