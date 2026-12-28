//! A row label split into the name the row leads with and the rest of the label.
//!
//! An operator writes a login's label as a short name, often followed by instructions. The page shows the two apart,
//! so a long instruction does not stretch the name column.

/// The marks that end the short name. An ASCII mark counts only before a space, so a URL or `host:22` stays whole.
const SEPARATORS: [&str; 6] = [", ", ": ", "; ", "，", "：", "；"];

/// The short name of `label` and the text after the first separator. The second part is empty when the label has no
/// separator, or when one side of it would be empty; the first part is then the whole label.
pub(crate) fn split_label(label: &str) -> (&str, &str) {
  let first =
    SEPARATORS.iter().filter_map(|mark| label.find(mark).map(|at| (at, mark.len()))).min();
  if let Some((at, width)) = first {
    let (name, note) = (label[..at].trim(), label[at + width..].trim());
    if !name.is_empty() && !note.is_empty() {
      return (name, note);
    }
  }
  (label, "")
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
}
