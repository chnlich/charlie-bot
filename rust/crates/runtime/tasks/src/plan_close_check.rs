//! The plan-close cold read: one judge-class read that compares the approved texts with the delivery.
//!
//! The question is the `plan_close` row of `prompts/cold_read.md`. Its `MISSING` lines are the findings that hold the
//! close; the rounds that count the submissions of one plan and approved version are the `plan_close` records the
//! server reads back.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_html::BLOCK_TAGS;
use charliebot_html::dom::{Child, Element, parse_dom};

use crate::cold_read;
use crate::cold_read_probe::{no_verdict_reason, read_probe};

/// One model read of a plan close: the backend that answered, its verbatim answer, and the findings of that answer.
pub struct CloseReading {
  pub backend: String,
  pub answer: String,
  pub findings: Vec<String>,
}

/// The findings of one answer: its `MISSING` lines. An answer is valid when every non-empty line is
/// `ACCOUNTED | <item> | <words>` or `MISSING | <item> | <words>` with a non-empty item and words, and at least one
/// line exists; anything else fails to parse and the read runs again.
pub fn findings_of_answer(answer: &str) -> anyhow::Result<Vec<String>> {
  let mut findings = Vec::new();
  let mut lines = 0;
  for line in answer.lines() {
    let line = line.trim();
    if line.is_empty() {
      continue;
    }
    lines += 1;
    let mut parts = line.splitn(3, '|');
    let verdict = parts.next().unwrap_or_default().trim();
    let item = parts.next().map(str::trim).unwrap_or_default();
    let words = parts.next().map(str::trim).unwrap_or_default();
    anyhow::ensure!(
      matches!(verdict, "ACCOUNTED" | "MISSING") && !item.is_empty() && !words.is_empty(),
      "a plan-close answer line must be `ACCOUNTED | <item> | <words>` or `MISSING | <item> | <words>`; \
       raw answer:\n{answer}"
    );
    if verdict == "MISSING" {
      findings.push(line.to_string());
    }
  }
  anyhow::ensure!(lines > 0, "a plan-close answer holds no lines; raw answer:\n{answer}");
  Ok(findings)
}

/// One read of a plan close through the `backends.calls.judge` call class. The input names the approved plan, each
/// approved understanding page and the delivery report, then the questions. `Err` carries the read's true reason,
/// for a read that gives no answer.
pub fn read_close(
  host: &CliHost,
  plan_text: &str,
  understanding_texts: &[String],
  report_text: &str,
) -> Result<CloseReading, String> {
  let (system_prompt, questions) = cold_read::row(cold_read::PLAN_CLOSE)
    .expect("the plan-close row is registered")
    .prompt_pair(&host.repo_root)
    .map_err(|error| format!("{error:#}"))?;
  let mut input = format!("APPROVED PLAN\n\n{plan_text}");
  for understanding in understanding_texts {
    input
      .push_str("\n\nAPPROVED UNDERSTANDING PAGE (each recommendation is the approved choice)\n\n");
    input.push_str(understanding);
  }
  input.push_str(&format!("\n\nDELIVERY PAGE\n\n{report_text}\n\nQUESTIONS\n\n{questions}"));
  let probe = read_probe(host, CallClass::Judge, &input, &system_prompt, findings_of_answer)
    .map_err(|error| no_verdict_reason(&error))?;
  let (Some(backend), Some(answer)) = (probe.backend_id, probe.answer) else {
    return Err(format!(
      "no judge backend answered; attempts: [{}]",
      attempts_text(&probe.attempts)
    ));
  };
  let findings = findings_of_answer(&answer).map_err(|error| format!("{error:#}"))?;
  Ok(CloseReading { backend, answer, findings })
}

/// The text of an HTML page as the close read sees it: every visible text node, one line per block element, folded
/// blocks included, and the `script`, `style` and `svg` subtrees left out.
pub fn html_text(source: &str) -> anyhow::Result<String> {
  let nodes = parse_dom(source)?;
  let mut text = String::new();
  collect_text(&nodes, 0, &mut text, false);
  Ok(text.trim().to_string())
}

/// The elements that end a line of page text: each block element, and the line break and page head.
fn ends_line(tag: &str) -> bool {
  BLOCK_TAGS.contains(&tag) || matches!(tag, "br" | "head")
}

/// Ends the text's current line, unless it is already at a line start.
fn end_line(text: &mut String) {
  if !text.is_empty() && !text.ends_with('\n') {
    text.push('\n');
  }
}

/// Appends the text of `element`'s subtree. `hidden` marks a subtree whose text is not page text.
fn collect_text(nodes: &[Element], element: usize, text: &mut String, hidden: bool) {
  for child in &nodes[element].children {
    match child {
      Child::Text(chunk) => {
        if !hidden {
          text.push_str(chunk);
        }
      }
      Child::Element(index) => {
        let tag = nodes[*index].tag.as_str();
        let hidden = hidden || matches!(tag, "script" | "style" | "svg");
        if ends_line(tag) {
          end_line(text);
        }
        collect_text(nodes, *index, text, hidden);
        if ends_line(tag) {
          end_line(text);
        }
      }
    }
  }
}

fn attempts_text(attempts: &[(String, String)]) -> String {
  attempts
    .iter()
    .map(|(backend, error)| format!("{backend}: {error}"))
    .collect::<Vec<_>>()
    .join("; ")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn accounted_and_missing_lines_parse_and_missing_lines_are_the_findings() {
    let answer = "ACCOUNTED | swap the valve | the page says the valve is swapped\n\
                  MISSING | fit the pump | the plan promises a pump below 2 bar\n";
    assert_eq!(
      findings_of_answer(answer).unwrap(),
      ["MISSING | fit the pump | the plan promises a pump below 2 bar"]
    );
  }

  #[test]
  fn a_pipe_inside_the_words_stays_in_the_words() {
    let answer = "MISSING | keep | a | b stays one item";
    assert_eq!(findings_of_answer(answer).unwrap(), ["MISSING | keep | a | b stays one item"]);
  }

  #[test]
  fn an_answer_without_lines_is_unparsable() {
    assert!(findings_of_answer("").is_err());
    assert!(findings_of_answer("  \n\n").is_err());
  }

  #[test]
  fn a_line_of_any_other_form_is_unparsable() {
    for answer in [
      "the valve is swapped",
      "MISSING | only an item",
      "ACCOUNTED |  | no item",
      "MISSING | item | ",
      "PROBABLY | item | words",
    ] {
      assert!(findings_of_answer(answer).is_err(), "{answer:?} must not parse");
    }
  }

  #[test]
  fn html_text_keeps_folded_content_and_drops_script_style_and_svg() {
    let page = "<html><head><style>p{color:red}</style><title>T</title></head>\
                <body><h1>Plan</h1><details><summary>Fold</summary><p>Folded promise.</p></details>\
                <script>var x=1;</script><svg><text>diagram</text></svg><p>Body text.</p></body></html>";
    let text = html_text(page).unwrap();
    assert!(text.contains("Plan"), "{text}");
    assert!(text.contains("Folded promise."), "{text}");
    assert!(text.contains("Body text."), "{text}");
    assert!(!text.contains("color:red"), "{text}");
    assert!(!text.contains("var x=1"), "{text}");
    assert!(!text.contains("diagram"), "{text}");
  }
}
