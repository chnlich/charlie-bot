//! The opening contract of the pages that answer a request (debug, explain and understanding). The first block of
//! `main` is the requester's verbatim words in `blockquote.asked`, outside every fold. Its `data-kind` names the event
//! kind that holds the words, and its source link names the session. The words must match a message of that kind in
//! that session. The matching is `charliebot_store::requester_quotes`, which `charliebot delegate` also runs for a task
//! spec's Requester Words.

use std::path::Path;

use charliebot_core::{str_methods, text_repr};
use charliebot_store::requester_quotes::{RequesterKind, quote_in_events, session_chat_events};
use url::Url;
use uuid::Uuid;

use crate::assertion_outcome::AssertionOutcome;
use charliebot_html::dom::{Child, Element, element_text, find, folded_ancestor};

/// The assertion name that `artifact check` prints for this contract.
pub(crate) const REQUESTER_OPENING: &str = "requester-opening";

/// The most characters of the words that a failure message quotes.
const SNIPPET_CHARS: usize = 80;

const NO_MAIN: &str = "the page has no main element, so it has no opening words: add a main whose first block is \
  the requester's words in blockquote.asked";
const MISSING: &str = "main has no blockquote.asked: open main with the requester's verbatim words in a \
  blockquote.asked, then one plain restatement of the request";
const FOLDED: &str = "the requester's words (blockquote.asked) sit inside a details fold: move the blockquote out of \
  every details, to the first block of main";
const FIRST_FIX: &str = "move blockquote.asked to the first block of main, before any other block";
const KIND_FIX: &str =
  "set data-kind to the kind of event that holds the words: user, agent, scheduled or thread";
const NO_LINK: &str = "blockquote.asked has no source link to its session: link the session that holds the words \
  with a ?session=<full session id> query";
const LINK_FIX: &str = "use the full session id in the source link's ?session= query";
const EMPTY: &str = "blockquote.asked holds no words outside its source link: put the requester's verbatim words in \
  the blockquote";
const NO_LOG_FIX: &str = "quote a message of the session that the source link names";
const NOT_FOUND_FIX: &str =
  "copy the message text exactly, or name the session whose message holds it";

/// The opening contract's outcomes: one failing outcome per problem, or one passing outcome when the page meets the
/// contract.
pub(crate) fn check(nodes: &[Element], home: &Path) -> anyhow::Result<Vec<AssertionOutcome>> {
  let problems = problems(nodes, home)?;
  if problems.is_empty() {
    return Ok(vec![outcome(true, String::new())]);
  }
  Ok(problems.into_iter().map(|problem| outcome(false, problem)).collect())
}

fn outcome(passed: bool, detail: String) -> AssertionOutcome {
  AssertionOutcome { name: REQUESTER_OPENING.to_owned(), passed, detail }
}

fn problems(nodes: &[Element], home: &Path) -> anyhow::Result<Vec<String>> {
  let Some(&main) = find(nodes, 0, "main", &[]).first() else {
    return Ok(vec![NO_MAIN.to_owned()]);
  };
  let quote = find(nodes, main, "blockquote", &["asked"]).first().copied();
  let mut problems = Vec::new();
  if quote.is_none() {
    problems.push(MISSING.to_owned());
  }
  problems.extend(first_content_problem(nodes, main, quote));
  let Some(quote) = quote else {
    return Ok(problems);
  };
  if folded_ancestor(nodes, quote, None) {
    problems.push(FOLDED.to_owned());
  }
  match requester_words(nodes, quote) {
    Ok(words) => problems.extend(match_problem(home, &words)?),
    Err(problem) => problems.push(problem),
  }
  Ok(problems)
}

/// The problem when the first block of `main` is not the quote, or `None` when it is.
fn first_content_problem(nodes: &[Element], main: usize, quote: Option<usize>) -> Option<String> {
  let first = first_content(nodes, main);
  if quote.is_some_and(|quote| first == Some(Content::Element(quote))) {
    return None;
  }
  let found = match first {
    None => "nothing".to_owned(),
    Some(Content::Text) => "text".to_owned(),
    Some(Content::Element(index)) => describe(nodes, index),
  };
  Some(format!("the first content of main is {found}, not the requester's words: {FIRST_FIX}"))
}

/// The first block that a reader sees in `main`: an element, or text that is not blank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Content {
  Element(usize),
  Text,
}

fn first_content(nodes: &[Element], main: usize) -> Option<Content> {
  nodes[main].children.iter().find_map(|child| match child {
    Child::Element(index) => Some(Content::Element(*index)),
    Child::Text(text) if !str_methods::collapse_whitespace(text).is_empty() => Some(Content::Text),
    Child::Text(_) => None,
  })
}

/// An element's tag and classes, such as `div.callout.warn`, for the message that names the first content.
fn describe(nodes: &[Element], index: usize) -> String {
  let mut classes: Vec<&str> = nodes[index].classes.iter().map(String::as_str).collect();
  classes.sort_unstable();
  let suffix: String = classes.iter().map(|class| format!(".{class}")).collect();
  format!("{}{suffix}", nodes[index].tag)
}

/// The words a quote holds: their text, the kind of event they come from, and the session that holds them.
pub(crate) struct RequesterWords {
  pub(crate) text: String,
  pub(crate) kind: RequesterKind,
  pub(crate) session: String,
}

fn requester_words(nodes: &[Element], quote: usize) -> Result<RequesterWords, String> {
  let kind = nodes[quote]
    .attrs
    .get("data-kind")
    .and_then(Option::as_deref)
    .and_then(RequesterKind::parse)
    .ok_or_else(|| format!("blockquote.asked has no valid data-kind: {KIND_FIX}"))?;
  let session = source_session(nodes, quote)?;
  let text = quoted_text(nodes, quote);
  if text.is_empty() {
    return Err(EMPTY.to_owned());
  }
  Ok(RequesterWords { text, kind, session })
}

/// The full session id in the `session` query of the first link inside the quote.
fn source_session(nodes: &[Element], quote: usize) -> Result<String, String> {
  let session = find(nodes, quote, "a", &[]).into_iter().find_map(|link| {
    let href = nodes[link].attrs.get("href").and_then(Option::as_deref)?;
    Url::parse(href)
      .ok()?
      .query_pairs()
      .find(|(key, _)| key == "session")
      .map(|(_, value)| value.into_owned())
  });
  let Some(session) = session else {
    return Err(NO_LINK.to_owned());
  };
  match Uuid::try_parse(&session) {
    Ok(_) => Ok(session),
    Err(_) => {
      Err(format!("the source link names {session}, which is not a full session id: {LINK_FIX}"))
    }
  }
}

/// The quote's words: its text outside the source link's `span.src`, whitespace collapsed, and without one outer pair
/// of 「」.
fn quoted_text(nodes: &[Element], quote: usize) -> String {
  let mut text = String::new();
  for child in &nodes[quote].children {
    match child {
      Child::Text(part) => text.push_str(part),
      Child::Element(index) if nodes[*index].classes.contains("src") => {}
      Child::Element(index) => text.push_str(&element_text(nodes, *index)),
    }
  }
  let collapsed = str_methods::collapse_whitespace(&text);
  collapsed
    .strip_prefix('「')
    .and_then(|rest| rest.strip_suffix('」'))
    .unwrap_or(collapsed.as_str())
    .to_owned()
}

/// The problem with `words` against the chat log of their session, or `None` when a message of their kind holds them.
fn match_problem(home: &Path, words: &RequesterWords) -> anyhow::Result<Option<String>> {
  let session = &words.session;
  let Some(events) = session_chat_events(home, session)? else {
    return Ok(Some(format!(
      "session {session} has no chat log under this home, so the words cannot be checked: {NO_LOG_FIX}"
    )));
  };
  if quote_in_events(&events, words.kind, &words.text) {
    return Ok(None);
  }
  let snippet: String = words.text.chars().take(SNIPPET_CHARS).collect();
  Ok(Some(format!(
    "no {} event of session {session} holds {} verbatim (whitespace may differ): {NOT_FOUND_FIX}",
    words.kind.name(),
    text_repr::str_repr(&snippet)
  )))
}

/// Test fixtures that the artifact-check tests share: a home that holds requester words, and the opening block that
/// quotes them.
#[cfg(test)]
pub(crate) mod fixtures {
  use std::fs;

  use charliebot_core::config;
  use charliebot_store::layout;
  use serde_json::json;
  use tempfile::TempDir;

  use super::{RequesterKind, requester_words};
  use charliebot_html::dom::{find, parse_dom};

  pub(crate) const SESSION: &str = "11111111-2222-4333-8444-555555555555";
  pub(crate) const WORDS: &str = "keep the routing simple, then explain it";

  /// A home whose session `session` holds one event of `kind` whose content is `content`.
  pub(crate) fn home_with_event(session: &str, kind: &str, content: &str) -> TempDir {
    let home = tempfile::tempdir().expect("a temp home");
    let session_dir = config::sessions_dir_in(home.path()).join(session);
    fs::create_dir_all(layout::data_dir(&session_dir)).expect("the data directory is created");
    let event = json!({"type": kind, "content": content});
    fs::write(layout::chat_events_path(&session_dir), format!("{event}\n"))
      .expect("the chat log is written");
    home
  }

  /// The opening block of a page: the words in a `blockquote.asked` of `kind`, linked to `session`, then one
  /// restatement.
  pub(crate) fn opening_block(session: &str, kind: &str, words: &str) -> String {
    format!(
      concat!(
        r#"<blockquote class="asked" data-kind="{kind}">「{words}」<span class="src"> "#,
        r#"<a href="https://charliebot.example/?session={session}">example · {short}</a></span></blockquote>"#,
        r#"<p data-nolabel>The request in plain words.</p>"#,
      ),
      kind = kind,
      words = words,
      session = session,
      short = &session[..8]
    )
  }

  /// A home whose session holds, as a user message, the words that open `source`'s main.
  pub(crate) fn home_with_opening_words(source: &str) -> TempDir {
    let nodes = parse_dom(source).expect("the page parses");
    let main = find(&nodes, 0, "main", &[]).first().copied().expect("the page has a main");
    let quote = find(&nodes, main, "blockquote", &["asked"])
      .first()
      .copied()
      .expect("main opens with a blockquote");
    let words = requester_words(&nodes, quote).expect("the opening's words parse");
    assert_eq!(words.kind, RequesterKind::User, "the fixture writes user messages");
    home_with_event(&words.session, "user", &words.text)
  }
}

#[cfg(test)]
mod tests {
  use super::fixtures::{SESSION, WORDS, home_with_event, opening_block};
  use super::*;
  use charliebot_html::dom::parse_dom;

  fn page(main: &str) -> String {
    format!(
      "<!doctype html><html><head><style></style></head><body><main>{main}</main></body></html>"
    )
  }

  fn run(source: &str, home: &Path) -> Vec<AssertionOutcome> {
    check(&parse_dom(source).expect("the page parses"), home).expect("the check runs")
  }

  /// The detail of each failing outcome.
  fn failures(outcomes: &[AssertionOutcome]) -> Vec<String> {
    outcomes
      .iter()
      .filter(|outcome| !outcome.passed)
      .map(|outcome| outcome.detail.clone())
      .collect()
  }

  #[test]
  fn the_exact_words_of_a_session_message_pass() {
    let home = home_with_event(SESSION, "user", &format!("please {WORDS} today"));
    let outcomes = run(&page(&opening_block(SESSION, "user", WORDS)), home.path());
    assert!(outcomes.iter().all(|outcome| outcome.passed), "{outcomes:#?}");
  }

  #[test]
  fn words_that_differ_by_one_character_from_the_session_message_fail() {
    let home = home_with_event(SESSION, "user", &format!("please {WORDS} today"));
    let off_by_one = WORDS.replace("explain it", "explain its");
    let failed = failures(&run(&page(&opening_block(SESSION, "user", &off_by_one)), home.path()));
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(failed[0].contains("no user event of session"), "{}", failed[0]);
  }

  #[test]
  fn words_whose_whitespace_differs_from_the_message_pass() {
    let home = home_with_event(SESSION, "user", "keep  the routing\nsimple, then explain it");
    let outcomes = run(&page(&opening_block(SESSION, "user", WORDS)), home.path());
    assert!(outcomes.iter().all(|outcome| outcome.passed), "{outcomes:#?}");
  }

  #[test]
  fn a_page_without_a_quote_in_main_fails_as_missing() {
    let home = tempfile::tempdir().expect("a temp home");
    let failed = failures(&run(&page("<p>The conclusion comes first.</p>"), home.path()));
    assert!(failed.iter().any(|detail| detail == MISSING), "{failed:#?}");
    assert!(
      failed.iter().any(|detail| detail.contains("the first content of main is p,")),
      "{failed:#?}"
    );
  }

  #[test]
  fn a_quote_inside_a_details_fails_as_folded_and_as_not_first() {
    let home = home_with_event(SESSION, "user", WORDS);
    let main = format!(
      concat!(
        r#"<div class="callout warn"><p>Revision.</p></div>"#,
        r#"<details class="details-layer"><summary>Words</summary>{opening}</details>"#,
      ),
      opening = opening_block(SESSION, "user", WORDS)
    );
    let failed = failures(&run(&page(&main), home.path()));
    assert!(failed.iter().any(|detail| detail == FOLDED), "{failed:#?}");
    assert!(
      failed.iter().any(|detail| detail.contains("the first content of main is div.callout.warn")),
      "{failed:#?}"
    );
  }

  #[test]
  fn the_defective_debug_fixture_fails_naming_the_missing_quote() {
    let home = tempfile::tempdir().expect("a temp home");
    let source = include_str!("../tests/data/debug_defective_opening.html");
    let failed = failures(&run(source, home.path()));
    assert!(failed.iter().any(|detail| detail == MISSING), "{failed:#?}");
    assert!(
      failed.iter().any(|detail| detail.contains("the first content of main is div.callout.warn")),
      "{failed:#?}"
    );
  }

  #[test]
  fn a_quote_with_an_unknown_kind_fails_naming_the_kinds() {
    let home = home_with_event(SESSION, "user", WORDS);
    let failed = failures(&run(&page(&opening_block(SESSION, "chat", WORDS)), home.path()));
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(
      failed[0].contains("no valid data-kind")
        && failed[0].contains("user, agent, scheduled or thread")
    );
  }

  #[test]
  fn a_source_link_that_is_not_a_full_session_id_fails() {
    let home = home_with_event(SESSION, "user", WORDS);
    let failed = failures(&run(&page(&opening_block("11111111", "user", WORDS)), home.path()));
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(failed[0].contains("not a full session id"), "{}", failed[0]);
  }

  #[test]
  fn a_session_without_a_chat_log_fails_naming_the_session() {
    let home = tempfile::tempdir().expect("a temp home");
    let failed = failures(&run(&page(&opening_block(SESSION, "user", WORDS)), home.path()));
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(failed[0].contains(SESSION) && failed[0].contains("no chat log"), "{}", failed[0]);
  }

  #[test]
  fn the_words_match_only_an_event_of_their_kind() {
    let home = home_with_event(SESSION, "agent_message", WORDS);
    let failed = failures(&run(&page(&opening_block(SESSION, "user", WORDS)), home.path()));
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(failed[0].contains("no user event"), "{}", failed[0]);
  }
}
