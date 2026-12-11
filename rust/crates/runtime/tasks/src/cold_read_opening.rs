//! The opening check: a cold read of the page's opening content that names each term it leaves a reader unable to
//! explain.
//!
//! The probe reads plan section 1, or a page genre's opening conclusion, and nothing else. A term explained only further
//! down therefore stays unexplained here. Two callers run the check and refuse on a listed term before anything is
//! stored: the first registration of a plan lineage (`charliebot plan present`), and the web status set of each linked
//! page that is not a plan page. A plan page's section 1 was checked at its lineage's first registration.

use std::io::ErrorKind;
use std::path::Path;

use charliebot_agents::cli_host::CliHost;
use charliebot_core::event_types;
use charliebot_html::{EventKind, VOID_TAGS, parse_with};
use charliebot_store::chat_events::{self, LineRule};
use charliebot_store::layout;

use crate::cold_read::{self, OPENING, VISIBLE_TEXT_HEADER};
use crate::cold_read_answer;

/// The file-name prefix of a plan page: the plan genre's `<genre>_` file name.
pub const PLAN_FILE_PREFIX: &str = "plan_";

/// Whether `file_name` names a plan page, whose section 1 the first registration already checked.
pub fn is_plan_page(file_name: &str) -> bool {
  file_name.rsplit('/').next().unwrap_or(file_name).starts_with(PLAN_FILE_PREFIX)
}

/// The page's opening content: plan section 1, or the opening conclusion selected by the page genre.
pub fn page_opening<'a>(page: &'a str, file_name: &str) -> anyhow::Result<&'a str> {
  let file_name = file_name.rsplit('/').next().unwrap_or(file_name);
  if file_name.starts_with("sitrep_") || file_name.starts_with("debug_") {
    return first_element_source(page, "header", "p", Some("sub"));
  }
  first_section(page)
}

/// The latest user-authored message in the session, which supplies only the words the opening reader already knows.
pub fn latest_user_words(session_dir: &Path) -> anyhow::Result<String> {
  let path = layout::chat_events_path(session_dir);
  let lines = match chat_events::read_lines(&path, LineRule::PerLine) {
    Ok(lines) => lines,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
    Err(error) => return Err(error.into()),
  };
  let mut latest = None;
  for line in lines {
    let line = line?;
    let event = line.decode()?;
    if event_types::is_real_user_message(&event) {
      latest = event.get("content").and_then(serde_json::Value::as_str).map(str::to_owned);
    }
  }
  Ok(latest.unwrap_or_default())
}

/// The source of the page's first `section` element, its tags included. Nested sections stay inside it.
pub fn first_section(page: &str) -> anyhow::Result<&str> {
  first_element_source(page, "", "section", None)
}

/// The source of the first `tag` with `class`, optionally inside a matching ancestor, its tags included.
fn first_element_source<'a>(
  page: &'a str,
  ancestor_tag: &str,
  tag: &str,
  class: Option<&str>,
) -> anyhow::Result<&'a str> {
  struct Match {
    start: usize,
    depth: usize,
  }

  let mut stack: Vec<String> = Vec::new();
  let mut matched: Option<Match> = None;
  let mut result: Option<(usize, usize)> = None;
  let mut found = false;
  parse_with(page, true, |event| {
    if result.is_some() {
      return;
    }
    match event.kind {
      EventKind::StartTag | EventKind::StartEndTag => {
        let arguments = event.args.as_array().expect("a start-tag event has arguments");
        let event_tag = arguments[0].as_str().expect("a start-tag event has a tag");
        if let Some(active) = matched.as_mut() {
          if event_tag == tag {
            active.depth += 1;
          }
        } else {
          let has_class = class.is_none_or(|class| {
            arguments[1].as_array().expect("a start-tag event has attributes").iter().any(|attribute| {
              let pair = attribute.as_array().expect("an attribute has a pair");
              pair[0].as_str() == Some("class")
                && pair[1].as_str().is_some_and(|classes| classes.split_ascii_whitespace().any(|value| value == class))
            })
          });
          let in_ancestor = stack.iter().any(|open_tag| open_tag == ancestor_tag);
          if event_tag == tag && has_class && (ancestor_tag.is_empty() || in_ancestor) {
            found = true;
            let start = event.byte_offset;
            if event.kind == EventKind::StartEndTag {
              let end = event.starttag_text.as_deref().map(|text| start + text.len());
              result = end.map(|end| (start, end));
            } else {
              matched = Some(Match { start, depth: 1 });
            }
          }
        }
        if event.kind == EventKind::StartTag && !VOID_TAGS.contains(&event_tag) {
          stack.push(event_tag.to_owned());
        }
      }
      EventKind::EndTag => {
        let event_tag = event.args[0].as_str().expect("an end-tag event has a tag");
        if let Some(active) = matched.as_mut()
          && event_tag == tag
        {
          active.depth -= 1;
          if active.depth == 0 {
            let start = active.start;
            let end = page[event.byte_offset..].find('>').map(|offset| event.byte_offset + offset + 1);
            result = end.map(|end| (start, end));
            matched = None;
          }
        }
        if let Some(position) = stack.iter().rposition(|open_tag| open_tag == event_tag) {
          stack.truncate(position);
        }
      }
      EventKind::Data
      | EventKind::EntityReference
      | EventKind::CharacterReference
      | EventKind::Comment
      | EventKind::Declaration
      | EventKind::ProcessingInstruction
      | EventKind::UnknownDeclaration => {}
    }
  })
  .map_err(|error| anyhow::anyhow!("{}: {}", error.exception, error.message))?;

  if let Some((start, end)) = result {
    return Ok(&page[start..end]);
  }
  if found {
    anyhow::bail!("the first <{tag}> element is never closed")
  }
  anyhow::bail!("the page has no matching <{tag}> element to check")
}

/// The probe input for one opening block and the user's words, then the questions, joined by blank lines.
pub fn probe_input(opening: &str, user_words: &str, questions: &str) -> anyhow::Result<String> {
  Ok(format!("{VISIBLE_TEXT_HEADER}\n{}\n\nUSER WORDS\n{user_words}\n\n{questions}", cold_read::visible_text(opening)?))
}

/// The unexplained terms of one opening block: the opening probe runs on it, and its answer is parsed. A probe that no
/// light backend answers fails the check, with each failed attempt in the message.
pub fn check_opening(host: &CliHost, opening: &str, user_words: &str) -> anyhow::Result<Vec<String>> {
  let (system_prompt, questions) =
    cold_read::row(OPENING).expect("the opening row is registered").prompt_pair(&host.repo_root)?;
  let prompt = probe_input(opening, user_words, &questions)?;
  let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
  let probe = runtime.block_on(cold_read::run_probe(host, &prompt, &system_prompt))?;
  let Some(answer) = probe.answer else {
    let attempts: Vec<String> =
      probe.attempts.iter().map(|(backend, error)| format!("attempt {backend} failed: {error}")).collect();
    anyhow::bail!("no light backend answered the opening check\n{}", attempts.join("\n"));
  };
  terms_of_answer(&answer)
}

/// The unexplained terms of a probe answer, in the order the answer gives them. An answer that lists none returns none.
pub fn terms_of_answer(answer: &str) -> anyhow::Result<Vec<String>> {
  cold_read_answer::parse_term_list(answer)
}

/// The refusal lines for one page: one `FAIL opening` line per unexplained term, naming the page. Empty when no term is
/// unexplained, which lets the page through.
pub fn refusal_lines(page_label: &str, terms: &[String]) -> Vec<String> {
  terms
    .iter()
    .map(|term| format!("FAIL opening ({page_label}): {term} is not explained where the page first uses it"))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  const PLAN_OPENING: &str =
    "现行长期变更单只覆盖 A–D；可成交评测需要同批快照，所以在 D 读回后增加 E，并请用户批准完整修订单。";
  const TERMS: [&str; 3] = ["长期变更单", "同批快照", "可成交评测"];

  fn plan_page(opening: &str) -> String {
    format!(
      r#"<html><body><h1>计划</h1><section class="plan-section"><h2><span class="n">1</span> Problem / Goal</h2>
<p>{opening}</p></section><section class="plan-section"><h2><span class="n">2</span> 方案</h2>
<p>后文解释：同批快照是两张状态表。</p></section></body></html>"#
    )
  }

  #[test]
  fn first_section_takes_the_first_section_with_its_nested_content() {
    let page = "<section><h2>1</h2><div><section>inner</section></div></section><section><h2>2</h2></section>";
    assert_eq!(first_section(page).unwrap(), "<section><h2>1</h2><div><section>inner</section></div></section>");
  }

  #[test]
  fn first_section_refuses_a_page_without_a_section_and_an_unclosed_one() {
    assert!(first_section("<p>no section here</p>").is_err());
    assert!(first_section("<section><h2>1</h2><p>never closed</p>").is_err());
  }

  #[test]
  fn first_section_ignores_section_text_in_comments_and_scripts() {
    let page = "<!-- <section>comment</section> --><script>const x = '<section>script</section>';</script>\
<section><h2>1</h2><p>opening</p></section><section>later</section>";
    assert_eq!(first_section(page).unwrap(), "<section><h2>1</h2><p>opening</p></section>");
  }

  #[test]
  fn sitrep_and_debug_pages_check_the_header_conclusion() {
    let page = "<html><header><h1>Title</h1><p class=\"sub\">The conclusion.</p></header>\
<main><section><h2>1</h2><p>More detail.</p></section></main></html>";
    for file_name in ["sitrep_topic_v1.html", "debug_topic_v1.html"] {
      assert_eq!(page_opening(page, file_name).unwrap(), "<p class=\"sub\">The conclusion.</p>");
    }
    assert_eq!(page_opening(page, "plan_01.html").unwrap(), "<section><h2>1</h2><p>More detail.</p></section>");
  }

  #[test]
  fn latest_user_words_uses_the_most_recent_user_message() {
    let session_dir = tempfile::tempdir().unwrap();
    let path = layout::chat_events_path(session_dir.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let events = [
      serde_json::json!({"type": "user", "content": "first user wording"}),
      serde_json::json!({"type": "assistant", "content": "agent reply"}),
      serde_json::json!({"type": "user", "content": "latest user wording"}),
    ];
    let lines = events.iter().map(serde_json::Value::to_string).collect::<Vec<_>>().join("\n");
    std::fs::write(&path, lines).unwrap();

    assert_eq!(latest_user_words(session_dir.path()).unwrap(), "latest user wording");
  }

  #[test]
  fn latest_user_words_is_empty_when_the_session_has_no_log() {
    let session_dir = tempfile::tempdir().unwrap();
    assert!(latest_user_words(session_dir.path()).unwrap().is_empty());
  }

  #[test]
  fn the_probe_reads_only_the_first_section_so_a_later_explanation_does_not_count() {
    let page = plan_page(PLAN_OPENING);
    let input = probe_input(first_section(&page).unwrap(), "user terms", "questions").unwrap();
    assert!(input.contains(PLAN_OPENING), "{input}");
    assert!(!input.contains("后文解释"), "{input}");
    assert!(input.ends_with("\n\nquestions"), "{input}");
    assert!(input.contains("USER WORDS\nuser terms"), "{input}");
  }

  #[test]
  fn an_unexplained_opening_names_each_term_in_the_refusal() {
    let answer = "长期变更单\n同批快照\n可成交评测";
    let terms = terms_of_answer(answer).unwrap();
    assert_eq!(terms, TERMS);
    let lines = refusal_lines("plan_01.html", &terms);
    assert_eq!(lines.len(), TERMS.len());
    for term in TERMS {
      assert!(lines.iter().any(|line| line.contains(term)), "{term} missing from {lines:?}");
    }
  }

  #[test]
  fn recorded_answers_that_name_the_same_terms_give_the_same_findings() {
    // Two runs judged one opening: one quoted its terms and repeated one, the other listed them bare in another order.
    let quoted = terms_of_answer("\"长期变更单\"\n同批快照\n可成交评测\n长期变更单").unwrap();
    let bare = terms_of_answer("可成交评测\n长期变更单\n「同批快照」").unwrap();
    assert_eq!(quoted, TERMS);
    assert_eq!(quoted.iter().collect::<std::collections::BTreeSet<_>>(), bare.iter().collect());
  }

  #[test]
  fn an_opening_that_explains_every_term_passes() {
    assert!(terms_of_answer("none").unwrap().is_empty());
    assert!(refusal_lines("plan_01.html", &[]).is_empty());
  }

  #[test]
  fn a_none_line_beside_a_term_refuses_the_answer() {
    assert!(terms_of_answer("同批快照\nnone").is_err());
    assert!(terms_of_answer("   \n").is_err());
  }

  #[test]
  fn only_plan_file_names_are_exempt() {
    assert!(is_plan_page("plan_01.html"));
    assert!(!is_plan_page("waiting_page.html"));
    assert!(!is_plan_page("explain_page.html"));
  }
}
