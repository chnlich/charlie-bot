//! The configured reply checks of the text-basis checks, run by `web reply` before the reply is read or posted.
//!
//! Two rules come from `web_reply.basis_checks`. A reply that matches a configured basis phrase must carry a basis
//! reference that resolves. A reply that matches a rule's trigger must carry `<required_prefix>:` with content after the
//! colon. Each rule is config data: the code names no phrase, trigger or prefix.

use std::path::Path;

use charliebot_core::config::sessions_dir_in;
use charliebot_core::config_section::load_section;
use charliebot_core::home::memory_entries_dir;

use crate::basis::check_basis;
use crate::config::{ReplyMarkerRule, WebReplyConfig, section};

/// The findings of a reply text under the configured reply checks: one line per failed rule. Empty when no rule is
/// configured or every configured rule passes. Only the `web_reply` section of `<home>/config.yaml` is read, so the
/// reply path reads no other section and composes no host.
pub(crate) fn reply_findings(home: &Path, text: &str) -> anyhow::Result<Vec<String>> {
  let value = load_section(home, &section()).map_err(|error| anyhow::anyhow!("{error}"))?;
  let checks = &value
    .downcast_ref::<WebReplyConfig>()
    .expect("the web_reply section parses as its model")
    .basis_checks;
  let mut findings = Vec::new();
  let hits: Vec<&str> = checks
    .reply_basis_phrases
    .iter()
    .map(String::as_str)
    .filter(|phrase| !phrase.is_empty() && phrase_hit(text, phrase))
    .collect();
  if !hits.is_empty() {
    let entries_dir = memory_entries_dir(home);
    let sessions_dir = sessions_dir_in(home);
    if let Err(reason) = check_basis(&entries_dir, &sessions_dir, text, &hits) {
      findings.push(format!("the reply uses a basis phrase ({}), but {reason}", hits.join(", ")));
    }
  }
  for rule in &checks.reply_marker_rules {
    if let Some(finding) = marker_finding(rule, text) {
      findings.push(finding);
    }
  }
  Ok(findings)
}

/// The finding of one marker rule when a trigger matches the reply but no `<required_prefix>:` line carries content.
/// A rule with an empty prefix or no triggers checks nothing.
fn marker_finding(rule: &ReplyMarkerRule, text: &str) -> Option<String> {
  if rule.required_prefix.is_empty() {
    return None;
  }
  let trigger =
    rule.triggers.iter().find(|trigger| !trigger.is_empty() && trigger_hit(text, trigger))?;
  if marker_has_content(text, &rule.required_prefix) {
    return None;
  }
  Some(format!(
    "the reply matches the trigger {trigger:?}, but it holds no {:?} line with content after the colon",
    format!("{}:", rule.required_prefix)
  ))
}

/// Whether the phrase occurs in the text. An ASCII phrase matches ignoring ASCII case; any other phrase matches as a
/// literal substring.
fn phrase_hit(text: &str, phrase: &str) -> bool {
  if phrase.is_ascii() {
    text.to_ascii_lowercase().contains(&phrase.to_ascii_lowercase())
  } else {
    text.contains(phrase)
  }
}

/// Whether the trigger occurs in the text. An ASCII trigger matches ignoring ASCII case, as a whole word at each end
/// that is a word character; any other trigger matches as a literal substring.
fn trigger_hit(text: &str, trigger: &str) -> bool {
  if !trigger.is_ascii() {
    return text.contains(trigger);
  }
  let haystack = text.to_ascii_lowercase();
  let needle = trigger.to_ascii_lowercase();
  let bytes = haystack.as_bytes();
  let bounded_start = needle.as_bytes().first().is_some_and(|byte| is_word_byte(*byte));
  let bounded_end = needle.as_bytes().last().is_some_and(|byte| is_word_byte(*byte));
  let mut from = 0;
  while let Some(offset) = haystack[from..].find(&needle) {
    let start = from + offset;
    let end = start + needle.len();
    let before_ok = !bounded_start || start == 0 || !is_word_byte(bytes[start - 1]);
    let after_ok = !bounded_end || end == bytes.len() || !is_word_byte(bytes[end]);
    if before_ok && after_ok {
      return true;
    }
    from = start + 1;
  }
  false
}

/// Whether an ASCII byte is a word character: a letter, a digit or `_`.
fn is_word_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `<prefix>:` or `<prefix>：` is followed by non-blank text.
fn marker_has_content(text: &str, prefix: &str) -> bool {
  [format!("{prefix}:"), format!("{prefix}：")].iter().any(|marker| {
    text.find(marker.as_str()).is_some_and(|at| !text[at + marker.len()..].trim().is_empty())
  })
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;

  fn rule(triggers: &[&str], prefix: &str) -> ReplyMarkerRule {
    ReplyMarkerRule {
      triggers: triggers.iter().map(|t| t.to_string()).collect(),
      required_prefix: prefix.into(),
    }
  }

  #[test]
  fn an_ascii_trigger_matches_whole_words_ignoring_case() {
    assert!(trigger_hit("Please RESTART the service", "restart"));
    assert!(trigger_hit("restart.", "restart"));
    assert!(!trigger_hit("restarting the rollout", "restart"), "a longer word is no match");
    assert!(!trigger_hit("restart_policy stays", "restart"), "an underscore continues the word");
  }

  #[test]
  fn a_non_ascii_trigger_matches_as_a_literal_substring() {
    assert!(trigger_hit("The café is open", "café"));
    assert!(!trigger_hit("The cafeteria is open", "café"));
  }

  #[test]
  fn a_marker_needs_content_after_either_colon_width() {
    assert!(marker_has_content("note: ok", "note"));
    assert!(marker_has_content("note：ok", "note"));
    assert!(marker_has_content("note:\n  ok", "note"));
    assert!(!marker_has_content("note:   ", "note"), "a blank after the colon is no content");
    assert!(!marker_has_content("no marker here", "note"));
  }

  #[test]
  fn a_triggered_rule_fails_without_its_marker_and_passes_with_it() {
    let rule = rule(&["deploy"], "Action");
    assert!(marker_finding(&rule, "We will deploy tonight").is_some());
    assert!(marker_finding(&rule, "We will deploy tonight\nAction: roll back if red").is_none());
    assert!(marker_finding(&rule, "Nothing to report").is_none(), "no trigger, no requirement");
    assert!(
      marker_finding(&super::tests::rule(&["deploy"], ""), "deploy").is_none(),
      "an empty prefix checks nothing"
    );
  }

  /// The findings of `text` under the home's config, which the test writes.
  fn findings(home: &Path, text: &str) -> Vec<String> {
    reply_findings(home, text).expect("the web_reply section parses")
  }

  #[test]
  fn the_configured_phrases_and_rules_gate_a_reply_and_an_unset_config_gates_nothing() {
    let home = crate::test_support::Home::with_config(concat!(
      "web_reply:\n",
      "  basis_checks:\n",
      "    reply_basis_phrases: [\"nothing needed\", \"café\"]\n",
      "    reply_marker_rules:\n",
      "      - triggers: [\"deploy\", \"café\"]\n",
      "        required_prefix: \"Action\"\n",
    ));
    let rules = home.root().join("memory/entries/policy");
    fs::create_dir_all(&rules).expect("a topic directory");
    fs::write(rules.join("rules.md"), "one\ntwo\n").expect("the rule file");
    let home_dir = home.root();

    assert!(findings(&home_dir, "All good.").is_empty());
    assert_eq!(findings(&home_dir, "Nothing needed from you.").len(), 1, "a phrase with no basis");
    assert!(
      findings(&home_dir, "NOTHING NEEDED from you: memory/entries/policy/rules.md:1").is_empty()
    );
    assert!(
      findings(&home_dir, "Please Deploy it.").len() == 1,
      "an ASCII trigger without its marker"
    );
    assert!(findings(&home_dir, "Please Deploy it.\nAction: roll back if red").is_empty());
    assert_eq!(
      findings(&home_dir, "The café is open.").len(),
      2,
      "the Unicode phrase and trigger both fail"
    );
    assert_eq!(
      findings(&home_dir, "The café is open.\nAction：serve tea").len(),
      1,
      "the basis is missing"
    );
    assert!(
      findings(
        &home_dir,
        "The café is open.\nAction：serve tea\nBasis: memory/entries/policy/rules.md:1"
      )
      .is_empty()
    );
    assert!(
      findings(&home_dir, "redeployment only").is_empty(),
      "a longer ASCII word is no trigger"
    );

    let off = crate::test_support::Home::new();
    assert!(findings(&off.root(), "Nothing needed. Deploy now.").is_empty());
  }
}
