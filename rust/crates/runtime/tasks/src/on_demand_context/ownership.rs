//! Which words a memory entry's title may use as match triggers. A repository, topic, skill or single-segment entry owns
//! its name, so another entry's title does not claim that name. A hyphen-prefix that begins the names of two or more
//! repositories or topics names an organization shared by several sources, so no single entry claims it either. An
//! entry keeps the words that name its own topic or slug.

use std::collections::{BTreeMap, BTreeSet};

use super::triggers::{is_usable_name, normalize, skill_triggers, title_entities};

/// The names that one scan's sources own, and the organization prefixes that more than one of them shares.
pub struct Ownership {
  /// The normalized names of the repositories, topics, skills and single-segment memory entries, plus the tool of each
  /// `using-<tool>` skill.
  owned: BTreeSet<String>,
  /// The first hyphen-segment of at least two distinct repository or topic names.
  shared_prefixes: BTreeSet<String>,
}

impl Ownership {
  /// The ownership of a scan: its repositories and topics, the names of its skills, and the slugs of its master memory
  /// entries, of which only the single-segment slugs are owned.
  pub fn new(
    repos: &BTreeSet<String>,
    topics: &BTreeSet<String>,
    skills: &[&str],
    memory_slugs: &[&str],
  ) -> Self {
    let mut owned = BTreeSet::new();
    let mut names_by_prefix: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in repos.iter().chain(topics) {
      let name = normalize(name);
      owned.insert(name.clone());
      let prefix = name.split('-').next().unwrap_or_default().to_string();
      names_by_prefix.entry(prefix).or_default().insert(name);
    }
    for slug in memory_slugs {
      let slug = normalize(slug);
      if !slug.contains('-') {
        owned.insert(slug);
      }
    }
    for skill in skills {
      owned.extend(skill_triggers(skill));
    }
    let shared_prefixes = names_by_prefix
      .into_iter()
      .filter(|(_, names)| names.len() >= 2)
      .map(|(prefix, _)| prefix)
      .collect();
    Self { owned, shared_prefixes }
  }

  /// The match triggers of a memory entry in `topic` with the given slug and title. The slug names the entry when it is
  /// a usable name. A title entity names it unless the entity is a shared organization prefix, or another source owns
  /// the entity and the entry keeps it as its own topic, its own slug, or the leading segment of its slug.
  pub fn memory_triggers(&self, topic: &str, slug: &str, title: &str) -> BTreeSet<String> {
    let topic = normalize(topic);
    let slug = normalize(slug);
    let mut triggers = BTreeSet::new();
    if is_usable_name(&slug) {
      triggers.insert(slug.clone());
    }
    for word in title_entities(&slug, title) {
      if self.shared_prefixes.contains(&word) {
        continue;
      }
      let own = word == topic || word == slug || slug.starts_with(&format!("{word}-"));
      if own || !self.owned.contains(&word) {
        triggers.insert(word);
      }
    }
    triggers
  }
}
