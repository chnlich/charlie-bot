//! The plan-close cold read: one judge-class read that compares the approved texts with the delivery.
//!
//! The question is the `plan_close` row of `prompts/cold_read.md`. Its `MISSING` lines are the findings that hold the
//! close; the rounds that count the submissions of one plan and approved version are the `plan_close` records the
//! server reads back.

use charliebot_agents::cli_host::CliHost;
use charliebot_core::config::CallClass;
use charliebot_html::dom::{Child, Element, parse_dom};

use crate::cold_read;
use crate::cold_read_probe::{FindingsRead, read_findings};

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
) -> Result<FindingsRead, String> {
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
  read_findings(host, CallClass::Judge, &input, &system_prompt, findings_of_answer)
}

/// The text of an HTML page as the close read sees it: every visible text node, one line per block element, folded
/// blocks included, and the `script`, `style` and `svg` subtrees left out.
pub fn html_text(source: &str) -> anyhow::Result<String> {
  page_text(source, false)
}

/// [`html_text`] with each link as `[label](<address>)`.
pub fn html_text_with_addresses(source: &str) -> anyhow::Result<String> {
  page_text(source, true)
}

fn page_text(source: &str, addresses: bool) -> anyhow::Result<String> {
  let mut text = String::new();
  collect_text(&parse_dom(source)?, 0, addresses, &mut text);
  Ok(text.trim().to_string())
}

/// Appends the page text of `element`'s subtree. With `addresses`, a link keeps its address.
fn collect_text(nodes: &[Element], element: usize, addresses: bool, text: &mut String) {
  for child in &nodes[element].children {
    match child {
      Child::Text(chunk) => text.push_str(chunk),
      Child::Element(index) => {
        let tag = nodes[*index].tag.as_str();
        if matches!(tag, "script" | "style" | "svg") {
          continue;
        }
        if addresses
          && tag == "a"
          && let Some(Some(address)) = nodes[*index].attrs.get("href")
        {
          let mut label = String::new();
          collect_text(nodes, *index, addresses, &mut label);
          text.push_str(&format!("[{}](<{address}>)", label.trim()));
          continue;
        }
        if cold_read::ends_line(tag) {
          cold_read::end_line(text);
        }
        collect_text(nodes, *index, addresses, text);
        if cold_read::ends_line(tag) {
          cold_read::end_line(text);
        }
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_missing_lines_are_the_findings_and_any_other_form_is_unparsable() {
    const PUMP: &str = "MISSING | fit the pump | below 2 bar | at the plant";
    let answer = format!("ACCOUNTED | swap the valve | swapped\n\n  {PUMP}\n");
    assert_eq!(findings_of_answer(&answer).unwrap(), [PUMP]);
    for answer in [
      "\n  \n",
      "ACCOUNTED | swap the valve | swapped\nThe pump is fitted.",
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
                <body><h1>The <b>plan</b></h1><details><summary>Fold</summary><p>Folded promise.</p></details>\
                <script>var x=1;</script><svg><text>diagram</text></svg><p>Body<br>text.</p></body></html>";
    assert_eq!(html_text(page).unwrap(), "T\nThe plan\nFold\nFolded promise.\nBody\ntext.");
  }
}
