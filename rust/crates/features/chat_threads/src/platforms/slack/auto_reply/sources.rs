//! The source filters of the auto-reply, applied in code before any material reaches the writer. A prompt never widens
//! them, and a result that a filter cannot read is dropped.

use anyhow::{Context, Result};
use chrono::{Days, NaiveDate};
use serde_json::Value;

use super::burst_read::Burst;
use super::message;

/// The most searches one decision makes; the classifier's list is trimmed to this.
const MAX_SEARCHES: usize = 5;

/// The most result pages one Slack search reads, so a busy search cannot hold a run.
pub const SEARCH_PAGE_LIMIT: u64 = 3;

/// Whether a Slack search match may reach the writer: a public channel and nothing else. The match's channel object
/// must mark it `is_channel` and clear each of the private, direct-message, group-direct-message and externally shared
/// flags. A missing flag, or a match without a channel object, drops the match.
pub fn admit_slack_match(channel: Option<&Value>) -> bool {
  let Some(channel) = channel else {
    return false;
  };
  let flag = |name: &str| channel.get(name).and_then(Value::as_bool);
  flag("is_channel") == Some(true)
    && ["is_private", "is_im", "is_mpim", "is_ext_shared"]
      .iter()
      .all(|name| flag(name) == Some(false))
}

/// Whether a Slack search match is a message of `burst`: the same channel and the asker's message of the burst. Such a
/// match is the question itself, which the burst already gives as context, so it is never a source.
pub fn is_burst_message(hit: &Value, burst: &Burst) -> Result<bool> {
  let channel = hit
    .pointer("/channel/id")
    .and_then(Value::as_str)
    .context("Slack search match has no channel id")?;
  let ts = message::ts(hit)?;
  Ok(channel == burst.channel && burst.holds(ts))
}

/// Whether a GitHub result from `owner`'s repository may reach the writer: the owner is one of `orgs` (compared without
/// case), and the repository reads `public` or `internal` for the result. Any other visibility, or none, drops it.
pub fn admit_repository(owner: &str, visibility: Option<&str>, orgs: &[String]) -> bool {
  orgs.iter().any(|org| org.eq_ignore_ascii_case(owner))
    && matches!(visibility, Some("public" | "internal"))
}

/// The searches for the classifier's words, one for each entry of its list: a source that holds one entry seldom holds
/// them all. Quotes, colons, control characters and the dashes before a word are removed so that no entry can add a
/// search operator.
pub fn searches(words: &[String]) -> Vec<String> {
  words
    .iter()
    .map(|entry| {
      entry.chars().filter(|c| !c.is_control() && *c != '"' && *c != ':').collect::<String>()
    })
    .map(|entry| {
      let words: Vec<&str> =
        entry.split_whitespace().map(|word| word.trim_start_matches('-')).collect();
      words.join(" ").trim().to_string()
    })
    .filter(|entry| !entry.is_empty())
    .take(MAX_SEARCHES)
    .collect()
}

/// The Slack search text with its date bound. Slack reads `before:` in the searcher's own timezone, so the bound is two
/// days after the as-of day: it holds the as-of instant in any timezone. The exact cut is made in code.
pub fn dated_slack_query(query: &str, as_of_day: NaiveDate) -> Result<String> {
  let bound =
    as_of_day.checked_add_days(Days::new(2)).context("the as-of day has no search bound")?;
  Ok(format!("{query} before:{bound}"))
}

/// The link of a source, or None when it has none. An empty link is no link.
pub fn link_of(link: Option<&str>) -> Option<String> {
  link.filter(|link| !link.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
  use chrono::NaiveDate;
  use serde_json::json;

  use super::{admit_repository, admit_slack_match, dated_slack_query, link_of, searches};

  fn orgs() -> Vec<String> {
    vec!["Example-Org".to_string()]
  }

  #[test]
  fn only_a_public_channel_match_is_admitted() {
    let public = json!({"is_channel": true, "is_private": false, "is_im": false, "is_mpim": false, "is_ext_shared": false});
    assert!(admit_slack_match(Some(&public)));
    let hostile_cases = [
      json!({"is_channel": true, "is_private": true, "is_im": false, "is_mpim": false, "is_ext_shared": false}),
      json!({"is_channel": false, "is_private": true, "is_im": false, "is_mpim": false, "is_ext_shared": false}),
      json!({"is_channel": false, "is_private": false, "is_im": true, "is_mpim": false, "is_ext_shared": false}),
      json!({"is_channel": true, "is_private": false, "is_im": false, "is_mpim": true, "is_ext_shared": false}),
      json!({"is_channel": true, "is_private": false, "is_im": false, "is_mpim": false, "is_ext_shared": true}),
      json!({"is_channel": true, "is_private": false, "is_im": false, "is_mpim": false}),
      json!({"is_channel": "true"}),
    ];
    for case in &hostile_cases {
      assert!(!admit_slack_match(Some(case)), "admitted {case}");
    }
    assert!(!admit_slack_match(None));
  }

  #[test]
  fn a_repository_result_needs_an_org_owner_and_a_readable_public_or_internal_visibility() {
    assert!(admit_repository("example-org", Some("public"), &orgs()));
    assert!(admit_repository("Example-Org", Some("internal"), &orgs()));
    assert!(!admit_repository("Example-Org", Some("private"), &orgs()));
    assert!(!admit_repository("Example-Org", None, &orgs()));
    assert!(!admit_repository("Example-Org", Some(""), &orgs()));
    assert!(!admit_repository("other-org", Some("public"), &orgs()));
  }

  #[test]
  fn search_words_cannot_add_an_operator() {
    let words = vec!["deploy".to_string(), "in:private-room".to_string(), "from:\"x\"".to_string()];
    assert_eq!(searches(&words), ["deploy", "inprivate-room", "fromx"]);
    assert_eq!(searches(&["ls --team".to_string(), "-- -x".to_string()]), ["ls team", "x"]);
    assert!(searches(&[" ".to_string(), "\"\"".to_string()]).is_empty());
  }

  #[test]
  fn a_slack_search_carries_a_date_bound_two_days_after_the_as_of_day() {
    let day = NaiveDate::from_ymd_opt(2025, 12, 30).unwrap();
    assert_eq!(dated_slack_query("deploy", day).unwrap(), "deploy before:2026-01-01");
  }

  #[test]
  fn an_empty_link_is_no_link() {
    assert_eq!(link_of(Some("")), None);
    assert_eq!(link_of(None), None);
    assert_eq!(link_of(Some("https://example.test/a")).as_deref(), Some("https://example.test/a"));
  }
}
