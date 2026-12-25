//! The close that an operator's send brings: a `takeoff` Waiting on you item of the session closes when its linked page
//! carries the sent draft, every draft on the page is sent or withdrawn, and the page has no open question. The test of
//! an unsent card also holds back the page-answer close of `features/web_reply`, through the drafts service.

use std::path::{Path, PathBuf};

use charliebot_html::dom::parse_dom;
use charliebot_html::draft_card::{DraftLink, draft_cards};
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageAnswerClose;
use charliebot_store::draft_origin::DraftLogs;

use crate::log::{self, DraftState};

/// The ids of the items of `session_id` that the send of `sent` closes. `sent` names the session that holds the draft,
/// and counts as sent before its record is in the log.
pub(crate) async fn closed_items(
  features: &FeatureContext,
  close: &PageAnswerClose,
  session_id: &str,
  sent: &DraftLink,
) -> anyhow::Result<Vec<String>> {
  let mut logs = DraftLogs::new();
  let mut ids = Vec::new();
  for (item_id, page) in (close.takeoff_pages)(features, session_id).await? {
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
  Ok(settled_cards(features, &mut DraftLogs::new(), cards, None)?.is_some())
}

async fn page_is_done(
  features: &FeatureContext,
  logs: &mut DraftLogs,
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
/// withdrawn where its state is held, a draft that no log holds included. `sending` counts as sent, and `Some(true)`
/// says that a card carries it.
fn settled_cards(
  features: &FeatureContext,
  logs: &mut DraftLogs,
  cards: Vec<DraftLink>,
  sending: Option<&DraftLink>,
) -> anyhow::Result<Option<bool>> {
  let mut carries = false;
  for card in cards {
    // A replaced draft stands for the newest one that replaced it, which is what its card sends.
    let mut draft_id = card.draft_id;
    let (holder, state) = loop {
      let (holder, held) = features.store.draft_log(logs, &card.session_id, &draft_id)?;
      let mut state = log::state(held.iter(), &draft_id).map(|(_, state)| state);
      // A replacement that a copy registered leaves the old draft withdrawn where it is held. The copy's own log names
      // the new one, which its page must still wait for.
      if holder != card.session_id && state == Some(DraftState::Withdrawn) {
        let own = log::state(logs[&card.session_id].iter(), &draft_id);
        if let Some((_, replaced @ DraftState::Replaced { .. })) = own {
          state = Some(replaced);
        }
      }
      match state {
        Some(DraftState::Replaced { replaced_by }) => draft_id = replaced_by,
        state => break (holder, state),
      }
    };
    if sending.is_some_and(|sent| holder == sent.session_id && draft_id == sent.draft_id) {
      carries = true;
    } else if !matches!(state, Some(DraftState::Sent { .. } | DraftState::Withdrawn)) {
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
