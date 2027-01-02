//! Reads the alert bot's posts: which ones are job alerts that name the account, and which jobs they name.
//! The text shapes are the alert bot's.

use std::sync::LazyLock;

use charliebot_core::event_types::{BOT_ID, USER};
use regex::Regex;
use serde_json::Value;

/// The part of a field that ends the parts of a one-line alert.
const SEPARATOR: &str = " · ";

/// A job line in the thread of a failure alert: ``• *cluster* `#id` name — …``. The name is optional: a line
/// that does not carry it still names the job.
static JOB_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"• \*([A-Za-z0-9_-]+)\* `#([A-Za-z0-9_-]+)`(?: (\S+) — )?[^\n]*")
    .expect("the job line pattern is valid")
});
static FAILED_HEAD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^:rotating_light: \*(\d+) jobs? failed\*$")
    .expect("the failure head pattern is valid")
});
/// The first line of a stop notice: ``:recycle: *Reclaimed on <cluster>*: <owner>'s job <label> (<size>).``
static STOP_HEAD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"^:[a-z0-9_]+: \*[^*\n]* on ([^*\n]+)\*: (?:((?:<@[A-Za-z0-9_]+>|@?[A-Za-z0-9_.-]+))'s job|a job \(owner unknown\)) (.*)$",
  )
  .expect("the stop head pattern is valid")
});
/// The first line of a stop list: ``:rotating_light: *N jobs evicted by KAI on <cluster>* within one poll.``
static STORM_HEAD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"^:rotating_light: \*\d+ jobs evicted by KAI on ([^*\n]+)\* within one poll\.")
    .expect("the stop list head pattern is valid")
});
/// One listed stop: ``• <action>: <label> of <owner>, 2 GPUs, 1 pod. <reason>``
static STORM_LINE: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(
    r"^• [^:\n]+: (.+) of ((?:<@[A-Za-z0-9_]+>|@?[A-Za-z0-9_.-]+))(?:, [0-9.]+ GPUs)?, [0-9]+ pods?(?:\.|\s|$)",
  )
  .expect("the stop list line pattern is valid")
});
/// What makes the alert bot tell a stop: the attempt's GPU-hours, the job's stop count for the day, or
/// GPU-hours that cannot be known.
static STOP_REASON: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(concat!(
    r"This attempt used [0-9.]+ GPU-hours \(at least [0-9.]+\)\.",
    r"|This is the job's [0-9]+(?:st|nd|rd|th) stop today \(UTC\)\.",
    r"|GPU-hours for this attempt are unknown\."
  ))
  .expect("the stop reason pattern is valid")
});
/// `(envelope <id>` inside a stop's job label.
static ENVELOPE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\(envelope ([0-9]+)").expect("the envelope pattern is valid"));
/// `*<name>*` inside a stop's job label.
static STAR_NAME: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"\*([^*\n]+)\*").expect("the name pattern is valid"));
/// `` `<text>` `` inside a stop's job label.
static BACKTICK: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(r"`([^`\n]+)`").expect("the quoted pattern is valid"));
/// The `*Job:*` card a warning's thread reply carries: ``*Job:* `id` name · …``.
static JOB_FIELD: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(r"\*Job:\*\s*`([^`\n]+)`\s+([^·\n]+?)\s*(?:·|\n|$)")
    .expect("the job field pattern is valid")
});

/// A job an alert names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Job {
  pub(super) cluster: String,
  pub(super) id: String,
  /// The job file's name, such as `train-x` for `stars/train-x.star`. `None` when the post does not
  /// carry it: a warning keeps it in a thread reply that the handler reads only when it needs it.
  pub(super) name: Option<String>,
  /// The alert's own words about the job: a warning's rule and deadline, a stop list's line, a failure
  /// alert's line. Empty for a stop notice, whose post already says it all.
  pub(super) line: String,
}

impl Job {
  pub(super) fn label(&self) -> String {
    format!("#{} on {}", self.id, self.cluster)
  }
}

#[derive(Debug)]
pub(super) enum Kind {
  /// `:rotating_light: *N job(s) failed*`: the post counts jobs, and its thread lists them.
  Failed(usize),
  /// A post that names its jobs in the text: a one-job `:warning:` line, a stop notice, or a stop list.
  Jobs(Vec<Job>),
}

/// Whether `owner` names the account: the mention of the person behind it, the login, or the login with
/// the `@` the alert bot puts before it.
fn names_account(owner: &str, account: &str, mention: &str) -> bool {
  owner == mention || owner.strip_prefix('@').unwrap_or(owner) == account
}

/// The alert that `message` is, or None for every other message: another author, a thread reply, a post
/// that names neither form of the account, a stop the bot did not find worth telling.
pub(super) fn read_alert(message: &Value, bot: &str, account: &str, person: &str) -> Option<Kind> {
  let field = |name: &str| message.get(name).and_then(Value::as_str);
  if field(USER) != Some(bot) && field(BOT_ID) != Some(bot) {
    return None;
  }
  if field("thread_ts").is_some_and(|thread| Some(thread) != field("ts")) {
    return None;
  }
  let text = field("text")?;
  let mention = format!("<@{person}>");
  let parts: Vec<&str> = text.split(SEPARATOR).collect();
  if let Some(count) = FAILED_HEAD.captures(parts.first()?) {
    let count = count[1].parse().ok()?;
    return names_account(parts.get(1).copied()?, account, &mention).then_some(Kind::Failed(count));
  }
  let first = text.lines().next()?;
  if let Some(found) = STORM_HEAD.captures(first) {
    let cluster = found[1].to_string();
    let mut jobs: Vec<Job> = Vec::new();
    for line in text.lines().skip(1) {
      if !STOP_REASON.is_match(line) {
        continue;
      }
      let Some(found) = STORM_LINE.captures(line) else { continue };
      if !names_account(&found[2], account, &mention) {
        continue;
      }
      let job = Job {
        cluster: cluster.clone(),
        id: stop_job_id(&found[1]),
        name: stop_job_name(&found[1]),
        line: line.strip_prefix("• ").unwrap_or(line).to_string(),
      };
      if !jobs.iter().any(|seen| seen.cluster == job.cluster && seen.id == job.id) {
        jobs.push(job);
      }
    }
    return (!jobs.is_empty()).then_some(Kind::Jobs(jobs));
  }
  if let Some(found) = STOP_HEAD.captures(first) {
    let owner = found.get(2)?;
    if !names_account(owner.as_str(), account, &mention) || !STOP_REASON.is_match(text) {
      return None;
    }
    let job = Job {
      cluster: found[1].to_string(),
      id: stop_job_id(&found[3]),
      name: stop_job_name(&found[3]),
      line: text
        .lines()
        .last()
        .filter(|line| STOP_REASON.is_match(line))
        .unwrap_or_default()
        .to_string(),
    };
    return Some(Kind::Jobs(vec![job]));
  }
  // A one-job warning line: emoji · *cluster* · `#id` · owner · rule[ · deadline]. Every rule counts;
  // the deadline, when the rule has one, is the cancel or recheck time.
  let warning = matches!(parts.first().copied(), Some(":warning:"))
    || parts.first().is_some_and(|head| head.starts_with('⚠'));
  if !warning || parts.len() < 5 {
    return None;
  }
  if !names_account(parts[3], account, &mention) {
    return None;
  }
  let cluster = parts[1].trim_matches('*').to_string();
  let id = parts[2].strip_prefix("`#")?.strip_suffix('`')?.to_string();
  Some(Kind::Jobs(vec![Job { cluster, id, name: None, line: parts[4..].join(SEPARATOR) }]))
}

/// The id a stop's job is found by: its envelope number, else the name or quoted text of its label.
fn stop_job_id(label: &str) -> String {
  if let Some(found) = ENVELOPE.captures(label) {
    return found[1].to_string();
  }
  for pattern in [&*STAR_NAME, &*BACKTICK] {
    if let Some(found) = pattern.captures(label) {
      return found[1].to_string();
    }
  }
  label.trim().to_string()
}

/// The job-file name a stop's label carries: its `*name*` or `` `name` ``, when it has one. A label that names
/// the job only by its envelope number gives None.
fn stop_job_name(label: &str) -> Option<String> {
  for pattern in [&*STAR_NAME, &*BACKTICK] {
    if let Some(found) = pattern.captures(label) {
      return Some(found[1].to_string());
    }
  }
  None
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
          let name = found.get(3).map(|name| name.as_str().to_string());
          jobs.push(Job { cluster, id, name, line: found[0].to_string() });
        }
      }
    });
  }
  jobs
}

/// The `(id, name)` pairs the alert bot's `*Job:*` cards name in a post's replies, from the bot's replies
/// only. A warning's own text does not carry the job's name; its thread does.
pub(super) fn reply_names(replies: &[Value], bot: &str) -> Vec<(String, String)> {
  let mut names: Vec<(String, String)> = Vec::new();
  let from_bot = |reply: &&Value| {
    [USER, BOT_ID].iter().any(|name| reply.get(*name).and_then(Value::as_str) == Some(bot))
  };
  for reply in replies.iter().filter(from_bot) {
    each_string(reply, &mut |text| {
      for found in JOB_FIELD.captures_iter(text) {
        let pair = (found[1].to_string(), found[2].trim().to_string());
        if !names.contains(&pair) {
          names.push(pair);
        }
      }
    });
  }
  names
}

fn each_string(value: &Value, read: &mut impl FnMut(&str)) {
  match value {
    Value::String(text) => read(text),
    Value::Array(items) => items.iter().for_each(|item| each_string(item, read)),
    Value::Object(fields) => fields.values().for_each(|item| each_string(item, read)),
    _ => {}
  }
}
