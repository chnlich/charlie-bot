//! The words that the matcher reads from a source's slug and from its title or description. A match trigger names its
//! source on its own: a turn that contains one matches the source even when the turn names no topic, repository or
//! skill. A ranking token only orders the entries of a topic that the turn already matched. The rules read the spelling
//! of the text, so the module holds no list of repositories, clusters, tools or skills.

use std::collections::BTreeSet;

/// The shortest word that a slug, a title or a skill name contributes.
const TOKEN_MIN_CHARS: usize = 4;
/// The shortest identifier in backticks, which names a tool or a cluster in a title.
const BACKTICKED_MIN_CHARS: usize = 2;
/// The shortest all-uppercase acronym that names a source.
const ACRONYM_MIN_CHARS: usize = 3;
/// Words too generic to name a source: no rule takes them as a trigger or as a ranking token.
const STOPWORDS: &[&str] = &[
  "about",
  "account",
  "action",
  "agent",
  "also",
  "approval",
  "authority",
  "body",
  "boundaries",
  "branch",
  "build",
  "change",
  "check",
  "child",
  "claude",
  "client",
  "cloud",
  "cluster",
  "code",
  "command",
  "commit",
  "compile",
  "config",
  "configuration",
  "context",
  "data",
  "default",
  "defaults",
  "deploy",
  "direction",
  "docs",
  "drafts",
  "entry",
  "environment",
  "error",
  "event",
  "experiment",
  "facts",
  "field",
  "file",
  "files",
  "flag",
  "from",
  "gateway",
  "gates",
  "guide",
  "have",
  "history",
  "host",
  "index",
  "input",
  "interface",
  "into",
  "item",
  "launch",
  "limits",
  "line",
  "list",
  "manager",
  "mapping",
  "master",
  "memory",
  "merge",
  "mode",
  "model",
  "more",
  "name",
  "note",
  "option",
  "order",
  "output",
  "parent",
  "path",
  "plan",
  "planning",
  "platform",
  "policy",
  "preferences",
  "production",
  "prompt",
  "python",
  "query",
  "queue",
  "quotas",
  "record",
  "release",
  "repo",
  "report",
  "review",
  "roadmap",
  "rollout",
  "rules",
  "save",
  "schedule",
  "schema",
  "script",
  "server",
  "session",
  "shared",
  "skill",
  "source",
  "start",
  "state",
  "status",
  "stop",
  "submission",
  "switch",
  "system",
  "table",
  "task",
  "team",
  "test",
  "that",
  "this",
  "title",
  "topic",
  "training",
  "trigger",
  "type",
  "value",
  "verification",
  "version",
  "will",
  "window",
  "with",
  "work",
  "workspace",
  "worker",
  "your",
];
/// Acronyms of common technologies, which name no source.
const GENERIC_ACRONYMS: &[&str] = &[
  "API", "CLI", "CPU", "CSV", "DNS", "GPU", "HTML", "HTTP", "HTTPS", "JSON", "LLM", "PDF", "PNG",
  "RAM", "SQL", "SSH", "SSL", "SVG", "TCP", "TLS", "UDP", "URL", "UTF", "YAML",
];
/// The characters that end a clause. A capitalized word right after one of them opens a phrase, so it names an entity
/// only when the slug also names it.
const CLAUSE_BREAKS: &[char] = &[':', '.', '!', '?', '—', ';', '(', '"', '\''];

/// The matcher's form of a name: lower-case, with `_` read as `-`.
pub fn normalize(name: &str) -> String {
  name.to_ascii_lowercase().replace('_', "-")
}

/// Whether a lower-case word may name a source on its own: it is at least [`TOKEN_MIN_CHARS`] characters long and is
/// not a stopword.
pub fn is_usable_name(word: &str) -> bool {
  word.len() >= TOKEN_MIN_CHARS && !STOPWORDS.contains(&word)
}

/// The ranking tokens of a source: the words of its slug and title that [`is_usable_name`] accepts, lower-cased, without
/// digit-only words.
pub fn ranking_tokens(slug: &str, title: &str) -> BTreeSet<String> {
  let mut tokens = BTreeSet::new();
  for text in [slug, title] {
    for word in text.split(|character: char| !character.is_ascii_alphanumeric()) {
      let word = word.to_ascii_lowercase();
      if is_usable_name(&word) && !word.bytes().all(|byte| byte.is_ascii_digit()) {
        tokens.insert(word);
      }
    }
  }
  tokens
}

/// The prefix of a skill name that marks a skill for one tool, as in `using-pixi`.
const USING_PREFIX: &str = "using-";

/// The entities that the title of a memory entry names. Entities are the backticked identifiers, the CamelCase and
/// alphanumeric identifiers, the acronyms that are not generic, and the capitalized proper nouns that either appear
/// mid-phrase or repeat a segment of the slug. The caller decides which of them the entry keeps.
pub fn title_entities(slug: &str, title: &str) -> BTreeSet<String> {
  let slug = normalize(slug);
  let slug_segments: BTreeSet<&str> = slug.split('-').collect();
  let mut triggers = BTreeSet::new();
  triggers.extend(backticked_identifiers(title));
  for (before, word) in words_with_context(title) {
    named_entities(word, before, &slug_segments, &mut triggers);
  }
  triggers
}

/// The match triggers of a skill: its normalized name when that is a usable name, and for a `using-<tool>` name the tool.
/// A skill's description names other sources in prose, so it contributes no trigger.
pub fn skill_triggers(name: &str) -> BTreeSet<String> {
  let name = normalize(name);
  let mut triggers = BTreeSet::new();
  if let Some(tool) = name.strip_prefix(USING_PREFIX) {
    push_usable(tool, &mut triggers);
  }
  push_usable(&name, &mut triggers);
  triggers
}

/// The identifiers in backticks: each run of identifier characters in a backticked span, normalized.
fn backticked_identifiers(text: &str) -> impl Iterator<Item = String> + '_ {
  text
    .split('`')
    .skip(1)
    .step_by(2)
    .flat_map(|span| {
      span.split(|character: char| {
        !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
      })
    })
    .map(|word| normalize(word.trim_matches('-')))
    .filter(|word| {
      word.len() >= BACKTICKED_MIN_CHARS
        && !word.bytes().all(|byte| byte.is_ascii_digit())
        && !STOPWORDS.contains(&word.as_str())
    })
}

/// The words of `text` with the non-space character before each one. A word is a maximal run of ASCII letters, digits,
/// `-` and `_`, without its outer hyphens. The first word of a text has no such character.
fn words_with_context(text: &str) -> Vec<(Option<char>, &str)> {
  let mut words = Vec::new();
  let mut start = None;
  for (index, character) in text.char_indices().chain([(text.len(), ' ')]) {
    let in_word = character.is_ascii_alphanumeric() || character == '-' || character == '_';
    match (in_word, start) {
      (true, None) => start = Some(index),
      (false, Some(begin)) => {
        let run = &text[begin..index];
        let word = run.trim_matches('-');
        if !word.is_empty() {
          let word_start = begin + (run.len() - run.trim_start_matches('-').len());
          words.push((text[..word_start].trim_end().chars().next_back(), word));
        }
        start = None;
      }
      _ => {}
    }
  }
  words
}

/// The triggers that one word of a title or description contributes.
fn named_entities(
  word: &str,
  before: Option<char>,
  slug_segments: &BTreeSet<&str>,
  triggers: &mut BTreeSet<String>,
) {
  let name = normalize(word);
  // A segment with both a letter and a digit names a tool or a cluster, as in `synth-k8s`, `relay3` or `probe0`.
  // Pure-number prefixes such as `30-minute` name nothing.
  let identifier_segments: Vec<&str> =
    name.split('-').filter(|segment| has_letter_and_digit(segment)).collect();
  if !identifier_segments.is_empty() {
    push_usable(&name, triggers);
    for segment in identifier_segments {
      push_usable(segment, triggers);
    }
  }
  // A word with an inner capital and a lower-case letter is a CamelCase or mixed-case name, as in `LanternLedger`.
  if word.bytes().skip(1).any(|byte| byte.is_ascii_uppercase())
    && word.bytes().any(|byte| byte.is_ascii_lowercase())
  {
    push_usable(&name, triggers);
  }
  // An all-uppercase segment is an acronym, as in `QMX` or `RPL`. The generic acronyms name no source.
  for segment in word.split(['-', '_']) {
    if is_acronym(segment) && !STOPWORDS.contains(&segment.to_ascii_lowercase().as_str()) {
      triggers.insert(segment.to_ascii_lowercase());
    }
  }
  // A capitalized word names a proper noun when it sits mid-phrase or when the slug repeats it, as in `Zerdon`.
  let mid_phrase = before.is_some_and(|character| !CLAUSE_BREAKS.contains(&character));
  if word.starts_with(|character: char| character.is_ascii_uppercase())
    && is_usable_name(&name)
    && (mid_phrase || slug_segments.contains(name.as_str()))
  {
    triggers.insert(name);
  }
}

fn push_usable(name: &str, triggers: &mut BTreeSet<String>) {
  if is_usable_name(name) {
    triggers.insert(name.to_string());
  }
}

fn has_letter_and_digit(segment: &str) -> bool {
  segment.bytes().any(|byte| byte.is_ascii_alphabetic())
    && segment.bytes().any(|byte| byte.is_ascii_digit())
}

fn is_acronym(segment: &str) -> bool {
  segment.len() >= ACRONYM_MIN_CHARS
    && segment.bytes().any(|byte| byte.is_ascii_uppercase())
    && segment.bytes().all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    && !GENERIC_ACRONYMS.contains(&segment)
}
