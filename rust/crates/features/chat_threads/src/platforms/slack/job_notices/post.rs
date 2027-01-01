//! Reads the alert bot's posts: which ones are failure or idle alerts that name the account, and which jobs they name.
//! The text shapes are the alert bot's.

use std::sync::LazyLock;

use charliebot_core::event_types::{BOT_ID, USER};
use regex::Regex;
use serde_json::Value;

/// The part of a field that ends the parts of a one-line alert.
const SEPARATOR: &str = " · ";
/// The starts of the rule field of an idle alert. Every other `:warning:` rule is a cancel warning or an advice.
const IDLE_RULES: [&str; 2] = ["GPUs went idle", "Low GPU memory"];

/// A job line in the thread of a failure alert: ``• *cluster* `#id` name — …``.
static JOB_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"• \*([A-Za-z0-9_-]+)\* `#([A-Za-z0-9_-]+)`[^\n]*")
    .expect("the job line pattern is valid")
});
static FAILED_HEAD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^:rotating_light: \*(\d+) jobs? failed\*$")
    .expect("the failure head pattern is valid")
});

/// A job an alert names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Job {
  pub(super) cluster: String,
  pub(super) id: String,
  /// The failure alert's line about the job, empty for an idle alert, whose post is about one job.
  pub(super) line: String,
}

impl Job {
  pub(super) fn label(&self) -> String {
    format!("#{} on {}", self.id, self.cluster)
  }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Kind {
  /// The number of jobs the post counts; its thread lists them.
  Failed(usize),
  Idle(Job),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Alert {
  pub(super) kind: Kind,
  /// The post names the account as plain text, so nobody was notified.
  pub(super) muted: bool,
}

/// The alert that `message` is, or None for every other message: another author, a thread reply, a post that names
/// neither form of the account, a cancel warning, a cancel.
pub(super) fn read_alert(message: &Value, bot: &str, account: &str, person: &str) -> Option<Alert> {
  let field = |name: &str| message.get(name).and_then(Value::as_str);
  if field(USER) != Some(bot) && field(BOT_ID) != Some(bot) {
    return None;
  }
  if field("thread_ts").is_some_and(|thread| Some(thread) != field("ts")) {
    return None;
  }
  let parts: Vec<&str> = field("text")?.split(SEPARATOR).collect();
  let mention = format!("<@{person}>");
  let muted = |owner: &str| {
    if owner == mention { Some(false) } else { (owner == account).then_some(true) }
  };
  if let Some(count) = FAILED_HEAD.captures(parts.first()?) {
    let muted = muted(parts.get(1)?)?;
    return Some(Alert { kind: Kind::Failed(count[1].parse().ok()?), muted });
  }
  let [":warning:", cluster, id, owner, rule, ..] = parts.as_slice() else { return None };
  if !IDLE_RULES.iter().any(|idle| rule.starts_with(idle)) {
    return None;
  }
  let cluster = cluster.trim_matches('*').to_string();
  let id = id.strip_prefix("`#")?.strip_suffix('`')?.to_string();
  Some(Alert { kind: Kind::Idle(Job { cluster, id, line: String::new() }), muted: muted(owner)? })
}

/// The jobs that the alert bot's replies list, each once, in their order. The lines sit in blocks or attachments, so
/// every string of a reply is read.
pub(super) fn listed_jobs(replies: &[Value], bot: &str) -> Vec<Job> {
  let mut jobs: Vec<Job> = Vec::new();
  let from_bot = |reply: &&Value| {
    [USER, BOT_ID].iter().any(|name| reply.get(*name).and_then(Value::as_str) == Some(bot))
  };
  for reply in replies.iter().filter(from_bot) {
    each_string(reply, &mut |text| {
      for found in JOB_LINE.captures_iter(text) {
        let (cluster, id) = (found[1].to_string(), found[2].to_string());
        if !jobs.iter().any(|job| job.cluster == cluster && job.id == id) {
          jobs.push(Job { cluster, id, line: found[0].to_string() });
        }
      }
    });
  }
  jobs
}

fn each_string(value: &Value, read: &mut impl FnMut(&str)) {
  match value {
    Value::String(text) => read(text),
    Value::Array(items) => items.iter().for_each(|item| each_string(item, read)),
    Value::Object(fields) => fields.values().for_each(|item| each_string(item, read)),
    _ => {}
  }
}
