//! The close that an operator's send brings: a `takeoff` Waiting on you item of the session closes when its linked page
//! carries the sent draft, every draft on the page is sent or withdrawn, and the page has no open question. The test of
//! an unsent card also holds back the page-answer close of `features/web_reply`, through the drafts service.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::{DraftLink, draft_cards};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageAnswerClose;
use charliebot_store::ChatEvent;

use crate::log::{self, DraftState};

/// The ids of the items that the send of `sent` in its session closes. The send is not yet in the log, so `sent`
/// counts as sent.
pub(crate) async fn closed_items(
  features: &FeatureContext,
  close: &PageAnswerClose,
  sent: &DraftLink,
) -> anyhow::Result<Vec<String>> {
  let mut logs = HashMap::new();
  let mut ids = Vec::new();
  for (item_id, page) in (close.takeoff_pages)(features, &sent.session_id).await? {
    if page_is_done(features, &mut logs, &page, sent).await? {
      ids.push(item_id);
    }
  }
  ids.sort();
  ids.dedup();
  Ok(ids)
}

/// Whether no card of the page carries an unsent message. A link that names no file is not settled.
pub(crate) async fn page_is_settled(
  features: &FeatureContext,
  page: &Path,
) -> anyhow::Result<bool> {
  let Some(cards) = read_cards(page.to_path_buf()).await? else { return Ok(false) };
  Ok(settled_cards(features, &mut HashMap::new(), cards, None)?.is_some())
}

async fn page_is_done(
  features: &FeatureContext,
  logs: &mut HashMap<String, Vec<ChatEvent>>,
  page: &Path,
  sent: &DraftLink,
) -> anyhow::Result<bool> {
  let Some(cards) = read_cards(page.to_path_buf()).await? else { return Ok(false) };
  if settled_cards(features, logs, cards, Some(sent))? != Some(true) {
    return Ok(false);
  }
  let forks = features.hooks.page_forks()?;
  let page = page.to_path_buf();
  let open = tokio::task::spawn_blocking(move || forks.open_fork_numbers(&page)).await??;
  Ok(open.is_empty())
}

/// `None` when a card's message is unsent: its draft, or the newest draft that replaced it, is neither sent nor
/// withdrawn, a draft that the log does not hold included. `sending` counts as sent, and `Some(true)` says that a card
/// carries it.
fn settled_cards(
  features: &FeatureContext,
  logs: &mut HashMap<String, Vec<ChatEvent>>,
  cards: Vec<DraftLink>,
  sending: Option<&DraftLink>,
) -> anyhow::Result<Option<bool>> {
  let mut carries = false;
  for card in cards {
    if !logs.contains_key(&card.session_id) {
      let events = features.store.load_all_facts_view_sync(&card.session_id)?;
      logs.insert(card.session_id.clone(), events.iter().cloned().collect());
    }
    let events = &logs[&card.session_id];
    // A replaced draft stands for the newest one that replaced it, which is what its card sends.
    let mut draft_id = card.draft_id;
    let state = loop {
      match log::state(events.iter(), &draft_id) {
        Some((_, DraftState::Replaced { replaced_by })) => draft_id = replaced_by,
        state => break state,
      }
    };
    if sending.is_some_and(|sent| card.session_id == sent.session_id && draft_id == sent.draft_id) {
      carries = true;
    } else if !matches!(state, Some((_, DraftState::Sent { .. } | DraftState::Withdrawn))) {
      return Ok(None);
    }
  }
  Ok(Some(carries))
}

/// The draft cards of the page file, or `None` when the link names no file.
async fn read_cards(page: PathBuf) -> anyhow::Result<Option<Vec<DraftLink>>> {
  tokio::task::spawn_blocking(move || {
    if !page.is_file() {
      return Ok(None);
    }
    let nodes = parse_dom(&std::fs::read_to_string(&page)?)?;
    Ok(Some(draft_cards(&nodes).into_iter().map(|(_, link)| link).collect()))
  })
  .await?
}
