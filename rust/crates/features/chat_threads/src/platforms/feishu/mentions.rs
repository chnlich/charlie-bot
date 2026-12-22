//! The `@<name>` rewriting of an outbound reply: each `@` that names one group member becomes Feishu's native
//! `<at user_id="...">name</at>` tag. Already-formed tags, `@all`, emails and partial names stay as written, and a
//! name two members share is never rewritten.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::platforms::feishu::members::ChatMember;

/// One `@name` a reply may resolve to: the text after `@` that selects the member, the member's open_id, and the name
/// the `<at>` tag carries.
struct Candidate {
  /// The text after `@` that selects this member: the member's group name, or a configured operator alias.
  key: String,
  open_id: String,
  /// The name inside the `<at>` tag: the member's group name, or the alias when the member names none.
  display: String,
}

/// Rewrite each `@<name>` in `text` that names one group member into Feishu's `<at user_id="...">name</at>` tag.
/// `members` is the group's member list and `allowed` the configured operator aliases; a member's group name and each
/// alias that belongs to a member are candidates, longest first.
pub fn rewrite(text: &str, members: &[ChatMember], allowed: &IndexMap<String, String>) -> String {
  if !text.contains('@') {
    return text.to_string();
  }
  let candidates = candidates(members, allowed);
  if candidates.is_empty() {
    return text.to_string();
  }
  let protected = at_tag_ranges(text);
  let mut out = String::with_capacity(text.len());
  let mut copied = 0;
  let mut protected_at = 0;
  for (index, ch) in text.char_indices() {
    if ch != '@' || index < copied {
      continue;
    }
    while protected_at < protected.len() && index >= protected[protected_at].1 {
      protected_at += 1;
    }
    if protected_at < protected.len() && index >= protected[protected_at].0 {
      continue;
    }
    if !text[..index].chars().next_back().is_none_or(|c| !is_word_char(c)) {
      continue;
    }
    if let Some((candidate, len)) = best_match(&text[index + 1..], &candidates) {
      out.push_str(&text[copied..index]);
      out.push_str("<at user_id=\"");
      out.push_str(&candidate.open_id);
      out.push_str("\">");
      out.push_str(&candidate.display);
      out.push_str("</at>");
      copied = index + 1 + len;
    }
  }
  out.push_str(&text[copied..]);
  out
}

/// The mention candidates of one reply, longest key first: each member's group name, and each configured alias whose
/// open_id is a member. A key two distinct members share names neither, so every candidate under it is dropped; `all`
/// in any ASCII case is never a candidate, so `@all` cannot ping everyone by accident.
fn candidates(members: &[ChatMember], allowed: &IndexMap<String, String>) -> Vec<Candidate> {
  let by_id: HashMap<&str, &ChatMember> =
    members.iter().map(|member| (member.open_id.as_str(), member)).collect();
  let mut out = Vec::new();
  for member in members {
    if !member.name.is_empty() && !is_all(&member.name) {
      out.push(Candidate {
        key: member.name.clone(),
        open_id: member.open_id.clone(),
        display: member.name.clone(),
      });
    }
  }
  for (open_id, alias) in allowed {
    let Some(member) = by_id.get(open_id.as_str()) else { continue };
    if alias.is_empty() || is_all(alias) {
      continue;
    }
    let display = if member.name.is_empty() { alias.clone() } else { member.name.clone() };
    out.push(Candidate { key: alias.clone(), open_id: member.open_id.clone(), display });
  }
  let ambiguous = {
    let mut owners: HashMap<Vec<String>, &str> = HashMap::new();
    let mut ambiguous = HashSet::new();
    for candidate in &out {
      let key = ambiguity_key(&candidate.key);
      match owners.entry(key.clone()) {
        Entry::Occupied(entry) => {
          if *entry.get() != candidate.open_id {
            ambiguous.insert(key);
          }
        }
        Entry::Vacant(entry) => {
          entry.insert(candidate.open_id.as_str());
        }
      }
    }
    ambiguous
  };
  out.retain(|candidate| {
    !candidate.key.is_empty() && !ambiguous.contains(&ambiguity_key(&candidate.key))
  });
  out.sort_by(|a, b| b.key.len().cmp(&a.key.len()).then_with(|| a.key.cmp(&b.key)));
  out
}

/// The key under which two candidate names collide: matching keys are case-insensitive when the name ends in an
/// ASCII letter or digit, and otherwise remain exact.
fn ambiguity_key(key: &str) -> Vec<String> {
  let case_insensitive = key.chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric());
  key
    .chars()
    .map(
      |character| {
        if case_insensitive { character.to_lowercase().collect() } else { character.to_string() }
      },
    )
    .collect()
}

/// Whether a candidate key is `all` in any ASCII case.
pub(crate) fn is_all(key: &str) -> bool {
  key.eq_ignore_ascii_case("all")
}

/// The first candidate `after` starts with, longest key first. A key that ends in an ASCII letter or digit matches
/// case-insensitively and only before a character that is not an ASCII letter, digit or `_`; any other key matches
/// exactly.
fn best_match<'a>(after: &str, candidates: &'a [Candidate]) -> Option<(&'a Candidate, usize)> {
  candidates.iter().find_map(|candidate| {
    let key = candidate.key.as_str();
    if key.chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric()) {
      let len = match_len_ci(after, key)?;
      let boundary = after[len..].chars().next();
      boundary.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_')).then_some((candidate, len))
    } else {
      after.starts_with(key).then_some((candidate, key.len()))
    }
  })
}

/// The byte length of `key`'s match at the start of `text`, compared case-insensitively, or None when `text` does not
/// start with `key`.
fn match_len_ci(text: &str, key: &str) -> Option<usize> {
  let mut chars = text.char_indices();
  let mut end = 0;
  for expected in key.chars() {
    let (index, found) = chars.next()?;
    if !char_eq_ci(expected, found) {
      return None;
    }
    end = index + found.len_utf8();
  }
  Some(end)
}

/// Whether two characters are equal, comparing case-insensitively.
fn char_eq_ci(a: char, b: char) -> bool {
  a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// Whether `c` continues a word for the `@` boundary: an ASCII letter, digit, `_`, `.` or `-`.
fn is_word_char(c: char) -> bool {
  c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// The byte ranges of the `<at …>…</at>` tags already in `text`, so a rewrite never wraps a tag that is already one.
fn at_tag_ranges(text: &str) -> Vec<(usize, usize)> {
  let mut ranges = Vec::new();
  let mut pos = 0;
  while let Some(found) = text[pos..].find("<at") {
    let start = pos + found;
    let open = start + "<at".len();
    // `<at` opens a tag only before `>` or whitespace; `<atlas>` is plain text.
    if !text[open..].chars().next().is_some_and(|c| c == '>' || c.is_whitespace()) {
      pos = open;
      continue;
    }
    match text[open..].find("</at>") {
      Some(close) => {
        let end = open + close + "</at>".len();
        ranges.push((start, end));
        pos = end;
      }
      None => pos = open,
    }
  }
  ranges
}

#[cfg(test)]
mod tests {
  use super::*;

  fn member(open_id: &str, name: &str) -> ChatMember {
    ChatMember { open_id: open_id.to_string(), name: name.to_string() }
  }

  fn allowed(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
  }

  #[test]
  fn a_feishu_name_rewrites_to_a_native_at_tag() {
    let members = vec![member("ou_alice", "Alice"), member("ou_zhang", "张三")];
    assert_eq!(
      rewrite("hi @Alice and @张三", &members, &IndexMap::new()),
      "hi <at user_id=\"ou_alice\">Alice</at> and <at user_id=\"ou_zhang\">张三</at>"
    );
  }

  #[test]
  fn an_ascii_name_matches_case_insensitively() {
    let members = vec![member("ou_alice", "Alice")];
    assert_eq!(
      rewrite("@ALICE hi", &members, &IndexMap::new()),
      "<at user_id=\"ou_alice\">Alice</at> hi"
    );
  }

  #[test]
  fn an_operator_alias_rewrites_to_the_members_real_name() {
    let members = vec![member("ou_alice", "Alice")];
    let aliases = allowed(&[("ou_alice", "alice_alias")]);
    assert_eq!(
      rewrite("@alice_alias hi", &members, &aliases),
      "<at user_id=\"ou_alice\">Alice</at> hi"
    );
  }

  #[test]
  fn an_alias_falls_back_to_itself_when_the_member_names_none() {
    let members = vec![member("ou_bob", "")];
    let aliases = allowed(&[("ou_bob", "bob_alias")]);
    assert_eq!(
      rewrite("@bob_alias hi", &members, &aliases),
      "<at user_id=\"ou_bob\">bob_alias</at> hi"
    );
  }

  #[test]
  fn an_alias_of_a_non_member_is_not_a_candidate() {
    let members = vec![member("ou_alice", "Alice")];
    let aliases = allowed(&[("ou_ghost", "ghost_alias")]);
    assert_eq!(rewrite("@ghost_alias hi", &members, &aliases), "@ghost_alias hi");
  }

  #[test]
  fn the_longest_name_matches_first() {
    let members = vec![member("ou_short", "Al"), member("ou_long", "Alice")];
    assert_eq!(
      rewrite("@Alice hi", &members, &IndexMap::new()),
      "<at user_id=\"ou_long\">Alice</at> hi"
    );
  }

  #[test]
  fn several_mentions_in_one_message_all_rewrite() {
    let members = vec![member("ou_alice", "Alice"), member("ou_bob", "Bob")];
    assert_eq!(
      rewrite("@Alice and @Bob, @Alice again", &members, &IndexMap::new()),
      "<at user_id=\"ou_alice\">Alice</at> and <at user_id=\"ou_bob\">Bob</at>, \
       <at user_id=\"ou_alice\">Alice</at> again"
    );
  }

  #[test]
  fn an_existing_at_tag_is_never_wrapped_again() {
    let members = vec![member("ou_alice", "Alice")];
    let text = "<at user_id=\"ou_other\">Someone</at> and @Alice";
    assert_eq!(
      rewrite(text, &members, &IndexMap::new()),
      "<at user_id=\"ou_other\">Someone</at> and <at user_id=\"ou_alice\">Alice</at>"
    );
    let inside = "<at user_id=\"ou_other\">@Alice</at>";
    assert_eq!(rewrite(inside, &members, &IndexMap::new()), inside);
  }

  #[test]
  fn an_email_and_a_partial_ascii_name_stay_as_written() {
    let members = vec![member("ou_alice", "Alice")];
    assert_eq!(rewrite("mail a@alice.com", &members, &IndexMap::new()), "mail a@alice.com");
    assert_eq!(rewrite("@Alice123 hi", &members, &IndexMap::new()), "@Alice123 hi");
    assert_eq!(rewrite("x@Alice hi", &members, &IndexMap::new()), "x@Alice hi");
  }

  #[test]
  fn at_all_is_never_rewritten() {
    let members = vec![member("ou_all", "all"), member("ou_alice", "Alice")];
    assert_eq!(rewrite("@all hi", &members, &IndexMap::new()), "@all hi");
    assert_eq!(rewrite("@All hi", &members, &IndexMap::new()), "@All hi");
  }

  #[test]
  fn a_name_two_members_share_is_never_rewritten() {
    let members = vec![member("ou_a", "Alice"), member("ou_b", "Alice")];
    assert_eq!(rewrite("@Alice hi", &members, &IndexMap::new()), "@Alice hi");
  }

  #[test]
  fn case_variants_that_match_the_same_name_are_never_rewritten() {
    let members = vec![member("ou_a", "Alice"), member("ou_b", "ALICE")];
    assert_eq!(rewrite("@Alice hi", &members, &IndexMap::new()), "@Alice hi");
  }

  #[test]
  fn a_member_name_and_an_alias_colliding_is_never_rewritten() {
    let members = vec![member("ou_a", "Alice"), member("ou_b", "Bob")];
    let aliases = allowed(&[("ou_b", "Alice")]);
    assert_eq!(rewrite("@Alice hi", &members, &aliases), "@Alice hi");
    assert_eq!(rewrite("@Bob hi", &members, &aliases), "<at user_id=\"ou_b\">Bob</at> hi");
  }

  #[test]
  fn a_cjk_name_matches_exactly_without_case_rules() {
    let members = vec![member("ou_zhang", "张三"), member("ou_li", "李四")];
    assert_eq!(
      rewrite("@张三和@李四", &members, &IndexMap::new()),
      "<at user_id=\"ou_zhang\">张三</at>和<at user_id=\"ou_li\">李四</at>"
    );
  }
}
