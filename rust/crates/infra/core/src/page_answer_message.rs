//! The message a comment tray posts for an artifact page (`buildClickMessage` in `web/static/js/comment_post.js`): the
//! header `[Artifact comments · <page path>] (<count>)`, then one `N. ▸ <reference>` entry per comment or pick, with
//! its `   ↳ <answer>` lines. An option pick is an entry whose reference is exactly `Q<n>`.

/// The first text of every such message's header.
pub const HEADER_PREFIX: &str = "[Artifact comments";

/// One entry of the message. Continuation lines of the reference and of the answers are joined with newlines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
  pub reference: String,
  pub answer: String,
}

/// The page path of the message's first line, or `None` when the first line has another shape.
pub fn page(content: &str) -> Option<&str> {
  let line = content.lines().next()?;
  let rest = line.strip_prefix(HEADER_PREFIX)?.strip_prefix(" · ")?;
  let (path, count) = rest.rsplit_once("] (")?;
  count.strip_suffix(')')?.parse::<usize>().ok()?;
  (!path.is_empty()).then_some(path)
}

/// The entries of the message, in order.
pub fn entries(content: &str) -> Vec<Entry> {
  let mut entries: Vec<Entry> = Vec::new();
  let mut in_answer = false;
  for line in content.lines().skip(1) {
    if let Some((number, reference)) = line.split_once(". ▸ ")
      && number.parse::<usize>().is_ok_and(|number| number > 0)
    {
      entries.push(Entry { reference: reference.to_owned(), answer: String::new() });
      in_answer = false;
      continue;
    }
    let Some(entry) = entries.last_mut() else {
      continue;
    };
    let (text, more) = if let Some(answer) = line.strip_prefix("   ↳ ") {
      let more = in_answer;
      in_answer = true;
      (answer, more)
    } else if let Some(continuation) = line.strip_prefix("   ") {
      (continuation, true)
    } else {
      continue;
    };
    let target = if in_answer { &mut entry.answer } else { &mut entry.reference };
    if more {
      target.push('\n');
    }
    target.push_str(text);
  }
  entries
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_header_names_the_page_only_in_the_comment_form() {
    assert_eq!(
      page("[Artifact comments · /absolute_filepath/tmp/p.html] (2)\n\n1. ▸ Q1\n   ↳ a"),
      Some("/absolute_filepath/tmp/p.html")
    );
    assert_eq!(page("[Artifact comments · /p] (0)"), Some("/p"));
    for other in [
      "hello\n[Artifact comments · /p] (1)",
      "[Artifact comments · /p] (x)",
      "[Artifact comments · /p] (1) trailing",
      "[Artifact comments · ] (1)",
      "[Status · Waiting on you]",
      "",
    ] {
      assert_eq!(page(other), None, "{other}");
    }
  }

  #[test]
  fn entries_separate_references_from_answers() {
    let content = "[Artifact comments · /p] (3)\n\n1. ▸ Q1\n   ↳ Keep it\n   ↳ and note\n\n\
      2. ▸ Q2 \"head\"\n   \"quoted\n   ↳ first\n   second\n\n3. ▸ Section › Q3\n   ↳ c";
    let entry = |reference: &str, answer: &str| Entry {
      reference: reference.to_owned(),
      answer: answer.to_owned(),
    };
    assert_eq!(
      entries(content),
      vec![
        entry("Q1", "Keep it\nand note"),
        entry("Q2 \"head\"\n\"quoted", "first\nsecond"),
        entry("Section › Q3", "c"),
      ]
    );
  }
}
