//! The session line: the first line of a direct message that a session opens to the operator, holding the session's
//! name linked to its page, so the operator tells the sessions' messages apart. It is part of the posted text only,
//! never of the reply text the session log stores.

use charliebot_compat::session_links::session_page_path;
use charliebot_core::str_methods;

/// How a platform writes a named link.
#[derive(Clone, Copy, Debug)]
pub enum LinkForm {
  /// Slack's `<url|name>`, whose name must not hold the characters that form reads.
  Slack,
  /// The name, then the full URL.
  Plain,
}

/// The session's page under `server.public_url`.
pub(crate) fn session_url(public_url: &str, session_id: &str) -> String {
  format!("{}{}", public_url.trim_end_matches('/'), session_page_path(session_id))
}

/// The line of a session named `name` whose page is at `url`, at most `max_chars` characters; None when there is
/// neither a name nor a url that fits. A name cut to fit keeps its link, and a name with no room leaves the url alone.
pub(crate) fn session_line(
  form: LinkForm,
  name: &str,
  url: Option<&str>,
  max_chars: usize,
) -> Option<String> {
  let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
  let url = url.filter(|url| url.chars().count() <= max_chars);
  if name.is_empty() {
    return url.map(str::to_string);
  }
  // The characters the line spends besides the name.
  let fixed = match (form, url) {
    (_, None) => 0,
    (LinkForm::Slack, Some(url)) => url.chars().count() + 3,
    (LinkForm::Plain, Some(url)) => url.chars().count() + 1,
  };
  let name = link_name(form, &name, max_chars.saturating_sub(fixed));
  if name.is_empty() {
    return url.map(str::to_string);
  }
  Some(match (form, url) {
    (LinkForm::Slack, Some(url)) => format!("<{url}|{name}>"),
    (LinkForm::Plain, Some(url)) => format!("{name} {url}"),
    (_, None) => name,
  })
}

/// The name a Slack `<url|label>` link shows, escaped by the session line's rule with no cut.
pub(crate) fn slack_link_name(name: &str) -> String {
  link_name(LinkForm::Slack, name, usize::MAX)
}

/// The name a link shows, cut to `budget` characters; Slack's escapes are never split.
fn link_name(form: LinkForm, name: &str, budget: usize) -> String {
  match form {
    LinkForm::Plain => str_methods::take_chars(name, budget),
    LinkForm::Slack => {
      // Slack reads `&`, `<` and `>` as markup in all text and has no escape for the `|` that ends a link's URL.
      let mut out = String::new();
      let mut len = 0;
      for ch in name.chars() {
        let piece = match ch {
          '&' => "&amp;",
          '<' => "&lt;",
          '>' => "&gt;",
          '|' => "¦",
          _ => {
            if len >= budget {
              break;
            }
            out.push(ch);
            len += 1;
            continue;
          }
        };
        let piece_len = piece.chars().count();
        if len + piece_len > budget {
          break;
        }
        out.push_str(piece);
        len += piece_len;
      }
      out
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_line_without_a_public_url_is_the_name_and_without_a_name_is_the_url() {
    for form in [LinkForm::Slack, LinkForm::Plain] {
      assert_eq!(session_line(form, "a name", None, 100).as_deref(), Some("a name"));
      assert_eq!(session_line(form, " ", Some("https://u"), 100).as_deref(), Some("https://u"));
      assert_eq!(session_line(form, "", None, 100), None);
    }
  }

  #[test]
  fn a_name_too_long_for_the_line_is_cut_and_a_name_with_no_room_leaves_the_url() {
    let url = Some("https://u");
    assert_eq!(
      session_line(LinkForm::Plain, "abcdef", url, "abcdef https://u".len()).as_deref(),
      Some("abcdef https://u")
    );
    assert_eq!(session_line(LinkForm::Plain, "abcdef", url, 11).as_deref(), Some("a https://u"));
    assert_eq!(session_line(LinkForm::Plain, "abcdef", url, 10).as_deref(), Some("https://u"));
    assert_eq!(session_line(LinkForm::Plain, "abcdef", url, 8).as_deref(), Some("abcdef"));
    assert_eq!(session_line(LinkForm::Plain, "abcdef", None, 3).as_deref(), Some("abc"));
    assert_eq!(session_line(LinkForm::Slack, "abcdef", None, 0), None);
  }

  #[test]
  fn a_slack_cut_never_splits_an_escape() {
    // "&" escapes to five characters, so a budget of five drops it whole rather than leaving "&am".
    assert_eq!(link_name(LinkForm::Slack, "a&b", 5), "a");
    assert_eq!(link_name(LinkForm::Slack, "a&b", 6), "a&amp;");
    assert_eq!(link_name(LinkForm::Slack, "a|b", 2), "a¦");
  }
}
