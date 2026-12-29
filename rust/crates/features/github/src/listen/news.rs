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
const FAILED_CHECK: [&str; 4] = ["FAILURE", "TIMED_OUT", "STARTUP_FAILURE", "ERROR"];

/// One message for the session.
pub struct News {
  /// The item keys the message gives the session, which also name the message inside its pull request. A conflict has
  /// one, `conflict:<head and base commits>`.
  pub items: Vec<String>,
  /// Who wrote it, as the page names them.
  pub writer: String,
  /// Whether a bot, a check or a fact wrote it rather than a person.
  pub bot: bool,
  /// The message text.
  pub text: String,
  /// When it happened, for the order.
  at: String,
}

/// A login as the our-accounts rule compares it: lower case, without an App's `[bot]` suffix.
pub fn login_key(login: &str) -> String {
  login.trim().trim_end_matches("[bot]").to_ascii_lowercase()
}

/// The login of an author or actor. A deleted account reads as GitHub's `ghost`.
fn login_of(author: &Value) -> &str {
  author["login"].as_str().unwrap_or("ghost")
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

/// The seconds of the time an event of the timeline happened at.
fn seconds_of(event: &Value) -> i64 {
  DateTime::parse_from_rfc3339(text_of(event, "createdAt")).map_or(0, |at| at.timestamp())
}

/// The news of `pull` (one `PullRequest` of the query, every page read) for a session that received `read_points`.
/// `ours` holds the login keys of our own accounts. `name` is `<owner>/<repo>#<number>`.
pub fn collect(
  name: &str,
  pull: &Value,
  read_points: &BTreeMap<String, String>,
  ours: &BTreeSet<String>,
) -> Vec<News> {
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
  // An item the session has not received, by another account than ours.
  let fresh = |item: &Value, author: &str| {
    !read_points.contains_key(text_of(item, "id"))
      && !ours.contains(&login_key(login_of(&item[author])))
  };
  let mut news = Vec::new();
  let mut push = |items: Vec<String>, writer: &str, bot: bool, at: &str, body: String| {
    news.push(News {
      items,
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
    let bot = review["author"]["__typename"] == "Bot";
    let mut items = Vec::new();
    let mut parts = Vec::new();
    for comment in nodes(&review["comments"]).iter().filter(|comment| fresh(comment, "author")) {
      let line = comment["line"].as_u64().or_else(|| comment["originalLine"].as_u64());
      let line = line.map(|line| format!(":{line}")).unwrap_or_default();
      items.push(text_of(comment, "id").to_string());
      parts.push(format!(
        "**Review finding** on `{}{line}`: {}\n{}",
        text_of(comment, "path"),
        cut(text_of(comment, "body")),
        text_of(comment, "url")
      ));
    }
    let body = text_of(review, "body").trim();
    let verdict = match text_of(review, "state") {
      "APPROVED" => " (approved)",
      "CHANGES_REQUESTED" => " (changes requested)",
      _ => "",
    };
    // A bot's summary enters only beside its inline findings.
    let says_something = !body.is_empty() || !verdict.is_empty();
    if fresh(review, "author") && if bot { !items.is_empty() } else { says_something } {
      items.insert(0, text_of(review, "id").to_string());
      if says_something {
        let body = if body.is_empty() { String::new() } else { format!(": {}", cut(body)) };
        parts.insert(0, format!("**Review**{verdict}{body}\n{}", text_of(review, "url")));
      }
    }
    if !items.is_empty() {
      let writer = login_of(&review["author"]);
      push(items, writer, bot, text_of(review, "submittedAt"), parts.join("\n"));
    }
  }

  for comment in nodes(&pull["comments"]) {
    // A bot's comment has no inline finding.
    if comment["author"]["__typename"] == "Bot" || !fresh(comment, "author") {
      continue;
    }
    let body =
      format!("**Comment**: {}\n{}", cut(text_of(comment, "body")), text_of(comment, "url"));
    let items = vec![text_of(comment, "id").to_string()];
    push(items, login_of(&comment["author"]), false, text_of(comment, "createdAt"), body);
  }

  let rollup = &pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
  let mut items = Vec::new();
  let mut lines = Vec::new();
  let mut latest = "";
  for check in nodes(&rollup["contexts"]) {
    let (verdict, name, at, url) = if check["__typename"] == "CheckRun" {
      ("conclusion", "name", "completedAt", "detailsUrl")
    } else {
      ("state", "context", "createdAt", "targetUrl")
    };
    let at = text_of(check, at);
    // A rerun can keep the id, so the time joins it.
    let key = format!("{}@{at}", text_of(check, "id"));
    if FAILED_CHECK.contains(&text_of(check, verdict)) && !read_points.contains_key(&key) {
      items.push(key);
      let name = one_line_text(text_of(check, name));
      lines.push(format!("**Check failed**: {name}\n{}", text_of(check, url)));
      latest = latest.max(at);
    }
  }
  if !items.is_empty() {
    push(items, "GitHub checks", true, latest, lines.join("\n"));
  }

  let timeline = nodes(&pull["timelineItems"]);
  let is_merge = |event: &Value| event["__typename"] == "MergedEvent";
  let merged_at = timeline.iter().find(|event| is_merge(event)).map(seconds_of);
  for event in timeline.iter().filter(|event| fresh(event, ACTOR_FIELD)) {
    // GitHub can record a close within a few seconds of the merge; the merge is the one message of both.
    let what = if is_merge(event) {
      "**Merged**"
    } else if merged_at.is_some_and(|merged_at| seconds_of(event).abs_diff(merged_at) <= 5) {
      continue;
    } else {
      "**Closed** without merging"
    };
    let actor = login_of(&event[ACTOR_FIELD]);
    let body = format!("{what} by {}", one_line_text(actor));
    let items = vec![text_of(event, "id").to_string()];
    push(items, actor, true, text_of(event, "createdAt"), body);
  }

  if state == "OPEN"
    && pull["mergeable"] == "CONFLICTING"
    && !read_points.contains_key(CONFLICT_KEY)
  {
    let (head, base) = (text_of(pull, "headRefOid"), text_of(pull, "baseRefOid"));
    let body = format!(
      "**Merge conflict**: the branch conflicts with its base `{}`",
      one_line_text(text_of(pull, "baseRefName"))
    );
    // A conflict has no time; `~` sorts it last.
    push(vec![format!("{CONFLICT_KEY}:{head} {base}")], "GitHub", true, "~", body);
  }
  news.sort_by(|a, b| a.at.cmp(&b.at));
  news
}
