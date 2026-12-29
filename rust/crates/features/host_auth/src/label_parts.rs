//! A row label split into the name the row leads with and the rest of the label.
//!
//! An operator writes a login's label as a short name, often followed by instructions. The page shows the two apart,
//! so a long instruction does not stretch the name column.

use std::ops::Range;

/// The marks that end the short name. An ASCII mark counts only before a space, so a URL or `host:22` stays whole.
const SEPARATORS: [&str; 6] = [", ", ": ", "; ", "，", "：", "；"];

/// The short name of `label` and the text after the first separator that stands outside parentheses. The second part is
/// empty when the label has no such separator, or when one side of it would be empty; the first part is then the whole
/// label.
pub(crate) fn split_label(label: &str) -> (&str, &str) {
  let pairs = paren_pairs(label);
  let first = SEPARATORS
    .iter()
    .filter_map(|mark| {
      label
        .match_indices(mark)
        .find(|(at, _)| !pairs.iter().any(|pair| pair.contains(at)))
        .map(|(at, _)| (at, mark.len()))
    })
    .min();
  if let Some((at, width)) = first {
    let (name, note) = (label[..at].trim(), label[at + width..].trim());
    if !name.is_empty() && !note.is_empty() {
      return (name, note);
    }
  }
  (label, "")
}

/// The byte range of each matched pair of parentheses. ASCII and full-width marks pair with each other, since a typed
/// label can mix them. A mark without a partner opens no range, so it holds back no separator.
fn paren_pairs(label: &str) -> Vec<Range<usize>> {
  let mut open = Vec::new();
  let mut pairs = Vec::new();
  for (at, mark) in label.char_indices() {
    match mark {
      '(' | '（' => open.push(at),
      ')' | '）' => pairs.extend(open.pop().map(|start| start..at)),
      _ => {}
    }
  }
  pairs
}

#[cfg(test)]
mod tests {
  use super::split_label;

  #[test]
  fn a_label_splits_at_its_first_mark_and_keeps_urls_whole() {
    assert_eq!(split_label("Wiki SSO, approve: then wait"), ("Wiki SSO", "approve: then wait"));
    assert_eq!(
      split_label("Build farm: open https://a.invalid:8"),
      ("Build farm", "open https://a.invalid:8")
    );
    assert_eq!(split_label("https://a.invalid:8"), ("https://a.invalid:8", ""));
    assert_eq!(split_label("内网，先连 VPN"), ("内网", "先连 VPN"));
    assert_eq!(split_label("内网；先连 VPN"), ("内网", "先连 VPN"));
    assert_eq!(split_label("AWS SSO, "), ("AWS SSO, ", ""));
  }

  #[test]
  fn a_mark_inside_parentheses_does_not_split() {
    assert_eq!(
      split_label("Demo vault (read only, no export)"),
      ("Demo vault (read only, no export)", "")
    );
    assert_eq!(
      split_label("Demo vault (read only, no export): ask first"),
      ("Demo vault (read only, no export)", "ask first")
    );
    assert_eq!(split_label("示例库（只读，不导出）；先申请"), ("示例库（只读，不导出）", "先申请"));
    assert_eq!(split_label("Demo (a (b, c), d), then e"), ("Demo (a (b, c), d)", "then e"));
    assert_eq!(split_label("Demo (read only, no export"), ("Demo (read only", "no export"));
    assert_eq!(split_label("Demo 1) open, then wait"), ("Demo 1) open", "then wait"));
  }
}
