//! The gates of a Remaining list: the length cap of each item, and the findings rounds of its reads.
//!
//! An item of a status set's `remaining` list is at most `MAX_ITEM_CHARS` Unicode scalar values long. A set that holds a
//! longer item stores nothing, and the check runs before any cold read, so no round overrides it.
//!
//! The Remaining cold read answers one `OWNERSHIP:` line for each item that fails the ownership boundary, or one
//! `OWNERSHIP: none` line, and one `ITEM` line per item for the split question. Its findings are the failing items of
//! the ownership lines and the items the split lines name as lines of work of their own.
//!
//! The server judges each read once (`status::record_remaining_check`): the findings it records are the findings it
//! answers with as hold lines, and the findings the next submission counts.
//!
//! - A pass holds until the turn's next input. An item whose text passed the ownership question in an earlier read
//!   since the last input gets no ownership finding, whatever its position; the read's record lists these texts in
//!   `passed`. A new input can bring facts that move an item to another session, so it ends the pass.
//! - Two held reads are the bound. Reads that hold count together whatever list each judged, from the later of the
//!   turn's last input and its last status store. After two of them the next submission stores without a read. The
//!   findings stay on the reads' records, as the findings of an ask read do.
//! - A list whose read passed since the last input needs no second read.
//!
//! A line of the answer may open with its question's name as a heading (`skip_question_heading`), as in
//! `**Ownership:** OWNERSHIP: none`; it reads as the line without the heading.
//!
//! An answer whose `OWNERSHIP:` lines do not read is a reader-format fault. `read_answer` reads it again within the
//! reader-fault bound, and the last unreadable read ends the check with the reader-fault error; no verdict is assumed.
//! Split lines that do not name every item of the list give no finding and log a line; they hold and fail nothing.

use std::collections::HashSet;

use axum::http::StatusCode;
use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_core::event_types::WEB_STATUS;
use charliebot_core::text_repr::sha256_bytes_hex;
use charliebot_store::metadata::UtcDateTime;
use charliebot_tasks::cold_read_probe::{
  LightProbe, REMAINING_PROBE_TIMEOUT, block_on, read_until_answer, run_probe_within_limit,
};
use charliebot_tasks::cold_read_reread::ReadBudget;
use charliebot_tasks::{cold_read, session_turn};
use serde_json::{Value, json};

use crate::cold_read_record::{PASSED_FIELD, cold_read_record_name, remaining_read_text};
use crate::reply::WebReplyError;
use crate::status_record::REMAINING_SHA256;

/// The longest item of a Remaining list, in Unicode scalar values.
pub(crate) const MAX_ITEM_CHARS: usize = 400;

/// The label of the answer line that names an item failing the ownership boundary, or `none`.
const OWNERSHIP_LABEL: &str = "OWNERSHIP:";

/// The field of the server's answer to a recorded Remaining read that carries the read's hold lines.
pub(crate) const HOLDS_FIELD: &str = "holds";

/// The count of held reads after which the next submission stores without a read.
const HELD_READS_BOUND: usize = 2;

/// Refuse a list whose item is longer than `MAX_ITEM_CHARS`, naming each such item by its number and length.
pub(crate) fn refuse_long_items(items: &[String]) -> Result<(), WebReplyError> {
  let refusals: Vec<String> = items
    .iter()
    .enumerate()
    .map(|(index, item)| (index + 1, item.chars().count()))
    .filter(|(_, length)| *length > MAX_ITEM_CHARS)
    .map(|(number, length)| {
      format!("- Remaining item {number} has {length} characters; the limit is {MAX_ITEM_CHARS}")
    })
    .collect();
  if refusals.is_empty() {
    return Ok(());
  }
  Err(WebReplyError::refused(
    StatusCode::UNPROCESSABLE_ENTITY,
    format!(
      "Status set refused; nothing was stored:\n{}\nA batch of items belongs in a file in the session directory, and \
       one item names the batch and links the file.",
      refusals.join("\n")
    ),
  ))
}

/// The findings of a Remaining cold read's ownership answer: the text after each `OWNERSHIP:` line that names a failing
/// item, in answer order. A line that says none, explained or not (`says_none`), is never a finding. An answer with no
/// `OWNERSHIP:` line, a line with no text, or a bare `none` line beside a finding is refused.
/// A repeated label on one line reads as one label, so `**OWNERSHIP:** OWNERSHIP: none` is a `none` line.
/// An `Ownership` heading may stand before the label.
pub(crate) fn ownership_findings(answer: &str) -> anyhow::Result<Vec<String>> {
  let values: Vec<String> = answer.lines().filter_map(ownership_value).collect();
  anyhow::ensure!(
    !values.is_empty(),
    "the Remaining cold-read answer has no `{OWNERSHIP_LABEL}` line; the answer:\n{answer}"
  );
  anyhow::ensure!(
    values.iter().all(|value| !value.is_empty()),
    "an `{OWNERSHIP_LABEL}` line of the Remaining cold-read answer has no text; the answer:\n{answer}"
  );
  let findings: Vec<String> = values.iter().filter(|value| !says_none(value)).cloned().collect();
  anyhow::ensure!(
    findings.is_empty() || !values.iter().any(|value| is_bare_none(value)),
    "the `{OWNERSHIP_LABEL}` lines of the Remaining cold-read answer say both none and a finding; the answer:\n{answer}"
  );
  Ok(findings)
}

/// The text of `body` after a heading of the question `name`: the name in any letter case, then an ASCII or full-width
/// colon, with the characters `is_markup` accepts skipped on both sides of the colon. `body` itself when it opens with no
/// such heading. The caller has already skipped what leads the line.
pub(crate) fn skip_question_heading<'a>(
  body: &'a str,
  name: &str,
  is_markup: fn(char) -> bool,
) -> &'a str {
  body
    .split_at_checked(name.len())
    .filter(|(head, _)| head.eq_ignore_ascii_case(name))
    .and_then(|(_, rest)| rest.trim_start_matches(is_markup).strip_prefix([':', '：']))
    .map_or(body, |rest| rest.trim_start_matches(is_markup))
}

/// The text after the `OWNERSHIP:` label of a line, with the markup around the label skipped. The label opens the line or
/// follows an `Ownership` heading. Each label repeated after the first is skipped as well, so the line reads as one
/// label.
fn ownership_value(line: &str) -> Option<String> {
  let body =
    line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '>' | '-'));
  // The bare label goes first: it spells the heading too, and reading it as one would leave no label.
  let labelled = body.strip_prefix(OWNERSHIP_LABEL).or_else(|| {
    skip_question_heading(body, "Ownership", is_label_markup).strip_prefix(OWNERSHIP_LABEL)
  })?;
  let mut value = trim_markup(labelled);
  while let Some(rest) = value.strip_prefix(OWNERSHIP_LABEL) {
    value = trim_markup(rest);
  }
  Some(value.to_string())
}

/// The text with the whitespace and the markup characters around it removed.
fn trim_markup(text: &str) -> &str {
  text.trim_matches(is_label_markup)
}

/// Whether `c` is a space, a bold star or a code tick: the markup that may sit around a label or a value.
fn is_label_markup(c: char) -> bool {
  c.is_whitespace() || matches!(c, '*' | '`')
}

/// Whether an ownership value is the word `none` alone, with any final full stop.
fn is_bare_none(value: &str) -> bool {
  value.trim_end_matches(['.', '。']).trim().eq_ignore_ascii_case("none")
}

/// Whether an ownership value says none: `none`, alone or followed by punctuation that opens an explanation, with or
/// without an `item <n>:` label before it. A word after `none` (`none of the workers ...`) makes it a finding.
fn says_none(value: &str) -> bool {
  let body = labelled_item(value).map_or(value, |(_, rest)| rest);
  let Some((word, rest)) = body.split_at_checked(4) else { return false };
  let rest = trim_markup(rest);
  word.eq_ignore_ascii_case("none")
    && (rest.is_empty()
      || rest.starts_with(['(', '（', '.', '。', ',', '，', ';', '；', ':', '：', '-', '—', '–']))
}

/// The item number and the text after the colon of a value in the `item <n>: <text>` form.
fn labelled_item(value: &str) -> Option<(usize, &str)> {
  let (word, rest) = value.split_at_checked(4)?;
  if !word.eq_ignore_ascii_case("item") {
    return None;
  }
  let rest = trim_markup(rest);
  let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
  let number = rest[..digits].parse().ok()?;
  let text = trim_markup(&rest[digits..]).strip_prefix([':', '：'])?;
  Some((number, trim_markup(text)))
}

/// One item's verdict on the Remaining read's split question: whether the item is a piece of work with a deliverable
/// of its own (OWN), whether its next step waits for no other item and no other item waits for it (ALONE), and how
/// many separate times the item's text has the user decide, approve, click or answer something before the item is
/// done (ASKS).
#[derive(Clone, Copy, Debug)]
struct SplitVerdict {
  own: bool,
  alone: bool,
  asks: u32,
}

/// The verdict of each item the answer's `ITEM` lines name, sorted by item number, the first line of a number
/// winning. A line counts only in the `ITEM <n> | OWN: yes or no | ALONE: yes or no | ASKS: <number>` form; every
/// other line is skipped. Empty when no line reads.
fn split_verdicts(answer: &str) -> Vec<(usize, SplitVerdict)> {
  let mut verdicts: Vec<(usize, SplitVerdict)> = Vec::new();
  for line in answer.lines() {
    let Some((number, verdict)) = split_item(line) else { continue };
    if !verdicts.iter().any(|(seen, _)| *seen == number) {
      verdicts.push((number, verdict));
    }
  }
  verdicts.sort_by_key(|(number, _)| *number);
  verdicts
}

/// The verdict of one `ITEM <n> | OWN: | ALONE: | ASKS:` line, or `None` when the line does not hold the form. A `Split`
/// heading may stand before `ITEM`.
fn split_item(line: &str) -> Option<(usize, SplitVerdict)> {
  let body =
    line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '>' | '-'));
  let body = skip_question_heading(body, "Split", is_label_markup);
  let fields: Vec<&str> = body.split('|').map(trim_markup).collect();
  if fields.len() != 4 {
    return None;
  }
  let number = fields[0].strip_prefix("ITEM")?.trim().parse::<usize>().ok()?;
  let own = yes_no(fields[1].strip_prefix("OWN:")?)?;
  let alone = yes_no(fields[2].strip_prefix("ALONE:")?)?;
  let asks =
    fields[3].strip_prefix("ASKS:")?.trim().trim_end_matches(['.', '。']).parse::<u32>().ok()?;
  (number > 0).then_some((number, SplitVerdict { own, alone, asks }))
}

/// `yes` or `no`, in any case, with the markup and a final full stop around the value skipped; `None` for any other
/// text.
fn yes_no(value: &str) -> Option<bool> {
  match trim_markup(value).trim_end_matches(['.', '。']).to_ascii_lowercase().as_str() {
    "yes" => Some(true),
    "no" => Some(false),
    _ => None,
  }
}

/// The findings of a Remaining cold read's answer, kept apart by the question that found them.
#[derive(Debug)]
pub(crate) struct Findings {
  /// The failing items of the `OWNERSHIP:` lines, in answer order.
  pub(crate) ownership: Vec<String>,
  /// The items the `ITEM` split lines name as lines of work of their own, in item order.
  pub(crate) split: Vec<String>,
}

impl Findings {
  /// Every finding, the ownership findings first: the order the read's record and its FAIL lines list them.
  pub(crate) fn all(&self) -> Vec<String> {
    self.ownership.iter().chain(&self.split).cloned().collect()
  }
}

/// The findings of a Remaining cold read's answer, as `Findings` describes. `list` is the list the read judged, and
/// `session_id` names the session in the log line of split lines that do not read.
pub(crate) fn findings(
  answer: &str,
  list: &[String],
  session_id: &str,
) -> anyhow::Result<Findings> {
  Ok(Findings {
    ownership: ownership_findings(answer)?,
    split: split_findings(answer, list, session_id),
  })
}

/// The findings of the answer's split lines: one per item that reads as a line of work of its own — OWN yes, ALONE
/// yes, ASKS two or more, and not the last item, the Goal's completion condition. The lines must name every item of
/// `list`; missing or unreadable lines give no finding and log `remaining_split_lines_unreadable`.
fn split_findings(answer: &str, list: &[String], session_id: &str) -> Vec<String> {
  let verdicts = split_verdicts(answer);
  let covers_every_item = verdicts.len() == list.len()
    && verdicts.iter().enumerate().all(|(index, (number, _))| *number == index + 1);
  if !covers_every_item {
    tracing::info!(session = %session_id, items = list.len(), "remaining_split_lines_unreadable");
    return Vec::new();
  }
  verdicts
    .iter()
    .filter(|(_, verdict)| verdict.own && verdict.alone && verdict.asks >= 2)
    .filter(|(number, _)| *number != list.len())
    .map(|(number, _)| {
      format!(
        "item {number} {:?} is a line of work of its own; \"Split by decisions\" in \
         prompts/task_manager.md states the rule: hand it to the lead session that owns it, or open a manager \
         child for it. A split the user has already decided stands.",
        list[number - 1]
      )
    })
    .collect()
}

/// Drops each ownership finding on an item whose text `earlier` holds, and returns the texts of `list` that this read
/// passed or that keep an earlier pass, in list order. A finding that names no item of `list` in the `item <n>:` form
/// holds, and the read then passes no further text, since the finding may be about any of them.
pub(crate) fn keep_passes(
  findings: &mut Findings,
  list: &[String],
  earlier: &HashSet<String>,
) -> Vec<String> {
  let mut held: HashSet<&String> = HashSet::new();
  let mut unattributed = false;
  findings.ownership.retain(|finding| {
    let item = labelled_item(finding)
      .and_then(|(number, _)| number.checked_sub(1))
      .and_then(|index| list.get(index));
    match item {
      Some(item) if earlier.contains(item) => false,
      Some(item) => {
        held.insert(item);
        true
      }
      None => {
        unattributed = true;
        true
      }
    }
  });
  list
    .iter()
    .filter(|item| earlier.contains(*item) || (!unattributed && !held.contains(item)))
    .cloned()
    .collect()
}

/// The item texts that the Remaining reads written after `since` passed. A record without `passed` gives none.
pub(crate) fn passed_since(turn: &[Value], since: Option<UtcDateTime>) -> HashSet<String> {
  remaining_reads(turn, since)
    .filter_map(|event| event[PASSED_FIELD].as_array())
    .flatten()
    .filter_map(Value::as_str)
    .map(str::to_string)
    .collect()
}

/// Reads with `read` until the ownership lines of its answer read (`ownership_findings`), within the reader-fault bound.
pub(crate) fn read_answer(
  read: impl FnMut(&ReadBudget) -> anyhow::Result<LightProbe>,
) -> anyhow::Result<LightProbe> {
  read_until_answer(read, ownership_findings)
}

/// The Remaining probe of a status set: one light-backend read of `prompt`, each attempt bounded by
/// `REMAINING_PROBE_TIMEOUT` and the read's total limit, read again through `read_answer` when its ownership lines do
/// not read.
pub(crate) fn read_remaining_probe(
  host: &CliHost,
  call_class: CallClass,
  prompt: &str,
  system_prompt: &str,
) -> anyhow::Result<LightProbe> {
  read_answer(|budget| {
    block_on(run_probe_within_limit(
      host,
      call_class,
      prompt,
      system_prompt,
      budget,
      REMAINING_PROBE_TIMEOUT,
    ))
  })
}

/// The refusal lines of a read that holds the list: each finding, then — only when an ownership finding holds — the
/// instruction to follow the ownership rule in the Remaining lists written from now on. Empty when the read holds
/// nothing.
pub(crate) fn hold_lines(findings: &Findings) -> Vec<String> {
  let all = findings.all();
  if all.is_empty() {
    return Vec::new();
  }
  let mut lines: Vec<String> =
    all.iter().map(|finding| format!("FAIL Remaining: {finding}")).collect();
  if !findings.ownership.is_empty() {
    lines.push(
      "Write each Remaining item from now on by the ownership rule in prompts/web_reply.md."
        .to_string(),
    );
  }
  lines
}

/// Whether the next submission of `list` reads it cold. `previous` is the stored list that the set replaced, when it
/// did. It stores without a read when a read of the same content passed since `since`, the turn's last input, or when
/// `HELD_READS_BOUND` reads held since the later of `since` and the turn's last status store, whatever list each of
/// them judged. A set that leaves a list unchanged needs no read of a list this turn already stored.
pub(crate) fn needs_read(
  turn: &[Value],
  since: Option<UtcDateTime>,
  list: &[String],
  previous: Option<&[String]>,
) -> bool {
  if previous.is_none() && stored_this_turn(turn, list) {
    return false;
  }
  let digest = read_digest(list, previous);
  if remaining_reads(turn, since)
    .any(|event| event[REMAINING_SHA256].as_str() == Some(digest.as_str()) && !holds(event))
  {
    return false;
  }
  let after_store =
    turn.iter().rposition(|event| event["type"] == WEB_STATUS).map_or(0, |index| index + 1);
  remaining_reads(&turn[after_store..], since).filter(|event| holds(event)).count()
    < HELD_READS_BOUND
}

/// The digest that a Remaining read of `list` carries: the SHA-256 of the text the read records for the list and the
/// list it replaced.
fn read_digest(list: &[String], previous: Option<&[String]>) -> String {
  let values = |list: &[String]| -> Vec<Value> { list.iter().map(|item| json!(item)).collect() };
  let previous = previous.map(values);
  sha256_bytes_hex(remaining_read_text(&values(list), previous.as_deref()).as_bytes())
}

/// The Remaining read records written after `since`, oldest first.
fn remaining_reads(turn: &[Value], since: Option<UtcDateTime>) -> impl Iterator<Item = &Value> {
  turn
    .iter()
    .filter(|event| cold_read_record_name(*event) == Some(cold_read::REMAINING))
    .filter(move |event| written_after(event, since))
}

/// Whether a read record holds its list: it has a finding.
fn holds(record: &Value) -> bool {
  record["findings"].as_array().is_some_and(|findings| !findings.is_empty())
}

/// Whether this turn stored `list` as the Remaining list after its last input, in the turn's event order. A store
/// judged the list it stored: a list that changed needed the read of its change, and a list that stayed needed its own
/// rounds before it stored.
fn stored_this_turn(turn: &[Value], list: &[String]) -> bool {
  let list = json!(list);
  let start = session_turn::last_received_index(turn).unwrap_or(0);
  turn[start..]
    .iter()
    .any(|event| event["type"] == WEB_STATUS && event[WEB_STATUS]["remaining"] == list)
}

/// Whether a record was written after `since`, the turn's last input. Every record counts when the turn has no input.
fn written_after(event: &Value, since: Option<UtcDateTime>) -> bool {
  match since {
    Some(since) => event["timestamp"]
      .as_str()
      .and_then(|text| UtcDateTime::parse(text).ok())
      .is_some_and(|written| written > since),
    None => true,
  }
}

#[cfg(test)]
mod tests {
  use charliebot_core::event_types::COLD_READ_CHECK;
  use charliebot_tasks::cold_read_reread::READER_FAULT_TRIES;

  use super::*;

  fn list(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
  }

  /// A Remaining read record of `items` that found `findings`, written at `timestamp`.
  fn read(items: &[&str], findings: &[&str], timestamp: &str) -> Value {
    json!({
      "type": COLD_READ_CHECK,
      "name": cold_read::REMAINING,
      "timestamp": timestamp,
      (REMAINING_SHA256): read_digest(&list(items), None),
      "findings": findings,
    })
  }

  #[test]
  fn an_item_of_four_hundred_characters_passes_and_one_of_four_hundred_and_one_is_refused() {
    let at_limit = "字".repeat(MAX_ITEM_CHARS);
    assert!(refuse_long_items(&[at_limit]).is_ok());

    let over = "字".repeat(MAX_ITEM_CHARS + 1);
    let error =
      refuse_long_items(&["short".to_string(), over]).expect_err("the long item is refused");
    let WebReplyError::Refused { detail, .. } = error else {
      panic!("a length refusal is a refusal")
    };
    assert!(detail.contains("Remaining item 2 has 401 characters; the limit is 400"), "{detail}");
    assert!(!detail.contains("item 1 "), "{detail}");
  }

  #[test]
  fn an_ownership_answer_with_none_finds_nothing() {
    assert_eq!(ownership_findings("Yes.\nOWNERSHIP: none").unwrap(), Vec::<String>::new());
    assert_eq!(ownership_findings("Yes.\n**OWNERSHIP:** none。").unwrap(), Vec::<String>::new());
  }

  #[test]
  fn an_explained_none_line_is_not_a_finding() {
    for line in [
      "OWNERSHIP: none（第 2 项是最后一项，即 Goal 完成条件，免除\"只剩你的决定\"的判定）",
      "OWNERSHIP: none**（列表为空，没有需要判定归属的条目）",
      "OWNERSHIP: item 2: none（等待方是用户，但下一步「开工」由本会话执行，合格）",
    ] {
      assert_eq!(ownership_findings(line).unwrap(), Vec::<String>::new(), "{line}");
    }
    let beside = "OWNERSHIP: item 1: the parent takes it.\n\
                  OWNERSHIP: none（除上一行外，其余条目的下一步都由本会话或其工作者承担）";
    assert_eq!(ownership_findings(beside).unwrap(), ["item 1: the parent takes it."]);
    let finding = "item 1: none of this session's workers takes the next step.";
    assert_eq!(ownership_findings(&format!("OWNERSHIP: {finding}")).unwrap(), [finding]);
  }

  #[test]
  fn a_finding_that_names_no_single_item_holds_and_passes_no_further_text() {
    let list = list(&["a", "b", "c"]);
    let earlier = HashSet::from(["a".to_string()]);
    let mut found = Findings {
      ownership: vec!["items 2 and 3: the parent takes them.".to_string()],
      split: Vec::new(),
    };
    assert_eq!(keep_passes(&mut found, &list, &earlier), ["a"]);
    assert_eq!(found.ownership.len(), 1);
  }

  #[test]
  fn an_ownership_answer_names_each_failing_item_with_its_reason() {
    let answer = "No.\nOWNERSHIP: item 2: the next step belongs to the parent session.\nOWNERSHIP: item 4: waits on the user only.";

    assert_eq!(
      ownership_findings(answer).unwrap(),
      ["item 2: the next step belongs to the parent session.", "item 4: waits on the user only."]
    );
  }

  #[test]
  fn an_ownership_answer_without_a_line_or_with_a_conflict_is_refused() {
    assert!(ownership_findings("Yes.").is_err());
    assert!(
      ownership_findings("Yes.\nOWNERSHIP: none\nOWNERSHIP: item 1: the parent takes it.").is_err()
    );
    assert!(ownership_findings("Yes.\nOWNERSHIP:").is_err());
  }

  #[test]
  fn a_repeated_ownership_label_on_one_line_reads_as_one_label() {
    assert_eq!(
      ownership_findings("Yes.\n**OWNERSHIP:** OWNERSHIP: none").unwrap(),
      Vec::<String>::new()
    );
    assert_eq!(
      ownership_findings("Yes.\n**OWNERSHIP:** OWNERSHIP: none。").unwrap(),
      Vec::<String>::new()
    );
    assert_eq!(
      ownership_findings(
        "No.\n**OWNERSHIP:** OWNERSHIP: item 2: the next step belongs to the parent session."
      )
      .unwrap(),
      ["item 2: the next step belongs to the parent session."]
    );
  }

  #[test]
  fn a_repeated_ownership_label_with_no_text_is_refused() {
    assert!(ownership_findings("Yes.\nOWNERSHIP: OWNERSHIP:").is_err());
  }

  #[test]
  fn an_ownership_heading_before_the_label_reads_as_the_label_line() {
    for line in ["**Ownership：** OWNERSHIP: none", "**Ownership:** OWNERSHIP: none"] {
      assert_eq!(ownership_findings(line).unwrap(), Vec::<String>::new(), "{line}");
    }
    assert_eq!(
      ownership_findings(
        "**Ownership：** OWNERSHIP: item 2: the next step belongs to the parent session."
      )
      .unwrap(),
      ["item 2: the next step belongs to the parent session."]
    );
    for prose in ["I would write OWNERSHIP: none", "Ownership: I would write OWNERSHIP: none"] {
      assert!(ownership_findings(prose).is_err(), "{prose}");
    }
  }

  #[test]
  fn a_split_heading_before_an_item_line_keeps_the_verdict() {
    let verdicts = split_verdicts("**Split:** ITEM 1 | OWN: yes | ALONE: yes | ASKS: 2");
    assert_eq!(verdicts.len(), 1, "{verdicts:?}");
    assert!(verdicts[0].1.own && verdicts[0].1.alone && verdicts[0].1.asks == 2);
  }

  #[test]
  fn the_split_lines_read_each_items_verdict_and_skip_every_other_line() {
    let answer = "Yes.\nOWNERSHIP: none\nITEM 1 | OWN: no | ALONE: yes | ASKS: 0\n\
                  **ITEM 2** | OWN: yes | ALONE: yes | ASKS: 2\n\
                  ITEM 3 | OWN: yes | ALONE: no | ASKS: 1 extra words";
    let verdicts = split_verdicts(answer);
    assert_eq!(verdicts.len(), 2, "{verdicts:?}");
    assert_eq!(verdicts[0].0, 1);
    assert_eq!(verdicts[1].0, 2);
    assert!(verdicts[1].1.own && verdicts[1].1.alone && verdicts[1].1.asks == 2);

    assert!(split_verdicts("Yes.\nOWNERSHIP: none").is_empty());
    assert!(split_verdicts("Yes.\nITEM 1 | OWN: maybe | ALONE: yes | ASKS: 2").is_empty());
    assert!(split_verdicts("Yes.\nITEM 1 | OWN: yes | ALONE: yes | ASKS: two").is_empty());
    let first_wins = split_verdicts(
      "Yes.\nITEM 1 | OWN: yes | ALONE: yes | ASKS: 2\nITEM 1 | OWN: no | ALONE: no | ASKS: 0",
    );
    assert_eq!(first_wins.len(), 1);
    assert!(first_wins[0].1.own, "the first line of a number wins");
  }

  /// The three-item list `findings` judges, and an answer whose milestone and ownership lines pass.
  const THREE: [&str; 3] = ["Build the parser", "Land the list", "Ship the release"];

  fn three() -> Vec<String> {
    list(&THREE)
  }

  /// The `ITEM` lines of an answer that names `named` — the items whose OWN, ALONE and ASKS verdicts hold — and
  /// passes every other item.
  fn item_lines(named: &[usize]) -> String {
    (1..=THREE.len())
      .map(|number| {
        let named = named.contains(&number);
        format!(
          "ITEM {number} | OWN: {} | ALONE: {} | ASKS: {}",
          if named { "yes" } else { "no" },
          if named { "yes" } else { "no" },
          if named { "2" } else { "0" }
        )
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  #[test]
  fn a_named_item_is_a_finding_that_names_it_and_the_split_rule() {
    let answer = format!("Yes.\nOWNERSHIP: none\n{}", item_lines(&[2]));
    let found = findings(&answer, &three(), "session").expect("the answer reads").all();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("item 2 \"Land the list\""), "{found:?}");
    assert!(found[0].contains("prompts/task_manager.md"), "{found:?}");
    assert!(found[0].contains("manager child"), "{found:?}");
    assert!(found[0].contains("already decided stands"), "{found:?}");
  }

  #[test]
  fn ownership_and_split_findings_share_one_findings_list() {
    let answer =
      format!("No.\nOWNERSHIP: item 1: the parent takes the next step.\n{}", item_lines(&[2]));
    let found = findings(&answer, &three(), "session").expect("the answer reads").all();
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("item 1: the parent takes the next step."), "{found:?}");
    assert!(found[1].contains("item 2 \"Land the list\""), "{found:?}");
  }

  #[test]
  fn each_split_disqualifier_and_the_last_item_give_no_finding() {
    // Item 2 reads OWN yes, ALONE yes, ASKS 2 in every case but the one field each case breaks.
    for (item2, why) in [
      ("ITEM 2 | OWN: yes | ALONE: yes | ASKS: 1", "ASKS below two"),
      ("ITEM 2 | OWN: yes | ALONE: no | ASKS: 2", "ALONE no"),
      ("ITEM 2 | OWN: no | ALONE: yes | ASKS: 2", "OWN no"),
    ] {
      let lines = format!(
        "ITEM 1 | OWN: no | ALONE: yes | ASKS: 0\n{item2}\nITEM 3 | OWN: no | ALONE: yes | ASKS: 0"
      );
      let answer = format!("Yes.\nOWNERSHIP: none\n{lines}");
      assert_eq!(
        findings(&answer, &three(), "session").expect("the answer reads").all(),
        Vec::<String>::new(),
        "{why}"
      );
    }
    for (lines, why) in [
      // the last item alone names nothing: it is the Goal's completion condition
      ("ITEM 1 | OWN: no | ALONE: yes | ASKS: 0\nITEM 2 | OWN: no | ALONE: yes | ASKS: 1\nITEM 3 | OWN: yes | ALONE: yes | ASKS: 2".to_string(), "the last item never names"),
      // no item names
      (item_lines(&[]), "no item asks twice"),
      // missing split lines
      (String::new(), "no ITEM lines"),
      // split lines that do not cover every item
      ("ITEM 1 | OWN: no | ALONE: yes | ASKS: 0\nITEM 2 | OWN: yes | ALONE: yes | ASKS: 2".to_string(), "one item unread"),
    ] {
      let answer = format!("Yes.\nOWNERSHIP: none\n{lines}");
      assert_eq!(
        findings(&answer, &three(), "session").expect("the answer reads").all(),
        Vec::<String>::new(),
        "{why}"
      );
    }
  }

  #[test]
  fn a_failing_read_reads_the_list_again_and_the_third_submission_stores() {
    let items = list(&["Hand the review to the parent"]);
    let hold = "item 1: the next step belongs to the parent session.";
    let mut turn: Vec<Value> = Vec::new();
    let since = UtcDateTime::parse("2026-01-01T00:00:00Z").ok();

    assert!(needs_read(&turn, since, &items, None), "the first submission reads");
    turn.push(read(&["Hand the review to the parent"], &[hold], "2026-01-01T00:00:01Z"));
    assert!(needs_read(&turn, since, &items, None), "the second submission reads again");
    turn.push(read(&["Hand the review to the parent"], &[hold], "2026-01-01T00:00:02Z"));
    assert!(!needs_read(&turn, since, &items, None), "the third submission stores");
  }

  #[test]
  fn a_passing_read_stores_and_a_revised_list_needs_its_own_read() {
    let items = list(&["Land the list"]);
    let since = UtcDateTime::parse("2026-01-01T00:00:00Z").ok();
    let turn = vec![read(&["Land the list"], &[], "2026-01-01T00:00:01Z")];

    assert!(!needs_read(&turn, since, &items, None));
    assert!(needs_read(&turn, since, &list(&["Revised milestone"]), None), "a new content is read");
  }

  #[test]
  fn the_hold_lines_print_the_ownership_rule_only_when_an_ownership_finding_holds() {
    let rule =
      "Write each Remaining item from now on by the ownership rule in prompts/web_reply.md.";

    // A read that holds nothing prints no line.
    let found =
      findings(&format!("Yes.\nOWNERSHIP: none\n{}", item_lines(&[])), &three(), "session")
        .expect("the answer reads");
    assert!(hold_lines(&found).is_empty());

    // An ownership finding prints its FAIL line and the rule for later lists.
    let found = findings(
      &format!("No.\nOWNERSHIP: item 3: waits on the user only.\n{}", item_lines(&[])),
      &three(),
      "session",
    )
    .expect("the answer reads");
    let lines = hold_lines(&found);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0], "FAIL Remaining: item 3: waits on the user only.");
    assert_eq!(lines[1], rule);

    // A split finding alone prints its FAIL line and no ownership line.
    let found =
      findings(&format!("Yes.\nOWNERSHIP: none\n{}", item_lines(&[2])), &three(), "session")
        .expect("the answer reads");
    let lines = hold_lines(&found);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("FAIL Remaining: item 2 "), "{lines:?}");

    // Both kinds print the rule once.
    let found = findings(
      &format!("No.\nOWNERSHIP: item 1: the parent takes the next step.\n{}", item_lines(&[2])),
      &three(),
      "session",
    )
    .expect("the answer reads");
    let lines = hold_lines(&found);
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[2], rule);
  }

  /// A probe whose one backend answered `answer`.
  fn probe(answer: &str) -> LightProbe {
    LightProbe {
      attempts: Vec::new(),
      backend_id: Some("light".to_string()),
      answer: Some(answer.to_string()),
    }
  }

  #[test]
  fn an_empty_ownership_line_is_read_again_and_the_second_read_passes() {
    let answers = ["No.\nOWNERSHIP:", "No.\nOWNERSHIP: none"];
    let mut reads = 0;
    let answered = read_answer(|_| {
      reads += 1;
      Ok(probe(answers[reads - 1]))
    })
    .expect("the second read reads");

    assert_eq!(reads, 2);
    assert_eq!(answered.answer.as_deref(), Some("No.\nOWNERSHIP: none"));
  }

  #[test]
  fn an_answer_that_stays_malformed_past_the_read_bound_ends_with_the_reader_fault() {
    let mut reads = 0;
    let error = read_answer(|_| {
      reads += 1;
      Ok(probe("No.\nOWNERSHIP:"))
    })
    .err()
    .expect("the last unreadable read ends the check");

    assert_eq!(reads, READER_FAULT_TRIES);
    let prefix = format!("cold-read reader fault after {READER_FAULT_TRIES} reads: ");
    assert!(error.to_string().starts_with(&prefix), "{error}");
  }
}
