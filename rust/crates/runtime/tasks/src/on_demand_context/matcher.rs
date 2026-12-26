//! The exact word-boundary matcher. A signal text names a source when one of the source's match triggers is a whole word
//! of the text, or when a topic, a repository or a skill name is. The tables come from the catalog, so the matcher holds
//! no list of repositories or clusters. Writing genres also match the kind of text being written.

use std::collections::{BTreeSet, HashSet};

use super::catalog::{Catalog, Item, Kind};
use super::triggers::{is_usable_name, normalize};

/// The path fragment that names the charlie-bot checkout, besides its directory name.
const SELF_REPO_PATH_HINT: &str = "rust/crates/";

/// The words of a signal text: maximal runs of ASCII letters, digits and hyphens, lower-cased, with `_` read as `-`.
/// A hyphen belongs to a word, so the word `charlie-bot-acc8` does not contain the word `charlie-bot`.
pub fn words_of(signals: &str) -> HashSet<String> {
  normalize(signals)
    .split(|character: char| !(character.is_ascii_alphanumeric() || character == '-'))
    .filter(|word| !word.is_empty())
    .map(str::to_string)
    .collect()
}

/// Take the words of the operator's configured name out of every item's match triggers. The operator's name appears in
/// turns about any subject, so it names no source. Topics, repositories and ranking tokens keep it.
pub fn remove_operator_name(catalog: &mut Catalog, operator_name: Option<&str>) {
  let Some(name) = operator_name else { return };
  let words = words_of(name);
  for item in &mut catalog.items {
    item.match_triggers.retain(|trigger| !words.contains(trigger));
  }
}

/// The indices of the catalog items that the signal text names, in catalog order.
///
/// A repository document matches its repository. A memory entry matches when its topic or one of its match triggers is a
/// word of the text. A global skill matches on one of its match triggers. A repository skill matches on its name, or on a
/// match trigger when its repository matches.
pub fn matched_indices(catalog: &Catalog, signals: &str) -> Vec<usize> {
  let words = words_of(signals);
  let has = |terms: &[&str]| terms.iter().any(|word| words.contains(*word));
  let writing =
    has(&["edit", "editing", "write", "writing", "update", "revise", "rewrite", "add", "create"]);
  let model_text = has(&["model-text"])
    || crate::model_text::mentions_path(signals)
    || (writing && has(&["prompt", "prompts", "skill", "skills", "rule", "rules"]));
  let explaining = (writing && has(&["html", "explanation", "explainer"]))
    || (has(&["explain", "explanation"]) && has(&["user", "user-facing"]));
  let self_hinted = signals.to_ascii_lowercase().contains(SELF_REPO_PATH_HINT);
  let repos: BTreeSet<&str> = catalog
    .repos
    .iter()
    .filter(|repo| {
      is_word(repo, &words) || (self_hinted && catalog.self_repo.as_deref() == Some(repo))
    })
    .map(String::as_str)
    .collect();
  let topics: BTreeSet<&str> =
    catalog.topics.iter().filter(|topic| is_word(topic, &words)).map(String::as_str).collect();
  catalog
    .items
    .iter()
    .enumerate()
    .filter(|(_, item)| {
      is_matched(item, &words, &repos, &topics)
        || (item.kind == Kind::GlobalSkill
          && match item.key.as_str() {
            super::catalog::MODEL_TEXT => model_text,
            "skill:writing-style/explaining" if explaining => true,
            _ => item.skill.as_deref().and_then(|name| name.split_once('/')).is_some_and(
              |(skill, genre)| signals.contains(&format!("{skill}/genres/{genre}.md")),
            ),
          })
    })
    .map(|(index, _)| index)
    .collect()
}

fn is_matched(
  item: &Item,
  words: &HashSet<String>,
  repos: &BTreeSet<&str>,
  topics: &BTreeSet<&str>,
) -> bool {
  let trigger_hit = item.match_triggers.iter().any(|trigger| words.contains(trigger.as_str()));
  let name_hit = item.skill.as_deref().is_some_and(|name| is_word(name, words));
  match item.kind {
    Kind::RepoDoc => item.repo.as_deref().is_some_and(|repo| repos.contains(repo)),
    Kind::Memory => {
      item.topic.as_deref().is_some_and(|topic| topics.contains(topic)) || trigger_hit
    }
    Kind::RepoSkill => {
      name_hit || (item.repo.as_deref().is_some_and(|repo| repos.contains(repo)) && trigger_hit)
    }
    Kind::GlobalSkill => trigger_hit,
  }
}

/// Whether a name is a usable word of the signal text: it passes [`is_usable_name`] and the text holds it as a whole
/// word.
fn is_word(name: &str, words: &HashSet<String>) -> bool {
  let name = normalize(name);
  is_usable_name(&name) && words.contains(&name)
}
