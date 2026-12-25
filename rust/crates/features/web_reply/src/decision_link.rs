//! The link of each Waiting on you item. A status set stores an item only when its link is a decision page: a waiting,
//! plan, understanding, debug or sitrep artifact page. The genre of a page comes from its file name, read through the
//! registry from `features/artifacts`. Two links are the action itself and stay as they are: a login row and a sudo
//! request on the `/host-auth` page. A draft card link is refused: the item links a waiting page that carries the card. A `read` item is exempt: its link is the page or document the session
//! handed the user, which `waiting_kind::refuse_bad_read_links` checks instead.
//!
//! The decision items of one session also link at most `MAX_QUESTION_PAGES` pages, so the user answers on one page
//! rather than on one page per question. A set that adds a decision item past that is refused.

use std::collections::HashSet;

use axum::http::StatusCode;
use charliebot_compat::file_urls;
use charliebot_core::artifact_genre::Genre;
use charliebot_services::FeatureContext;
use charliebot_services::hooks::PageGenreFn;

use crate::login_wait;
use crate::metadata::WaitingItem;
use crate::reply::WebReplyError;
use crate::waiting_kind;

/// The genres whose page decides a Waiting on you item, by file-name prefix. An `explain` page decides nothing.
const DECISION_GENRES: [Genre; 5] =
  [Genre::Waiting, Genre::Plan, Genre::Understanding, Genre::Debug, Genre::Sitrep];
/// The most pages a session's decision items link while a set adds one.
const MAX_QUESTION_PAGES: usize = 2;
/// What to do about a refused pile of question pages, complete for an agent that has not read the rule.
const PAGE_TO_MERGE: &str = "Write one waiting page (`charliebot artifact wrap --genre waiting`) that holds every \
  open question once. Before you write it, read the pull request, ticket, folder or job behind each question again, and \
  state on the page when you read it. Drop each question that the new facts or the user's earlier choices settle. Name \
  on the page the pages it replaces. Then store the items with that page as their link.";
/// The session route that a draft card names: `/?session=<id>#draft-<id>`.
const DRAFT_FRAGMENT_PREFIX: &str = "draft-";
/// The page that each refused item needs, named once after the refused items.
const PAGE_TO_ADD: &str = "Link each item to its own decision page: a waiting page \
  (`artifacts/waiting_<slug>.html`, written with `charliebot artifact wrap --genre waiting`), or the plan, understanding, \
  debug or sitrep page that holds the decision. A review item links its delivery sitrep page, which links the diff or \
  PR. The host login row `/host-auth#login:<name>` and the sudo request `/host-auth#sudo:<id>` stay as they are.";

/// Refuse a Waiting on you list that holds an item whose link is neither a decision page nor an action link. The
/// refusal names each refused item with its reason and the page to add; the caller stores nothing.
pub(crate) fn refuse_non_decision_links(
  features: &FeatureContext,
  items: &[WaitingItem],
) -> Result<(), WebReplyError> {
  if items.is_empty() {
    return Ok(());
  }
  let page_genre = features.hooks.page_genre_reader().map_err(WebReplyError::Failed)?;
  let refusals: Vec<String> = items
    .iter()
    .enumerate()
    .filter(|(_, item)| !waiting_kind::is_read(item))
    .filter_map(|(index, item)| {
      judge_link(item.link.as_deref(), page_genre)
        .err()
        .map(|reason| format!("- waiting.{index} {:?} {reason}", item.text))
    })
    .collect();
  if refusals.is_empty() {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "Waiting on you items must link their own decision page; nothing was stored:\n{}\n{PAGE_TO_ADD}",
      refusals.join("\n")
    ),
  ))
}

/// Refuse decision items that link more than `MAX_QUESTION_PAGES` different pages. A page is its host file, whatever
/// the fragment; the action links on `/host-auth` are no page. The caller passes decision items only, after
/// `refuse_non_decision_links`, and only for a set that adds one.
pub(crate) fn refuse_scattered_questions(items: &[WaitingItem]) -> Result<(), WebReplyError> {
  let mut pages = HashSet::new();
  let mut open = Vec::new();
  for item in items {
    let link = item.link.as_deref();
    if login_wait::login_target_name(link).is_some() || login_wait::sudo_target_id(link).is_some() {
      continue;
    }
    if let Some(page) = file_urls::host_file(link).map_err(anyhow::Error::msg)? {
      pages.insert(page);
      open.push(format!("- {:?} {}", item.text, link.unwrap_or_default()));
    }
  }
  if pages.len() <= MAX_QUESTION_PAGES {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "The open questions would be spread over {} pages; nothing was stored:\n{}\n{PAGE_TO_MERGE}",
      pages.len(),
      open.join("\n")
    ),
  ))
}

/// `Ok` when the link may stand on a Waiting on you item. `Err` carries the reason the link is refused, as the refusal
/// line finishes the sentence `- waiting.<n> "<text>" <reason>`.
fn judge_link(link: Option<&str>, page_genre: PageGenreFn) -> Result<(), String> {
  let Some(link) = link else {
    return Err("has no link".to_string());
  };
  if login_wait::login_target_name(Some(link)).is_some()
    || login_wait::sudo_target_id(Some(link)).is_some()
  {
    return Ok(());
  }
  if is_draft_card(link) {
    return Err(format!(
      "links the draft card {link:?}; link a waiting page that carries the card: the link that the draft command \
       prints, with class=\"draft-card\""
    ));
  }
  decision_page_reason(link, page_genre)
}

/// `Ok` when the link names a decision page: its file name's genre, read through `page_genre`, is a decision genre. A
/// login row, a sudo request and a draft card are not decision pages: `judge_link` accepts the first two and refuses
/// the third with its own reason. `Err` carries the reason the link is refused, which finishes the sentence
/// `... <reason>`.
pub(crate) fn decision_page_reason(link: &str, page_genre: PageGenreFn) -> Result<(), String> {
  if login_wait::resolve_link(link).is_some_and(|url| url.path() == file_urls::DIFF_PAGE_PATH) {
    return Err(format!(
      "links the diff page {link:?}, which is not a decision page; a review item links its delivery sitrep page, \
       which links the diff"
    ));
  }
  match file_urls::host_file(Some(link)) {
    Err(error) => Err(format!("links {link:?}, which cannot be read as a link: {error}")),
    Ok(Some(page)) => match page_genre(&page) {
      Some(genre) if DECISION_GENRES.iter().any(|decision| decision.as_str() == genre) => Ok(()),
      Some(genre) => {
        Err(format!("links {link:?}, a page of genre {genre}, which is not a decision page"))
      }
      None => Err(format!("links {link:?}, which is not a decision page")),
    },
    Ok(None) => Err(format!("links {link:?}, which is not a decision page")),
  }
}

/// Whether the link is a draft card, relative or absolute: a session page's `draft-<id>` fragment, with a session in
/// its query.
fn is_draft_card(link: &str) -> bool {
  let Some(url) = login_wait::resolve_link(link) else {
    return false;
  };
  url.path() == "/"
    && url.query_pairs().any(|(key, value)| key == "session" && !value.is_empty())
    && url
      .fragment()
      .and_then(|fragment| fragment.strip_prefix(DRAFT_FRAGMENT_PREFIX))
      .is_some_and(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::*;

  /// The genre of a page by its file-name prefix, as `features/artifacts` reads it.
  fn genre_of(page: &Path) -> Option<&'static str> {
    let name = page.file_name()?.to_str()?;
    ["waiting", "plan", "understanding", "debug", "sitrep", "explain"]
      .into_iter()
      .find(|genre| name.starts_with(&format!("{genre}_")))
  }

  fn refusal(link: &str) -> String {
    judge_link(Some(link), genre_of).expect_err("the link is refused")
  }

  #[test]
  fn a_decision_page_of_each_decision_genre_stands() {
    for genre in DECISION_GENRES {
      let link =
        format!("/absolute_filepath/srv/charliebot/sessions/s1/artifacts/{genre}_topic_v1.html");
      assert_eq!(judge_link(Some(&link), genre_of), Ok(()), "{link}");
    }
  }

  #[test]
  fn an_explain_page_or_a_page_without_a_genre_is_not_a_decision_page() {
    let explain =
      refusal("/absolute_filepath/srv/charliebot/sessions/s1/artifacts/explain_topic_v1.html");
    assert!(explain.contains("a page of genre explain, which is not a decision page"), "{explain}");
    let bare = refusal("/absolute_filepath/srv/charliebot/notes/linked-page.html");
    assert!(bare.contains("is not a decision page"), "{bare}");
  }

  #[test]
  fn a_pull_request_a_session_route_and_an_external_link_are_not_decision_pages() {
    for link in ["https://github.com/example/project/pull/1", "/?session=synthetic", "/host-auth"] {
      assert!(refusal(link).contains("is not a decision page"), "{link}");
    }
  }

  #[test]
  fn a_diff_link_names_the_delivery_sitrep_page() {
    let reason = refusal("/diff?repo=~/workspace/project&base=abc~1&head=abc");
    assert!(reason.contains("the diff page") && reason.contains("sitrep page"), "{reason}");
  }

  #[test]
  fn the_host_auth_links_stay_as_they_are() {
    for link in ["/host-auth#login:rancher", "/host-auth#sudo:sr_a1b2c3d4e5f6"] {
      assert_eq!(judge_link(Some(link), genre_of), Ok(()), "{link}");
    }
  }

  #[test]
  fn a_draft_card_link_is_refused_and_names_the_page_it_needs() {
    for link in ["/?session=abc#draft-d1", "https://host.invalid/?session=abc#draft-d1"] {
      let reason = refusal(link);
      assert!(reason.contains("draft card"), "{link}: {reason}");
      assert!(reason.contains("class=\"draft-card\""), "{link}: {reason}");
    }
  }

  #[test]
  fn a_session_route_without_a_complete_draft_card_is_refused() {
    for link in [
      "/?session=abc",
      "/?session=abc#notes",
      "/?session=abc#draft-",
      "/?session=#draft-d1",
      "https://host.invalid/?session=abc",
      "https://host.invalid/?session=abc#draft-",
    ] {
      assert!(refusal(link).contains("is not a decision page"), "{link}");
    }
  }

  #[test]
  fn an_item_with_no_link_is_refused() {
    assert_eq!(judge_link(None, genre_of), Err("has no link".to_string()));
  }
}
