//! The View lines of a web page change. A View line's value is the path and query, starting with `/`, of the page that
//! opens the changed state on the live server. `check_view_form` refuses any other value before a reader asks the
//! server. A `/?session=<id>` View line opens a session, and that session is read as the server reads it
//! (`ViewLine::session`). The not-found marker, `View (not-found):`, names a session the server does not know, for a
//! changed state that appears only for such a session. Every check of a session view goes through `check_session_view`,
//! so the landing, the release switch's capture stage, the improve round's merge and the record check give the same
//! answer.

use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};
use std::path::Path;

use anyhow::{Context, bail};
use charliebot_cli_common::route;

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
  /// text after the prefix, as written: a commit's trailer and the capture stage read it the same way.
  pub fn parse(line: &str) -> Option<Self> {
    let (rest, not_found) = match line.strip_prefix(NOT_FOUND_VIEW_PREFIX) {
      Some(rest) => (rest, true),
      None => (line.strip_prefix(VIEW_PREFIX)?, false),
    };
    let value = rest.trim();
    (!value.is_empty()).then(|| Self { value: value.to_string(), not_found })
  }

  /// The session that the value opens: the last `session` parameter of a `/?` value, read as the server reads it. A
  /// value with more than one `session` parameter is refused, because a page opens one session.
  pub fn session(&self) -> anyhow::Result<Option<String>> {
    let Some(query) = self.value.strip_prefix("/?") else {
      return Ok(None);
    };
    let mut sessions = route::session_params(query);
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
      bail!(
        "the View line `{view}` carries the `{NOT_FOUND_VIEW_PREFIX}` marker, which names a `/?session=<id>` view"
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
/// (`check_view_sessions`), and any other unmarked view on a 2xx answer to its path. The form is checked before the
/// server is asked.
pub fn check_view_resolves(view: &ViewLine, status_of: &StatusOf) -> anyhow::Result<()> {
  check_view_form(view)?;
  if view.not_found || view.session()?.is_some() {
    return check_view_sessions(view, "the live server", |session| {
      live_session_known(session, status_of)
    });
  }
  let status = status_of(&view.value)?;
  if (200..300).contains(&status) {
    return Ok(());
  }
  bail!(
    "the View line `{view}` must name a view on the live server, but GET {} answered {status}, not 2xx",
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
