//! What of one pull request's read is news to the session that listens to it: each message the session has not received,
//! in the order it happened. The rule reads the read and the listener file's read points alone.

use std::collections::{BTreeMap, BTreeSet};

use charliebot_core::text_repr::one_line_text;
use charliebot_store::control_events::ACTOR_FIELD;
use chrono::DateTime;
use serde_json::Value;

/// The read-point key that holds the head and base commits of the conflict the session was told of.
pub const CONFLICT_KEY: &str = "conflict";

/// The longest text of one review, finding or comment that a message carries; the link leads to the rest.
const BODY_LIMIT: usize = 4_000;

/// The check conclusions and status states that are a failed check.
const FAILED_CONCLUSIONS: [&str; 3] = ["FAILURE", "TIMED_OUT", "STARTUP_FAILURE"];
const FAILED_STATES: [&str; 2] = ["ERROR", "FAILURE"];

/// One message for the session.
#[derive(Debug, PartialEq, Eq)]
pub struct News {
  /// The item keys the message gives the session.
  pub items: Vec<String>,
  /// The value the message stores under `CONFLICT_KEY`, for a conflict.
  pub conflict: Option<String>,
  /// What names the message inside its pull request, for its event id.
  pub id: String,
  /// Who wrote it, as the page names them.
  pub writer: String,
  /// Whether a bot, a check or a fact wrote it rather than a person.
  pub bot: bool,
  /// The message text.
  pub text: String,
  /// When it happened, for the order.
  at: String,
}

/// The news of one read, and whether the stored conflict mark goes: the read says the pull request merges again.
pub struct Collected {
  pub news: Vec<News>,
  pub clear_conflict: bool,
}

/// A login as the our-accounts rule compares it: lower case, without an App's `[bot]` suffix.
pub fn login_key(login: &str) -> String {
  login.trim().trim_end_matches("[bot]").to_ascii_lowercase()
}

struct Author {
  login: String,
  bot: bool,
}

fn author_of(value: &Value) -> Author {
  Author {
    // A deleted account reads as GitHub's `ghost`.
    login: value["login"].as_str().unwrap_or("ghost").to_string(),
    bot: value["__typename"] == "Bot",
  }
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
  value[key].as_str().unwrap_or_default()
}

fn cut(body: &str) -> String {
  match body.char_indices().nth(BODY_LIMIT) {
    Some((end, _)) => format!("{}\n[cut; the link has the rest]", &body[..end]),
    None => body.to_string(),
  }
}

fn nodes(connection: &Value) -> &[Value] {
  connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

/// The news of `pull` (one `PullRequest` of the query, every page read) for a session that received `read_points`.
/// `ours` holds the login keys of our own accounts. `name` is `<owner>/<repo>#<number>`.
pub fn collect(
  name: &str,
  pull: &Value,
  read_points: &BTreeMap<String, String>,
  ours: &BTreeSet<String>,
) -> Collected {
  let state = text_of(pull, "state");
  let suffix = match state {
    "MERGED" => " (merged)",
    "CLOSED" => " (closed)",
    _ => "",
  };
  let header = format!(
    "{name} {}{suffix}\n{}",
    text_of(pull, "title").replace(['\n', '\r'], " "),
    text_of(pull, "url")
  );
  let new = |id: &str| !read_points.contains_key(id);
  let mine = |author: &Author| ours.contains(&login_key(&author.login));
  let mut news = Vec::new();
  let mut push = |items: Vec<String>, writer: &str, bot: bool, at: &str, body: String| {
    news.push(News {
      id: items.join(","),
      items,
      conflict: None,
      writer: one_line_text(writer),
      bot,
      text: format!("{header}\n{body}"),
      at: at.to_string(),
    });
  };

  for review in nodes(&pull["reviews"]) {
    if review["state"] == "PENDING" {
      continue;
    }
    let author = author_of(&review["author"]);
    let mut items = Vec::new();
    let mut findings = Vec::new();
    for comment in nodes(&review["comments"]) {
      let id = text_of(comment, "id");
      if !new(id) || mine(&author_of(&comment["author"])) {
        continue;
      }
      let line = comment["line"].as_u64().or_else(|| comment["originalLine"].as_u64());
      let place = match line {
        Some(line) => format!("{}:{line}", text_of(comment, "path")),
        None => text_of(comment, "path").to_string(),
      };
      items.push(id.to_string());
      findings.push(format!(
        "**Review finding** on `{place}`: {}\n{}",
        cut(text_of(comment, "body")),
        text_of(comment, "url")
      ));
    }
    let id = text_of(review, "id");
    let body = text_of(review, "body").trim();
    let verdict = match text_of(review, "state") {
      "APPROVED" => Some("approved"),
      "CHANGES_REQUESTED" => Some("changes requested"),
      _ => None,
    };
    // A bot's summary enters only beside its inline findings.
    let says_something = !body.is_empty() || verdict.is_some();
    let takes_review =
      new(id) && !mine(&author) && if author.bot { !findings.is_empty() } else { says_something };
    let mut parts = Vec::new();
    if takes_review && says_something {
      let verdict = verdict.map(|verdict| format!(" ({verdict})")).unwrap_or_default();
      let body = if body.is_empty() { String::new() } else { format!(": {}", cut(body)) };
      parts.push(format!("**Review**{verdict}{body}\n{}", text_of(review, "url")));
    }
    if takes_review {
      items.insert(0, id.to_string());
    }
    parts.extend(findings);
    if !items.is_empty() {
      push(items, &author.login, author.bot, text_of(review, "submittedAt"), parts.join("\n"));
    }
  }

  for comment in nodes(&pull["comments"]) {
    let author = author_of(&comment["author"]);
    let id = text_of(comment, "id");
    // A bot's comment has no inline finding.
    if !new(id) || author.bot || mine(&author) {
      continue;
    }
    let body =
      format!("**Comment**: {}\n{}", cut(text_of(comment, "body")), text_of(comment, "url"));
    push(vec![id.to_string()], &author.login, false, text_of(comment, "createdAt"), body);
  }

  let rollup = &pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
  let mut items = Vec::new();
  let mut lines = Vec::new();
  let mut latest = "";
  for check in nodes(&rollup["contexts"]) {
    let (failed, name, at, url) = if check["__typename"] == "CheckRun" {
      let failed = FAILED_CONCLUSIONS.contains(&text_of(check, "conclusion"));
      (failed, text_of(check, "name"), text_of(check, "completedAt"), text_of(check, "detailsUrl"))
    } else {
      let failed = FAILED_STATES.contains(&text_of(check, "state"));
      (failed, text_of(check, "context"), text_of(check, "createdAt"), text_of(check, "targetUrl"))
    };
    // A rerun can keep the id, so the time joins it.
    let key = format!("{}@{at}", text_of(check, "id"));
    if failed && new(&key) {
      items.push(key);
      lines.push(format!("**Check failed**: {}\n{url}", one_line_text(name)));
      latest = latest.max(at);
    }
  }
  if !items.is_empty() {
    push(items, "GitHub checks", true, latest, lines.join("\n"));
  }

  let timeline = nodes(&pull["timelineItems"]);
  let merged_at = timeline
    .iter()
    .find(|event| event["__typename"] == "MergedEvent")
    .map(|event| text_of(event, "createdAt"));
  for event in timeline {
    let merged = event["__typename"] == "MergedEvent";
    let id = text_of(event, "id");
    let at = text_of(event, "createdAt");
    let actor = author_of(&event[ACTOR_FIELD]);
    // GitHub can record a close beside the merge; the merge is the one message of both.
    let beside_merge = !merged && merged_at.is_some_and(|merged_at| same_moment(at, merged_at));
    if !new(id) || beside_merge || mine(&actor) {
      continue;
    }
    let what = if merged { "**Merged**" } else { "**Closed** without merging" };
    let body = format!("{what} by {}", one_line_text(&actor.login));
    push(vec![id.to_string()], &actor.login, true, at, body);
  }

  let conflict = read_points.contains_key(CONFLICT_KEY);
  let mergeable = text_of(pull, "mergeable");
  if state == "OPEN" && mergeable == "CONFLICTING" && !conflict {
    let commits = format!("{} {}", text_of(pull, "headRefOid"), text_of(pull, "baseRefOid"));
    let body = format!(
      "**Merge conflict**: the branch conflicts with its base `{}`",
      one_line_text(text_of(pull, "baseRefName"))
    );
    push(Vec::new(), "GitHub", true, "~", body);
    let last = news.last_mut().expect("the conflict was just pushed");
    last.id = format!("conflict:{commits}");
    last.conflict = Some(commits);
  }
  news.sort_by(|a, b| a.at.cmp(&b.at));
  Collected { news, clear_conflict: conflict && mergeable == "MERGEABLE" }
}

/// Whether two GitHub times are within a few seconds of each other.
fn same_moment(a: &str, b: &str) -> bool {
  let parse = |text: &str| DateTime::parse_from_rfc3339(text).ok();
  match (parse(a), parse(b)) {
    (Some(a), Some(b)) => (a - b).num_seconds().abs() <= 5,
    _ => a == b,
  }
}
