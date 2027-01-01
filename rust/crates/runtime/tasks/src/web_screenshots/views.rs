//! The View lines of a web page change. A View line's value is the path and query, starting with `/`, of the page that
//! opens the changed state on the live server. `check_view_form` refuses any other value before a reader asks the
//! server. A `/?session=<id>` View line or a `/sessions/<id>/events` one opens a session, and that session is read as
//! the server reads it (`ViewLine::session`). The not-found marker, `View (not-found):`, names a session the server
//! does not know, for a changed state that appears only for such a session. Every check of a session view goes through
//! `check_session_view`, so the landing, the improve round's merge and the record
//! check give the same answer.

use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};
use std::path::Path;

use anyhow::{Context, bail};
use charliebot_cli_common::route;
use charliebot_compat::session_links::events_page_session;

/// The punctuation that wraps a path in prose or a Markdown list, which a named path sheds (`PATH_WRAPPERS`).
pub const PATH_WRAPPERS: &[char] =
  &['`', '\'', '"', '(', ')', '[', ']', '<', '>', ',', ';', ':', '.'];

/// The HTTP status the server answers for one GET of a path.
pub type StatusOf = dyn Fn(&str) -> anyhow::Result<u16> + Sync;

/// The line prefix of a View line that names the page that opens the changed state.
pub const VIEW_PREFIX: &str = "View:";

/// The line prefix of a View line whose changed state appears only for a session the live server does not know. It is
/// the one place where the marker is spelled.
pub const NOT_FOUND_VIEW_PREFIX: &str = "View (not-found):";

/// One View line of a PR body or a commit message: the value it names, and whether it carries the not-found marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewLine {
  pub value: String,
  pub not_found: bool,
}

impl ViewLine {
  /// The View line that `line` is, or `None` for a line with neither prefix or with no value after it. The value is the
  /// text after the prefix, as written in the commit trailer.
  pub fn parse(line: &str) -> Option<Self> {
    let (rest, not_found) = match line.strip_prefix(NOT_FOUND_VIEW_PREFIX) {
      Some(rest) => (rest, true),
      None => (line.strip_prefix(VIEW_PREFIX)?, false),
    };
    let value = rest.trim();
    (!value.is_empty()).then(|| Self { value: value.to_string(), not_found })
  }

  /// The session that the value opens: the `session` parameter of a `/?` value, or the id of a `/sessions/<id>/events`
  /// value — the session's events page (`routes::pages`) — each read as the server reads it. A value that names more
  /// than one session is refused, because a page opens one session.
  pub fn session(&self) -> anyhow::Result<Option<String>> {
    let (path, query) = self.value.split_once('?').unwrap_or((self.value.as_str(), ""));
    let mut sessions = Vec::new();
    if path == "/" {
      sessions.extend(route::session_params(query));
    } else if let Some(id) = events_page_session(path) {
      sessions.push(id.to_string());
      sessions.extend(route::session_params(query));
    }
    if sessions.len() > 1 {
      bail!(
        "the View line `{self}` names {} sessions, but a View line opens one session",
        sessions.len()
      );
    }
    Ok(sessions.pop())
  }
}

impl Display for ViewLine {
  fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
    let prefix = if self.not_found { NOT_FOUND_VIEW_PREFIX } else { VIEW_PREFIX };
    write!(f, "{prefix} {}", self.value)
  }
}

/// Refuses a View line whose value is not the path and query of a page on the CharlieBot server. The value starts with
/// `/`, and every reader of a View line runs this check before it sends a request or judges a session, so the refusal
/// comes before any request.
pub fn check_view_form(view: &ViewLine) -> anyhow::Result<()> {
  if view.value.starts_with('/') {
    return Ok(());
  }
  bail!(
    "the View line `{view}` names `{}`, which does not start with `/`: write the value as the path and query of the \
     page on the CharlieBot server, as in `View: /host-auth` or `View: /?session=<id>`",
    view.value
  )
}

/// The View lines of a PR body, in the order the body names them. Each line sheds the space around it first, and each
/// value sheds the punctuation that wraps it (`PATH_WRAPPERS`), as the body's View lines always have.
pub fn body_view_lines(body: &str) -> Vec<ViewLine> {
  body
    .lines()
    .filter_map(|line| ViewLine::parse(line.trim()))
    .filter_map(|view| {
      let value = view.value.trim_matches(PATH_WRAPPERS);
      (!value.is_empty()).then(|| ViewLine { value: value.to_string(), not_found: view.not_found })
    })
    .collect()
}

/// The View lines of a commit message, in the order it names them. A line with leading space is no View line.
pub fn view_lines_of_message(message: &str) -> Vec<ViewLine> {
  message.lines().filter_map(ViewLine::parse).collect()
}

/// Whether `session` has the shape of a session id: letters, digits, `-` and `_`. The id becomes a path segment.
fn is_session_id(session: &str) -> bool {
  !session.is_empty()
    && session.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Whether the live server knows `session`: its session route answers 2xx for a known session and 404 for an unknown
/// one. Any other answer decides nothing, so it is refused.
pub fn live_session_known(session: &str, status_of: &StatusOf) -> anyhow::Result<bool> {
  let path = route::fill(route::SESSION_PATH, &[session]);
  match status_of(&path)? {
    200..=299 => Ok(true),
    404 => Ok(false),
    status => bail!(
      "cannot tell whether the live server knows session {session}: GET {path} answered {status}"
    ),
  }
}

/// Judges a View line that names `session`. `known` answers whether the session is known, and `source` names where that
/// answer comes from. An unmarked line needs a known session, and a line with the marker needs one that is not known.
/// An id of the wrong shape is refused before `known` is asked.
fn check_session_view(
  view: &ViewLine,
  session: &str,
  source: &str,
  known: impl FnOnce(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
  if !is_session_id(session) {
    bail!("the View line `{view}` names `{session}`, which is not a session id");
  }
  match (known(session)?, view.not_found) {
    (true, false) | (false, true) => Ok(()),
    (false, false) => {
      bail!(
        "the View line `{view}` must name a session that {source} knows, but session {session} is not one"
      )
    }
    (true, true) => bail!(
      "the View line `{view}` carries the `{NOT_FOUND_VIEW_PREFIX}` marker, so its session must be one that {source} \
       does not know, but session {session} is one"
    ),
  }
}

/// Judges a View line by the sessions that `known` answers for, with `source` naming them in a refusal. A line that
/// names no session passes, unless it carries the marker, which names a session. The form is checked first.
pub fn check_view_sessions(
  view: &ViewLine,
  source: &str,
  known: impl FnOnce(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
  check_view_form(view)?;
  match view.session()? {
    Some(session) => check_session_view(view, &session, source, known),
    None if view.not_found => {
      // A `/sessions/<id>/...` value shows which session the line meant.
      let id = view
        .value
        .strip_prefix("/sessions/")
        .and_then(|rest| rest.split(['/', '?']).next())
        .filter(|id| is_session_id(id))
        .unwrap_or("<id>");
      bail!(
        "the View line `{view}` carries the `{NOT_FOUND_VIEW_PREFIX}` marker, which names a `/?session=<id>` or \
         `/sessions/<id>/events` view. For a page of a session that {source} does not know, write \
         `{NOT_FOUND_VIEW_PREFIX} /?session={id}` in its place; for a page that needs no such session, write \
         `{VIEW_PREFIX} <path-and-query>` without the marker"
      )
    }
    None => Ok(()),
  }
}

/// Judges each View line of a landing against the live server's sessions.
pub fn check_landing_sessions(views: &[ViewLine], status_of: &StatusOf) -> anyhow::Result<()> {
  for view in views {
    check_view_sessions(view, "the live server", |session| live_session_known(session, status_of))?;
  }
  Ok(())
}

/// Judges each View line of an improve round against the round's live sessions record, which the server is not asked.
pub fn check_record_sessions(views: &[ViewLine], record: &Path) -> anyhow::Result<()> {
  for view in views {
    check_view_in_record(view, record)?;
  }
  Ok(())
}

/// Refuses a View line that the live server does not resolve: a session view by its session's known state
/// (`check_view_sessions`), and any other unmarked view unless its path answers 2xx or 403. The server answers a session
/// 403 for a page that it keeps for the user, such as `/slack-auto-reply`, so a 403 shows that the page is there.
/// The form is checked before the server is asked.
pub fn check_view_resolves(view: &ViewLine, status_of: &StatusOf) -> anyhow::Result<()> {
  check_view_form(view)?;
  if view.not_found || view.session()?.is_some() {
    return check_view_sessions(view, "the live server", |session| {
      live_session_known(session, status_of)
    });
  }
  let status = status_of(&view.value)?;
  if (200..300).contains(&status) || status == 403 {
    return Ok(());
  }
  bail!(
    "the View line `{view}` must name a view on the live server, but GET {} answered {status}",
    view.value
  )
}

/// The read time and the session ids of a live sessions record: its first line is `read_at<TAB><time>`, and each
/// further line is `<session id><TAB><name>` (`dev/improve/live-sessions.sh`).
fn read_record(record: &Path) -> anyhow::Result<(String, BTreeSet<String>)> {
  let text = std::fs::read_to_string(record)
    .with_context(|| format!("cannot read the live sessions record {}", record.display()))?;
  let mut lines = text.lines();
  let header = lines.next().unwrap_or_default();
  let Some(read_at) = header.strip_prefix("read_at\t") else {
    bail!("the live sessions record {} does not open with its read time", record.display());
  };
  let sessions = lines
    .filter_map(|line| line.split('\t').next())
    .filter(|id| !id.is_empty())
    .map(str::to_string)
    .collect();
  Ok((read_at.to_string(), sessions))
}

/// Judges one View line against a live sessions record, which lists the sessions the live server knew when the round
/// launched (`charliebot screenshots resolve --record`).
pub fn check_view_in_record(view: &ViewLine, record: &Path) -> anyhow::Result<()> {
  let Some(session) = view.session()? else {
    return check_view_sessions(view, "the live sessions record", |_| Ok(false));
  };
  let (read_at, sessions) = read_record(record)?;
  let source = format!("the live sessions record read at {read_at}");
  check_session_view(view, &session, &source, |session| Ok(sessions.contains(session)))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The View line that `text` is, which the test writes.
  fn line(text: &str) -> ViewLine {
    ViewLine::parse(text).expect("the test writes a View line")
  }

  /// The live server's answers for a session it does not know: the page answers 200 for every id, and the session
  /// route answers 404.
  fn unknown_session_server(path: &str) -> anyhow::Result<u16> {
    Ok(if path.starts_with("/api/sessions/") { 404 } else { 200 })
  }

  #[test]
  fn an_events_view_resolves_through_its_path_sessions_route() {
    let known_route = |path: &str| -> anyhow::Result<u16> {
      assert_eq!(path, "/api/sessions/abc");
      Ok(200)
    };
    check_view_resolves(&line("View: /sessions/abc/events"), &known_route)
      .expect("a known session's events page resolves");
    check_view_resolves(&line("View: /sessions/abc/events?tab=status"), &known_route)
      .expect("the events page's query does not change its session");
  }

  #[test]
  fn an_events_view_the_server_does_not_know_is_refused_whatever_the_page_answers() {
    let refusal =
      check_view_resolves(&line("View: /sessions/5f1c0d2e/events"), &unknown_session_server)
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("session 5f1c0d2e is not one"), "{refusal}");
  }

  #[test]
  fn a_marked_events_view_the_server_does_not_know_resolves() {
    check_view_resolves(
      &line("View (not-found): /sessions/5f1c0d2e/events"),
      &unknown_session_server,
    )
    .expect("a marked events view names a session the server does not know");
  }

  #[test]
  fn the_refusal_of_a_marked_view_of_another_form_writes_a_line_that_passes() {
    let marked = line("View (not-found): /sessions/owner-session/artifacts/page.html");
    let refusal = check_view_resolves(&marked, &unknown_session_server).unwrap_err().to_string();
    let replacement = "View (not-found): /?session=owner-session";
    assert!(refusal.contains(&format!("write `{replacement}`")), "{refusal}");
    check_view_resolves(&line(replacement), &unknown_session_server)
      .expect("the named line passes");
  }

  #[test]
  fn the_session_of_a_view_value_is_the_query_parameter_or_the_events_path_id() {
    let session =
      |value: &str| line(&format!("View: {value}")).session().map_err(|e| e.to_string());
    assert_eq!(session("/?session=abc").unwrap().as_deref(), Some("abc"));
    assert_eq!(session("/sessions/abc/events").unwrap().as_deref(), Some("abc"));
    assert_eq!(session("/sessions/abc/events?tab=x").unwrap().as_deref(), Some("abc"));
    let refusal = session("/sessions/abc/events?session=def").unwrap_err();
    assert!(refusal.contains("names 2 sessions"), "{refusal}");
    for value in [
      "/sessions/abc",
      "/sessions/abc/events/",
      "/sessions/abc/events/x",
      "/sessions//events",
      "/sessions/a/b/events",
      "/x/sessions/abc/events",
      "/sessions/abc/chat",
    ] {
      assert_eq!(session(value).unwrap(), None, "{value}");
    }
  }

  #[test]
  fn a_record_judges_an_events_view_by_its_path_session() {
    let dir = tempfile::tempdir().expect("temporary directory is available");
    let record = dir.path().join("live-sessions.tsv");
    std::fs::write(&record, "read_at\t2027-04-18T06:31:09Z\nabc\tsession name\n")
      .expect("the record is written");
    let judged =
      |view: &str| check_view_in_record(&line(view), &record).map_err(|error| error.to_string());

    judged("View: /sessions/abc/events")
      .expect("a listed session's events page passes an unmarked view");
    judged("View: /sessions/abc/events?tab=status")
      .expect("the events page's query does not change its session");
    judged("View (not-found): /sessions/zzz/events")
      .expect("an unlisted session's events page passes the marked view");
    let refusal = judged("View: /sessions/zzz/events").unwrap_err();
    assert!(
      refusal.contains("session zzz is not one") && refusal.contains("2027-04-18T06:31:09Z"),
      "{refusal}"
    );
    let refusal = judged("View (not-found): /sessions/abc/events").unwrap_err();
    assert!(
      refusal.contains("View (not-found)") && refusal.contains("session abc is one"),
      "{refusal}"
    );
    let refusal = judged("View: /sessions/abc/events?session=zzz").unwrap_err();
    assert!(refusal.contains("names 2 sessions"), "{refusal}");
  }
}
