//! The links of a text that a cold reader judges. The user sees a Markdown link's label and never its address, so the
//! probe input shows each address as a handle, `link1`, `link2` and so on, and lists the addresses in a block of their
//! own. The reader still has each address to check a source or a decision link, apart from the text it judges.

use std::sync::LazyLock;

use charliebot_user_text_checks::markdown_link_targets;
use regex::{Captures, Regex};
use serde_json::Value;

/// The opening of the block that lists the addresses.
const HEADER: &str = "LINK TARGETS\n\
The address behind each link handle of the text above. The user sees a link's label and never its address, so an \
identifier or a path in an address is not in the text. Read the addresses to check sources and decision links.";

/// A decision line's link field that names a handle.
static LINK_FIELD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"LINK:[\s`<\[(]*link(\d+)[`>\])]*").expect("the link field pattern is valid")
});

/// The addresses that one probe input has hidden, each listed once, in the order of its handle.
#[derive(Default)]
pub(crate) struct Links {
  addresses: Vec<String>,
}

impl Links {
  /// `text` with each Markdown link address replaced by its handle.
  pub(crate) fn hide(&mut self, text: &str) -> anyhow::Result<String> {
    let mut shown = String::new();
    let mut end = 0;
    for target in markdown_link_targets(text)? {
      shown.push_str(&text[end..target.start]);
      shown.push_str(&self.handle(&text[target.clone()]));
      end = target.end;
    }
    shown.push_str(&text[end..]);
    Ok(shown)
  }

  /// The ask check's `item` with the addresses hidden: its `link` field is one address, and every other text field may
  /// hold Markdown links.
  pub(crate) fn hide_item(&mut self, item: &Value) -> anyhow::Result<Value> {
    let mut shown = item.clone();
    if let Some(fields) = shown.as_object_mut() {
      for (name, value) in fields {
        let Some(text) = value.as_str() else { continue };
        *value = Value::String(if name == "link" { self.handle(text) } else { self.hide(text)? });
      }
    }
    Ok(shown)
  }

  /// The handle of `address`.
  fn handle(&mut self, address: &str) -> String {
    let index = self.addresses.iter().position(|known| known == address).unwrap_or_else(|| {
      self.addresses.push(address.to_string());
      self.addresses.len() - 1
    });
    format!("link{}", index + 1)
  }

  /// The block that lists the addresses, or `None` when the input holds no link.
  pub(crate) fn block(&self) -> Option<String> {
    let lines: Vec<String> = self
      .addresses
      .iter()
      .enumerate()
      .map(|(index, address)| format!("link{} = {address}", index + 1))
      .collect();
    (!lines.is_empty()).then(|| format!("{HEADER}\n{}", lines.join("\n")))
  }
}

/// `answer` with each decision line's link handle replaced by the address it stands for in `text`, the text that the
/// reader judged. A handle that `text` gave no address stays as the reader wrote it.
pub fn restore_link_fields(text: &str, answer: &str) -> anyhow::Result<String> {
  let mut links = Links::default();
  links.hide(text)?;
  Ok(
    LINK_FIELD
      .replace_all(answer, |captures: &Captures| {
        let address = captures[1]
          .parse::<usize>()
          .ok()
          .and_then(|number| links.addresses.get(number.checked_sub(1)?));
        address.map_or_else(|| captures[0].to_string(), |address| format!("LINK: {address}"))
      })
      .into_owned(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cold_read::{ReplyTurn, ask_probe_input, reply_probe_input, text_probe_input};

  #[test]
  fn a_link_address_leaves_the_text_and_the_label_and_a_bare_address_stay() {
    let text = "See [the plan](/?session=abc#draft-1) and [again](</?session=abc#draft-1>) or https://x.test/run-7.";
    let mut links = Links::default();
    assert_eq!(
      links.hide(text).unwrap(),
      "See [the plan](link1) and [again](<link1>) or https://x.test/run-7."
    );
    assert!(
      links.block().unwrap().ends_with("\nlink1 = /?session=abc#draft-1"),
      "{:?}",
      links.block()
    );
  }

  #[test]
  fn a_decision_line_gets_its_address_back() {
    let text = "[Approve?](https://x.test/plan.html#fork-1)";
    let answer =
      "(9) Approve? | KIND: takeoff | LINK: link1\n(9) Other? | KIND: takeoff | LINK: link2";
    assert_eq!(
      restore_link_fields(text, answer).unwrap(),
      "(9) Approve? | KIND: takeoff | LINK: https://x.test/plan.html#fork-1\n(9) Other? | KIND: takeoff | LINK: link2"
    );
  }

  #[test]
  fn a_link_address_reaches_each_probe_only_in_the_link_targets_block() {
    let address = "/?session=fda11a08#draft-abb8f90a";
    let item = serde_json::json!({"context": format!("[全文]({address})"), "link": address});
    let turn = ReplyTurn {
      turn_text: "turn",
      recent_replies: &[],
      current_now: None,
      user_message: None,
      goal: None,
      unread_sources: &[],
    };
    let text = format!("[全文]({address})");
    for input in [
      ask_probe_input(&item, None, "VOCAB", "rule", "boundaries", "questions").unwrap(),
      reply_probe_input(&text, "VOCAB", "RULE", "BOUNDARIES", turn, "questions").unwrap(),
      text_probe_input(&text, "VOCAB", "rule", "questions").unwrap(),
    ] {
      assert_eq!(input.matches(address).count(), 1, "{input}");
      assert!(input.contains(&format!("\nlink1 = {address}")), "{input}");
    }
  }
}
