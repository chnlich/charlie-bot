//! The `id` of each fork on a page that `charliebot artifact wrap` writes. A `div.fork` takes `fork-<n>`, where `<n>` is
//! the label of its `span.fn` with the numbering brackets and a trailing period removed: `1` and `2.` give `fork-1` and
//! `fork-2`, and `[E]` gives `fork-E`. A View line's `#fork-<n>` anchor opens the page at that fork's Recommended line.

use std::collections::HashMap;

use charliebot_core::str_methods;

use charliebot_html::dom::{Element, element_text, find, parse_dom};

/// The fragment with an `id` attribute added to each `div.fork`, in document order, and nothing else changed. A fork
/// that already carries its own `fork-<n>` id keeps it. The write fails, and the page is not written, when a fork has no
/// number the id can name, when two forks name the same id, or when another element already carries a fork's id.
pub(crate) fn with_fork_ids(fragment: &str) -> Result<String, String> {
  let nodes = parse_dom(fragment).map_err(|error| format!("{error:#}"))?;
  let forks = find(&nodes, 0, "div", &["fork"]);
  let mut named: Vec<(usize, String)> = Vec::with_capacity(forks.len());
  for (position, &fork) in forks.iter().enumerate() {
    let number = position + 1;
    let id = fork_id(&nodes, fork).map_err(|reason| format!("fork {number} {reason}"))?;
    if let Some(earlier) = named.iter().position(|(_, other)| *other == id) {
      return Err(format!(
        "fork {number} and fork {} both name {id}; each fork needs its own number",
        earlier + 1
      ));
    }
    named.push((fork, id));
  }

  let owners: HashMap<&str, usize> = nodes
    .iter()
    .enumerate()
    .skip(1)
    .filter_map(|(index, node)| Some((node.attrs.get("id")?.as_deref()?, index)))
    .collect();
  let mut insertions = Vec::new();
  for (position, (fork, id)) in named.iter().enumerate() {
    if let Some(&owner) = owners.get(id.as_str()).filter(|&&owner| owner != *fork) {
      return Err(format!(
        "fork {} would take {id}, which <{}> already carries",
        position + 1,
        nodes[owner].tag
      ));
    }
    match nodes[*fork].attrs.get("id") {
      None => insertions.push((nodes[*fork].open_end - 1, format!(" id=\"{id}\""))),
      Some(Some(value)) if value == id => {}
      Some(_) => {
        return Err(format!(
          "fork {} already carries an id other than {id}; the page generator sets it",
          position + 1
        ));
      }
    }
  }

  let mut page = String::with_capacity(
    fragment.len() + insertions.iter().map(|(_, text)| text.len()).sum::<usize>(),
  );
  let mut copied = 0;
  for (at, text) in insertions {
    page.push_str(&fragment[copied..at]);
    page.push_str(&text);
    copied = at;
  }
  page.push_str(&fragment[copied..]);
  Ok(page)
}

/// The id that `fork` takes, read from the label of its first `span.fn`. The reason it names when it takes none.
fn fork_id(nodes: &[Element], fork: usize) -> Result<String, String> {
  let Some(&ordinal) = find(nodes, fork, "span", &["fn"]).first() else {
    return Err(
      "has no span.fn number, and the page generator names each fork's id by it".to_owned(),
    );
  };
  let shown = str_methods::collapse_whitespace(&element_text(nodes, ordinal));
  let label =
    shown.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).unwrap_or(shown.as_str());
  let label = label.trim_end_matches('.');
  if label.is_empty() || !label.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
    return Err(format!("shows `{shown}` as its number, which the id fork-<n> cannot name"));
  }
  Ok(format!("fork-{label}"))
}

#[cfg(test)]
mod tests {
  use super::*;

  const OPEN: &str = "<div class=\"fork\"><p class=\"q\"><span class=\"fn\">1</span> Which?</p>\
     <ul><li>「a」: keep it.</li></ul><p class=\"rec\">Recommendation: 「a」.</p></div>";

  #[test]
  fn each_fork_takes_the_id_of_its_number_and_nothing_else_changes() {
    let resolved = "<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">2.</span> Keep?</p>\
       <p class=\"resolved\">Resolved: yes.</p></div>";
    let labelled =
      "<div class=\"fork\"><p class=\"q\"><span class=\"fn\">[E]</span> Ship?</p></div>";
    let fragment = format!("<main>\n{OPEN}\n{resolved}\n{labelled}\n</main>");
    let page = with_fork_ids(&fragment).unwrap();
    assert!(page.contains("<div class=\"fork\" id=\"fork-1\"><p class=\"q\">"));
    assert!(page.contains("<div class=\"fork resolved\" id=\"fork-2\"><p class=\"q\">"));
    assert!(page.contains("<div class=\"fork\" id=\"fork-E\"><p class=\"q\">"));
    assert_eq!(page.matches("id=\"fork-").count(), 3);
    let without_ids = page
      .replace(" id=\"fork-1\"", "")
      .replace(" id=\"fork-2\"", "")
      .replace(" id=\"fork-E\"", "");
    assert_eq!(without_ids, fragment);
  }

  #[test]
  fn two_forks_with_one_number_are_refused() {
    let fragment = format!("{OPEN}{OPEN}");
    let error = with_fork_ids(&fragment).unwrap_err();
    assert_eq!(error, "fork 2 and fork 1 both name fork-1; each fork needs its own number");
  }

  #[test]
  fn a_fork_id_already_on_another_element_is_refused() {
    let fragment = format!("<section id=\"fork-1\">x</section>{OPEN}");
    let error = with_fork_ids(&fragment).unwrap_err();
    assert_eq!(error, "fork 1 would take fork-1, which <section> already carries");
  }

  #[test]
  fn a_fork_that_names_its_own_id_keeps_it() {
    let fragment = "<div class=\"fork\" id=\"fork-1\"><p class=\"q\"><span class=\"fn\">1</span> Which?</p></div>";
    assert_eq!(with_fork_ids(fragment).unwrap(), fragment);
  }

  #[test]
  fn a_fork_without_a_number_is_refused() {
    let fragment = "<div class=\"fork\"><p class=\"q\">Which?</p></div>";
    let error = with_fork_ids(fragment).unwrap_err();
    assert_eq!(
      error,
      "fork 1 has no span.fn number, and the page generator names each fork's id by it"
    );
  }
}
