//! The Now line's round: the record of each Now read, the verdict that a replayed read gives, and the split of a read's
//! findings into the ones that hold the set and the shorthands that it lists.
//!
//! The round count itself is `ask_rounds`' window: each Now read counts as one held or unheld read in it. A finding of
//! question (1) or (4) holds the set at every count. A shorthand of question (2) holds it while fewer than
//! `SHORTHAND_HOLD_LIMIT` held reads precede it. Once that many precede it, a read whose only finding is a shorthand
//! stores, and the command lists each such shorthand. Question (3), the claims, is checked by `now_claim` and never
//! holds the window.

use charliebot_agents::cli_host::CliHost;
use charliebot_cli_common::client;
use charliebot_cli_common::exit::CliExit;
use charliebot_cli_common::response::field;
use charliebot_core::config::CallClass;
use charliebot_services::FeatureContext;
use charliebot_tasks::cold_read;
use charliebot_tasks::cold_read_probe::block_on;
use serde_json::{Value, json};

use crate::ask_rounds::{NowRound, Replay};
use crate::cli_requests::ColdReadCheck;
use crate::cold_read_record::{self, CheckRecord};
use crate::now_read::{self, NowAnswer, NowFinding, NowRead, NowReading, NowTest};
use crate::reply;
use crate::reply_shared::WebReplyError;
use crate::route_paths::COLD_READ_CHECK_PATH;
use crate::status_record::NOW_SHA256;

/// The held Now reads that must precede a read whose only finding is a shorthand before the set stores on it.
pub(crate) const SHORTHAND_HOLD_LIMIT: usize = 2;

/// The digest of a Now text, which the Now record and the replay lookup name.
pub(crate) fn digest_of(text: &str) -> String {
  charliebot_core::text_repr::sha256_bytes_hex(text.as_bytes())
}

/// The finding strings of one Now answer, as the record keeps them: the refusal line of each finding.
pub(crate) fn recorded_findings(answer: &str) -> anyhow::Result<Vec<String>> {
  Ok(now_read::judge(answer)?.findings.iter().map(NowFinding::refusal_line).collect())
}

/// Records one Now read under the Now text it judged, with its backend, its answer and the findings the answer gives.
pub(crate) async fn record_check(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  backend: &str,
  answer: &str,
) -> Result<Value, WebReplyError> {
  reply::require_manager_session(features, session_id).await?;
  let findings = recorded_findings(answer).map_err(WebReplyError::Failed)?;
  let digest = digest_of(text);
  cold_read_record::record(
    features,
    session_id,
    CheckRecord {
      name: cold_read::NOW,
      backend,
      answer: Some(answer),
      digest_field: NOW_SHA256,
      digest: &digest,
      findings: Some(&findings),
      passed: None,
      run: None,
      link: None,
      target: None,
    },
  )
  .await
  .map_err(WebReplyError::Failed)?;
  Ok(json!({NOW_SHA256: digest}))
}

/// The verdict of one Now read. A submitted text that the window already read gets that read's answer again, and the
/// model is not asked. Any other text is read by `fresh`.
pub(crate) fn verdict_read(
  replay: Option<&Replay>,
  fresh: impl FnOnce() -> Result<NowRead, CliExit>,
) -> Result<NowRead, CliExit> {
  let Some(replay) = replay else { return fresh() };
  let reading =
    now_read::judge(&replay.answer).map_err(|error| CliExit::error(format!("{error:#}")))?;
  Ok(NowRead::Answered(NowAnswer {
    answer: replay.answer.clone(),
    backend: replay.backend.clone(),
    reading,
  }))
}

/// Splits the findings of one Now read by the held reads that precede it: the findings that hold the set, and the
/// shorthands that the set lists and does not hold. A shorthand is listed only when no other finding stands beside it
/// and `SHORTHAND_HOLD_LIMIT` held reads precede it.
pub(crate) fn split(
  findings: Vec<NowFinding>,
  held_reads: usize,
) -> (Vec<NowFinding>, Vec<NowFinding>) {
  let (shorthands, refusing): (Vec<NowFinding>, Vec<NowFinding>) =
    findings.into_iter().partition(|finding| finding.test == NowTest::Shorthand);
  if refusing.is_empty() && held_reads >= SHORTHAND_HOLD_LIMIT {
    return (Vec::new(), shorthands);
  }
  (refusing.into_iter().chain(shorthands).collect(), Vec::new())
}

/// The line that lists one shorthand the set stores without holding it.
pub(crate) fn listed_line(finding: &NowFinding) -> String {
  format!(
    "Listed, not held: {} — a shorthand without a gloss, listed after {SHORTHAND_HOLD_LIMIT} held reads of the Now",
    finding.quote
  )
}

/// The parts of one `status set` Now check: the reading whose findings hold the set and whose claims it checks, and the
/// shorthands that the set lists without holding it.
#[derive(Default)]
pub(crate) struct NowCheck {
  pub(crate) reading: NowReading,
  pub(crate) listed: Vec<NowFinding>,
}

/// The outcome of a Now check: the checked parts, or each failed light attempt as (backend, error) when no backend
/// answered.
pub(crate) enum NowOutcome {
  Checked(NowCheck),
  Unanswered(Vec<(String, String)>),
}

/// The Now check of `status set` for a changed Now text. The unread result carries the window's round of that text. The
/// verdict comes from a replay or a fresh read, and the read is recorded under the text it judged. Its findings are then
/// split by the held reads that precede it.
pub(crate) fn check_now(
  host: &CliHost,
  session_id: &str,
  now: &str,
  unread: &Value,
) -> Result<NowOutcome, CliExit> {
  let round: NowRound =
    serde_json::from_value(field(unread, "now_round")?.clone()).map_err(|error| {
      CliExit::error(format!("the unread result's now_round is malformed: {error}"))
    })?;
  let answer = match verdict_read(round.replay.as_ref(), || {
    now_read::read(host, now, |budget, prompt, system_prompt| {
      block_on(cold_read::run_probe_within(host, CallClass::Probe, prompt, system_prompt, budget))
        .map_err(anyhow_exit)
    })
  })? {
    NowRead::Answered(answer) => answer,
    NowRead::Unanswered { attempts } => return Ok(NowOutcome::Unanswered(attempts)),
  };
  let check = ColdReadCheck {
    session_id,
    name: cold_read::NOW,
    text: Some(now),
    item: None,
    backend: &answer.backend,
    findings: None,
    answer: Some(&answer.answer),
  };
  client::post_typed::<_, Value>(COLD_READ_CHECK_PATH, &check, None, &[])?;
  let (holds, listed) = split(answer.reading.findings, round.held_reads);
  Ok(NowOutcome::Checked(NowCheck {
    reading: NowReading { findings: holds, claims: answer.reading.claims },
    listed,
  }))
}

fn anyhow_exit(error: anyhow::Error) -> CliExit {
  CliExit::error(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
  use charliebot_tasks::cold_read::LightProbe;

  use super::*;
  use crate::now_read::read_probe;

  /// A replay of a read that listed one shorthand.
  fn replay() -> Replay {
    Replay {
      answer: "(1) none\n(2) \"协议 25\"\n(3) none\n(4) none".to_string(),
      backend: "probe-option".to_string(),
    }
  }

  fn finding(test: NowTest, quote: &str) -> NowFinding {
    NowFinding { test, quote: quote.to_string() }
  }

  fn quotes(findings: &[NowFinding]) -> Vec<&str> {
    findings.iter().map(|finding| finding.quote.as_str()).collect()
  }

  #[test]
  fn a_replayed_text_gets_its_recorded_verdict_and_the_model_is_not_asked() {
    let verdict = verdict_read(Some(&replay()), || panic!("a replayed text is not read again"))
      .expect("the replay is judged");

    let NowRead::Answered(answered) = verdict else { panic!("the replay answers") };
    assert_eq!(answered.backend, "probe-option");
    assert_eq!(answered.reading.findings, [finding(NowTest::Shorthand, "\"协议 25\"")]);
  }

  #[test]
  fn a_text_with_no_replay_asks_the_model_once() {
    let mut asked = 0;
    let verdict = verdict_read(None, || {
      asked += 1;
      Ok(NowRead::Unanswered { attempts: Vec::new() })
    })
    .expect("the fresh read returns");

    assert_eq!(asked, 1);
    assert!(matches!(verdict, NowRead::Unanswered { .. }));
  }

  #[test]
  fn a_refusing_finding_holds_the_set_at_every_count() {
    for held in [0, SHORTHAND_HOLD_LIMIT, 5] {
      let (holds, listed) = split(vec![finding(NowTest::UserAction, "Pick A or B.")], held);
      assert_eq!(quotes(&holds), ["Pick A or B."], "held reads {held}");
      assert!(listed.is_empty(), "held reads {held}");
    }
  }

  #[test]
  fn a_rule_wording_finding_holds_the_set_at_every_count() {
    let (holds, _) =
      split(vec![finding(NowTest::RuleWording, "Reply to withdraw.")], SHORTHAND_HOLD_LIMIT);
    assert_eq!(quotes(&holds), ["Reply to withdraw."]);
  }

  #[test]
  fn a_shorthand_holds_below_the_limit_and_is_listed_at_it() {
    let shorthands =
      || vec![finding(NowTest::Shorthand, "协议 25"), finding(NowTest::Shorthand, "DCL")];

    for held in 0..SHORTHAND_HOLD_LIMIT {
      let (holds, listed) = split(shorthands(), held);
      assert_eq!(quotes(&holds), ["协议 25", "DCL"], "held reads {held}");
      assert!(listed.is_empty(), "held reads {held}");
    }
    let (holds, listed) = split(shorthands(), SHORTHAND_HOLD_LIMIT);
    assert!(holds.is_empty());
    assert_eq!(quotes(&listed), ["协议 25", "DCL"]);
  }

  #[test]
  fn a_refusing_finding_beside_a_shorthand_refuses_at_the_limit() {
    let findings =
      vec![finding(NowTest::Shorthand, "协议 25"), finding(NowTest::UserAction, "Approve it.")];
    let (holds, listed) = split(findings, SHORTHAND_HOLD_LIMIT);

    assert_eq!(quotes(&holds), ["Approve it.", "协议 25"]);
    assert!(listed.is_empty());
  }

  #[test]
  fn a_user_action_read_holds_at_the_limit_with_a_fake_model() {
    let answer = "(1) \"Pick A or B on the plan page.\"\n(2) \"协议 25\"\n(3) none\n(4) none";
    let fake_probe = || LightProbe {
      attempts: Vec::new(),
      backend_id: Some("probe-option".to_string()),
      answer: Some(answer.to_string()),
    };
    let verdict = read_probe("probe", "system", |_, _, _| Ok(fake_probe()));
    let NowRead::Answered(answered) = verdict.expect("the fake model answers") else {
      panic!("the fake model answers")
    };
    let (holds, listed) = split(answered.reading.findings, SHORTHAND_HOLD_LIMIT);

    assert_eq!(quotes(&holds), ["\"Pick A or B on the plan page.\"", "\"协议 25\""]);
    assert!(listed.is_empty());
  }

  #[test]
  fn a_listed_line_names_its_shorthand() {
    let line = listed_line(&finding(NowTest::Shorthand, "C1"));
    assert!(line.starts_with("Listed, not held: C1"), "{line}");
  }
}
