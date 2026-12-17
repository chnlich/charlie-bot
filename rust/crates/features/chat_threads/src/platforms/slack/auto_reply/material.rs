//! The material the writer reads: each admitted source as one numbered item. The writer and the checker read the same
//! list, and a citation outside it fails the run.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use serde::Serialize;

use super::decision::{Source, SourceKind};

/// The most characters one item shows the writer, so one long source cannot crowd out the rest.
pub const MAX_ITEM_CHARS: usize = 1_000;

/// One source's text, with the kind and the link the reply cites it by. A context-only item is the current
/// conversation's own AI posts: the writer may read it, but a reply cannot rest on it. A job item names the host it was
/// read from, because two hosts may hold the same job id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
  pub kind: SourceKind,
  pub text: String,
  pub link: Option<String>,
  pub context_only: bool,
  pub host: Option<String>,
}

/// One item as the writer and the checker read it: a JSON object, so that the text's quotes and line breaks stay
/// inside its string and cannot end the list.
#[derive(Debug, Serialize)]
pub struct Rendered {
  pub n: usize,
  pub kind: &'static str,
  pub link: Option<String>,
  pub host: Option<String>,
  pub text: String,
}

/// The admitted items, and the kinds whose newer material was left out.
#[derive(Default)]
pub struct Material {
  items: Vec<Item>,
  newer_kinds: Vec<SourceKind>,
}

impl Material {
  pub fn admit(&mut self, item: Item) {
    self.items.push(item);
  }

  /// Records that a source of `kind` had material newer than the as-of time, which stays out of the items.
  pub fn note_newer(&mut self, kind: SourceKind) {
    if !self.newer_kinds.contains(&kind) {
      self.newer_kinds.push(kind);
    }
  }

  pub fn newer_kinds(&self) -> Vec<SourceKind> {
    self.newer_kinds.clone()
  }

  /// The items, numbered from 1, each text cut to the writer's limit.
  pub fn rendered(&self) -> Vec<Rendered> {
    self
      .items
      .iter()
      .enumerate()
      .map(|(index, item)| Rendered {
        n: index + 1,
        kind: item.kind.label(),
        link: item.link.clone(),
        host: item.host.clone(),
        text: item.text.chars().take(MAX_ITEM_CHARS).collect(),
      })
      .collect()
  }

  /// The sources of the 1-based item numbers `used`, without the context-only items. A number outside the list fails
  /// the run.
  pub fn sources(&self, used: &[usize]) -> Result<Vec<Source>> {
    let numbers: BTreeSet<usize> = used.iter().copied().collect();
    let mut sources = Vec::new();
    for number in numbers {
      if number == 0 || number > self.items.len() {
        bail!(
          "the writer cites material [{number}], which is not in the list of {}",
          self.items.len()
        );
      }
      let item = &self.items[number - 1];
      if !item.context_only {
        sources.push(Source { kind: item.kind, link: item.link.clone() });
      }
    }
    Ok(sources)
  }
}

#[cfg(test)]
mod tests {
  use super::{Item, Material};
  use crate::platforms::slack::auto_reply::decision::SourceKind;

  fn item(kind: SourceKind, text: &str) -> Item {
    Item {
      kind,
      text: text.to_string(),
      link: Some(format!("https://example.test/{text}")),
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
  }

  #[test]
  fn newer_kinds_are_recorded_once_and_stay_out_of_the_items() {
    let mut material = Material::default();
    material.note_newer(SourceKind::SlackSearch);
    material.note_newer(SourceKind::SlackSearch);
    assert_eq!(material.newer_kinds(), vec![SourceKind::SlackSearch]);
    assert!(material.rendered().is_empty());
  }
}
