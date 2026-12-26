//! The draft card link of an artifact page: `<a class="draft-card" href="/?session=<id>#draft-<draft id>">`. The
//! artifact view turns it into the card, the artifact check and the status gate read it, and a send looks for it.

use crate::dom::{Element, find};

/// The class that makes a draft link stand as a card.
pub const DRAFT_CARD_CLASS: &str = "draft-card";
/// What opens the fragment of a draft link; the draft id follows it.
pub const DRAFT_FRAGMENT_PREFIX: &str = "draft-";

/// The draft that a link names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftLink {
  pub session_id: String,
  pub draft_id: String,
}

/// The draft that `href` names: the root page of any host, a `session` query and a `draft-<id>` fragment.
pub fn parse_draft_link(href: &str) -> Option<DraftLink> {
  let (address, fragment) = href.trim().split_once('#')?;
  let draft_id = fragment.strip_prefix(DRAFT_FRAGMENT_PREFIX)?;
  let (path, query) = address.split_once('?')?;
  let path = match path.split_once("://") {
    Some((_, rest)) => rest.find('/').map_or("", |slash| &rest[slash..]),
    None => path,
  };
  let session_id = query.split('&').find_map(|pair| pair.strip_prefix("session="))?;
  (path == "/" && !session_id.is_empty() && !draft_id.is_empty())
    .then(|| DraftLink { session_id: session_id.to_string(), draft_id: draft_id.to_string() })
}

/// The page's card links in page order: each `a.draft-card` element whose `href` names a draft.
pub fn draft_cards(nodes: &[Element]) -> Vec<(usize, DraftLink)> {
  find(nodes, 0, "a", &[DRAFT_CARD_CLASS])
    .into_iter()
    .filter_map(|element| {
      let href = nodes[element].attrs.get("href")?.as_deref()?;
      Some((element, parse_draft_link(href)?))
    })
    .collect()
}

/// The page source with each card link replaced by what `stand_in` gives for it, for a reader that sees the source.
pub fn replace_cards<E>(
  source: &str,
  nodes: &[Element],
  mut stand_in: impl FnMut(&DraftLink) -> Result<String, E>,
) -> Result<String, E> {
  let mut page = String::with_capacity(source.len());
  let mut copied = 0;
  for (element, link) in draft_cards(nodes) {
    let open_end = nodes[element].open_end;
    let (Some(start), Some(end)) = (
      source[..open_end].rfind('<'),
      source[open_end..].to_ascii_lowercase().find("</a>").map(|at| open_end + at + "</a>".len()),
    ) else {
      continue;
    };
    page.push_str(&source[copied..start]);
    page.push_str(&stand_in(&link)?);
    copied = end;
  }
  page.push_str(&source[copied..]);
  Ok(page)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::dom::parse_dom;

  #[test]
  fn a_card_link_is_replaced_where_it_stands() {
    let page = r#"<p>a <A class="draft-card" href="/?session=s#draft-d">x</A> b</p>"#;
    let out =
      replace_cards(page, &parse_dom(page).unwrap(), |_| Ok::<_, ()>("[msg]".to_string())).unwrap();
    assert_eq!(out, "<p>a [msg] b</p>");
  }

  #[test]
  fn only_a_classed_link_to_a_draft_is_a_card() {
    let page = r#"<p><a class="draft-card" href="/?session=s1#draft-d1">x</a>
      <a href="/?session=s1#draft-d2">x</a><a class="draft-card" href="/plans#draft-d3">x</a>
      <a class="x draft-card" href="https://host.invalid/?session=s2#draft-d4">x</a></p>"#;
    let drafts: Vec<String> = draft_cards(&parse_dom(page).unwrap())
      .into_iter()
      .map(|(_, link)| format!("{}/{}", link.session_id, link.draft_id))
      .collect();
    assert_eq!(drafts, ["s1/d1", "s2/d4"]);
  }
}
