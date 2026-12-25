//! An index over the strings of a set of records, answering which record first names a path. A record names a path form
//! when the form occurs in one of its string values, followed by the end of the string or by a character that cannot
//! continue a path component: `wt-1` therefore does not match inside `wt-10`. Every form starts with `/` or `~`, so the
//! index holds the suffix of each string that starts at one of those, sorted. A lookup is a binary search, whatever the
//! records' size.

use std::collections::BTreeSet;

use serde_json::Value;

/// The suffixes of the records' strings that a path form can start, sorted by their bytes.
pub(crate) struct MentionIndex {
  /// Each string value of the records, with the position of its record.
  texts: Vec<(usize, String)>,
  /// The `(text, offset)` of each suffix that starts with `/` or `~`.
  suffixes: Vec<(usize, usize)>,
}

impl MentionIndex {
  /// Indexes `records`. A record is named by its position in this sequence.
  pub(crate) fn new(records: impl IntoIterator<Item = Value>) -> Self {
    let mut texts = Vec::new();
    for (record, value) in records.into_iter().enumerate() {
      collect_strings(record, value, &mut texts);
    }
    let mut suffixes: Vec<(usize, usize)> = texts
      .iter()
      .enumerate()
      .flat_map(|(text, (_, content))| {
        content.match_indices(['/', '~']).map(move |(offset, _)| (text, offset))
      })
      .collect();
    suffixes.sort_unstable_by_key(|&(text, offset)| &texts[text].1.as_bytes()[offset..]);
    Self { texts, suffixes }
  }

  /// The position of the first record that names one of `forms`, or `None` when no record does.
  pub(crate) fn first_naming(&self, forms: &[String]) -> Option<usize> {
    forms.iter().flat_map(|form| self.naming_form(form)).min()
  }

  /// The positions of every record that names one of `forms`, in order.
  pub(crate) fn naming(&self, forms: &[String]) -> BTreeSet<usize> {
    forms.iter().flat_map(|form| self.naming_form(form)).collect()
  }

  fn naming_form<'a>(&'a self, form: &'a str) -> impl Iterator<Item = usize> + 'a {
    let suffix = move |&(text, offset): &(usize, usize)| &self.texts[text].1[offset..];
    // The suffixes that start with `form` are contiguous, and begin where the sort would place `form` itself.
    let start =
      self.suffixes.partition_point(move |entry| suffix(entry).as_bytes() < form.as_bytes());
    self.suffixes[start..]
      .iter()
      .map_while(move |entry| {
        suffix(entry).strip_prefix(form).map(|rest| (self.texts[entry.0].0, rest))
      })
      .filter(|(_, rest)| {
        rest
          .chars()
          .next()
          .is_none_or(|next| !(next.is_alphanumeric() || next == '-' || next == '_'))
      })
      .map(|(record, _)| record)
  }
}

/// Moves every string value in `value`, or in any value under it, into `texts`.
fn collect_strings(record: usize, value: Value, texts: &mut Vec<(usize, String)>) {
  match value {
    Value::String(text) => texts.push((record, text)),
    Value::Array(items) => {
      items.into_iter().for_each(|item| collect_strings(record, item, texts));
    }
    Value::Object(fields) => {
      fields.into_iter().for_each(|(_, field)| collect_strings(record, field, texts));
    }
    Value::Null | Value::Bool(_) | Value::Number(_) => {}
  }
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::MentionIndex;

  fn first(records: &[Value], form: &str) -> Option<usize> {
    MentionIndex::new(records.to_vec()).first_naming(&[form.to_string()])
  }

  #[test]
  fn a_form_is_named_only_as_whole_components() {
    for (text, named) in [
      ("/a/wt-1", true),
      ("/a/wt-1/sub", true),
      ("ENV=/a/wt-1", true),
      ("cd /a/wt-1 && ls", true),
      ("\"/a/wt-1\"", true),
      ("/x/a/wt-1", true),
      ("/a/wt-10", false),
      ("/a/wt-1-old", false),
      ("/a/wt-1_old", false),
      ("/a/wt-1é", false),
      ("/a/wt", false),
      ("/a/wt-10 then /a/wt-1", true),
    ] {
      assert_eq!(first(&[json!(text)], "/a/wt-1").is_some(), named, "{text}");
    }
    assert!(first(&[json!({"k": ["~/s/wt-1/x"]})], "~/s/wt-1").is_some());
    assert_eq!(first(&[json!({"/a/wt-1": 1})], "/a/wt-1"), None, "keys name nothing");
  }

  #[test]
  fn the_first_record_in_order_wins_across_forms() {
    let records = [json!("/other"), json!("~/s/wt-1"), json!("/h/s/wt-1")];
    let index = MentionIndex::new(records);
    let forms = ["/h/s/wt-1".to_string(), "~/s/wt-1".to_string()];
    assert_eq!(index.first_naming(&forms), Some(1));
  }
}
