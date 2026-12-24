//! The session line: the first line of a direct message that a session opens to the operator, holding the session's
//! name linked to its page, so the operator tells the sessions' messages apart. It is part of the posted text only,
//! never of the reply text the session log stores.

use charliebot_compat::session_links::session_page_path;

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

/// The line of a session named `name` whose page is at `url`; None when there is neither.
pub(crate) fn session_line(form: LinkForm, name: &str, url: Option<&str>) -> Option<String> {
  let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
  let name = match form {
    // Slack reads `&`, `<` and `>` as markup in all text and has no escape for the `|` that ends a link's URL.
    LinkForm::Slack => {
      name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('|', "¦")
    }
    LinkForm::Plain => name,
  };
  match url {
    Some(url) if name.is_empty() => Some(url.to_string()),
    Some(url) => Some(match form {
      LinkForm::Slack => format!("<{url}|{name}>"),
      LinkForm::Plain => format!("{name} {url}"),
    }),
    None => (!name.is_empty()).then_some(name),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_line_without_a_public_url_is_the_name_and_without_a_name_is_the_url() {
    for form in [LinkForm::Slack, LinkForm::Plain] {
      assert_eq!(session_line(form, "a name", None).as_deref(), Some("a name"));
      assert_eq!(session_line(form, " ", Some("https://u")).as_deref(), Some("https://u"));
      assert_eq!(session_line(form, "", None), None);
    }
  }
}
