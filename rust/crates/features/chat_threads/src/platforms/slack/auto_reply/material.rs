//! The material the writer reads: each admitted source as one numbered item. The writer and the checker read the same
//! list, and a citation outside it fails the run.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::Serialize;

use super::decision::{Source, SourceKind};
use super::ts::SlackTs;

/// The most characters one job item shows the writer. A job item is one status line or one log chunk, and each log chunk
/// holds this many characters at most.
pub const MAX_ITEM_CHARS: usize = 1_000;

/// The most characters one item of `kind` shows the writer, so one long source cannot crowd out the rest. A repository
/// file holds the passages of a long document, and a decision reads only a few files, so it gets more.
pub fn limit(kind: SourceKind) -> usize {
  match kind {
    SourceKind::JobStatus | SourceKind::JobLog => MAX_ITEM_CHARS,
    SourceKind::GithubCode => 12_000,
    _ => 6_000,
  }
}

/// One source's text, with the kind and the link the reply cites it by. A context-only item is the current
/// conversation's own AI posts: the writer may read it, but a reply cannot rest on it. A job item names the host it was
/// read from, because two hosts may hold the same job id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
  pub kind: SourceKind,
  pub text: String,
  pub link: Option<String>,
  /// When the source said it.
  pub time: SlackTs,
  pub context_only: bool,
  pub host: Option<String>,
}

/// One item as the writer and the checker read it: a JSON object, so that the text's quotes and line breaks stay
/// inside its string and cannot end the list.
#[derive(Clone, Debug, Serialize)]
pub struct Rendered {
  pub n: usize,
  pub kind: &'static str,
  pub link: Option<String>,
  /// When the source said it, as RFC 3339 in UTC.
  pub time: String,
  pub host: Option<String>,
  pub text: String,
}

/// One source whose newer material was left out, as the writer and the checker read it: the kind and what identifies
/// the newer material, so a model can tell which part of the message it could bear on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Newer {
  pub kind: &'static str,
  pub hint: String,
}

/// The most newer-left-out sources the prompts name.
const MAX_NEWER: usize = 12;
/// The most characters one newer hint keeps.
const MAX_HINT_CHARS: usize = 200;

/// The admitted items, and the newer material that was left out.
#[derive(Default)]
pub struct Material {
  items: Vec<Item>,
  newer: Vec<(SourceKind, String)>,
}

impl Material {
  pub fn admit(&mut self, item: Item) {
    self.items.push(item);
  }

  /// Records that a source of `kind` had material newer than the as-of time, which stays out of the items. `hint`
  /// identifies the newer material: a file, an issue or a search hit.
  pub fn note_newer(&mut self, kind: SourceKind, hint: &str) {
    if self.newer.len() == MAX_NEWER {
      return;
    }
    let hint: String = hint.chars().take(MAX_HINT_CHARS).collect();
    if !self.newer.iter().any(|(held, text)| *held == kind && *text == hint) {
      self.newer.push((kind, hint));
    }
  }

  /// The kinds whose newer material was left out, each once, for the decision's record.
  pub fn newer_kinds(&self) -> Vec<SourceKind> {
    let mut kinds = Vec::new();
    for (kind, _) in &self.newer {
      if !kinds.contains(kind) {
        kinds.push(*kind);
      }
    }
    kinds
  }

  /// The newer-left-out sources as the writer and the checker read them.
  pub fn newer_rendered(&self) -> Vec<Newer> {
    self.newer.iter().map(|(kind, hint)| Newer { kind: kind.label(), hint: hint.clone() }).collect()
  }

  /// Whether any item is a source the reply may rest on.
  pub fn has_source(&self) -> bool {
    self.items.iter().any(is_shared_source)
  }

  /// The items, numbered from 1, each text cut to the writer's limit.
  pub fn rendered(&self) -> Result<Vec<Rendered>> {
    self
      .items
      .iter()
      .enumerate()
      .map(|(index, item)| {
        Ok(Rendered {
          n: index + 1,
          kind: item.kind.label(),
          link: item.link.clone(),
          time: item.time.rfc3339()?,
          host: item.host.clone(),
          text: item.text.chars().take(limit(item.kind)).collect(),
        })
      })
      .collect()
  }

  /// The sources of the 1-based item numbers `used`: only the shared ones, so a number that names
  /// the conversation alone yields none. A number outside the list fails the run.
  pub fn sources(&self, used: &[usize]) -> Result<Vec<Source>> {
    Ok(
      self
        .cited(used)?
        .into_iter()
        .filter(|item| is_shared_source(item))
        .map(|item| Source { kind: item.kind, link: item.link.clone() })
        .collect(),
    )
  }

  /// The full text of each shared source that the numbers `used` cite. A reply may name a private
  /// system only when one of these holds the name.
  pub fn shared_texts(&self, used: &[usize]) -> Result<Vec<String>> {
    Ok(
      self
        .cited(used)?
        .into_iter()
        .filter(|item| is_shared_source(item))
        .map(|item| item.text.clone())
        .collect(),
    )
  }

  /// The items of the 1-based numbers `used`, each once and in list order. A number outside the list fails the run.
  fn cited(&self, used: &[usize]) -> Result<Vec<&Item>> {
    let numbers: BTreeSet<usize> = used.iter().copied().collect();
    numbers
      .into_iter()
      .map(|number| {
        if number == 0 || number > self.items.len() {
          bail!(
            "the writer cites material [{number}], which is not in the list of {}",
            self.items.len()
          );
        }
        Ok(&self.items[number - 1])
      })
      .collect()
  }
}

/// A shared source: an item that is not context only and is not the conversation's own messages.
/// A reply rests on these alone.
fn is_shared_source(item: &Item) -> bool {
  !item.context_only && item.kind != SourceKind::Conversation
}

#[cfg(test)]
mod tests {
  use super::{Item, Material, Newer};
  use crate::platforms::slack::auto_reply::decision::SourceKind;
  use crate::platforms::slack::auto_reply::ts::SlackTs;

  fn item(kind: SourceKind, text: &str) -> Item {
    Item {
      kind,
      text: text.to_string(),
      link: Some(format!("https://example.test/{text}")),
      time: SlackTs::from_secs(1_765_800_000),
      context_only: false,
      host: None,
    }
  }

  #[test]
  fn citations_resolve_to_their_items_and_outside_numbers_fail() {
    let mut material = Material::default();
    material.admit(item(SourceKind::Conversation, "first"));
    material.admit(item(SourceKind::GithubPull, "second"));
    let sources = material.sources(&[2, 2]).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].kind, SourceKind::GithubPull);
    assert!(material.sources(&[3]).is_err());
    assert!(material.sources(&[0]).is_err());
  }

  #[test]
  fn a_context_only_item_is_never_a_source() {
    let mut material = Material::default();
    material.admit(Item { context_only: true, ..item(SourceKind::Conversation, "ai post") });
    assert!(material.sources(&[1]).unwrap().is_empty());
    assert!(material.shared_texts(&[1]).unwrap().is_empty());
  }

  #[test]
  fn a_shared_text_is_a_cited_item_that_is_not_the_conversation() {
    let mut material = Material::default();
    material.admit(item(SourceKind::Conversation, "the asker's message"));
    material.admit(item(SourceKind::SlackSearch, "the public post"));
    assert_eq!(material.shared_texts(&[1, 2]).unwrap(), vec!["the public post".to_string()]);
    assert!(material.shared_texts(&[3]).is_err());
  }

  #[test]
  fn a_reply_that_cites_only_the_conversation_has_no_source() {
    let mut material = Material::default();
    material.admit(item(SourceKind::Conversation, "the asker's message"));
    assert!(!material.has_source());
    assert!(material.sources(&[1]).unwrap().is_empty());
    assert!(material.shared_texts(&[1]).unwrap().is_empty());
  }

  #[test]
  fn newer_sources_are_recorded_once_and_stay_out_of_the_items() {
    let mut material = Material::default();
    material.note_newer(SourceKind::SlackSearch, "a hit");
    material.note_newer(SourceKind::SlackSearch, "a hit");
    material.note_newer(SourceKind::GithubCode, "org/repo file.rs");
    assert_eq!(material.newer_kinds(), vec![SourceKind::SlackSearch, SourceKind::GithubCode]);
    assert_eq!(
      material.newer_rendered(),
      vec![
        Newer { kind: "slack_search", hint: "a hit".to_string() },
        Newer { kind: "github_code", hint: "org/repo file.rs".to_string() },
      ]
    );
    assert!(material.rendered().unwrap().is_empty());
  }
}
