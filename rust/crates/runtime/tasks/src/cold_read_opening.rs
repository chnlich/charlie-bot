//! The opening check: a cold read of the page's opening content that names each term it leaves a reader unable to
//! explain.
//!
//! The probe reads plan section 1, or a page genre's opening conclusion, and nothing else. A term explained only
//! further down therefore stays unexplained here. Code decides the quoted spans the user did not write, the listed
//! agent-work terms at their first use, glossed or not (a rule term takes plain words), and the session ids
//! (`cold_read_opening_terms`). The page's marked terms
//! (`cold_read_coined`) and the Latin phrases that remain are the candidates. The judge decides them by a majority of
//! `JUDGE_VOTES` independent calls on the same input, run in parallel (`cold_read_judge_vote`); a candidate list that
//! is empty makes no judge call. A proposal call is a best-effort extra: the terms it names that no mark holds are
//! reported, not decided. An off-form answer of any call is a reader fault that is read again for that call
//! (`cold_read_reread::read_until_readable`), then ends the check with an error. Two callers run the check and refuse
//! on a term before anything is stored: the first registration of a plan lineage (`charliebot plan present`), and the
//! web status set of each linked page that is not a plan page. A plan page's section 1 was checked at its lineage's
//! first registration.

use std::path::Path;
use std::time::{Duration, Instant};

use charliebot_agents::cli_host::CliHost;
use charliebot_html::{EventKind, VOID_TAGS, parse_with};
use tokio::runtime::Builder;

use crate::cold_read::{
  self, OPENING, OPENING_PROPOSE_QUESTIONS_SECTION, OPENING_PROPOSE_SYSTEM_SECTION, VISIBLE_TEXT_HEADER,
};
use crate::cold_read_advice::{AGENT_WORK_ADVICE, PLAIN_WORDS_ADVICE};
use crate::cold_read_answer;
use crate::cold_read_coined;
use crate::cold_read_judge_vote::{self, CandidateVote};
use crate::cold_read_opening_terms;
use crate::cold_read_probe;
use crate::cold_read_reread::{self, ReadBudget};
use crate::reader_vocabulary;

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

/// The proposal call's input: the opening's VISIBLE TEXT, the READER VOCABULARY block, then the questions.
pub fn propose_input(visible: &str, vocabulary_block: &str, questions: &str) -> String {
  format!("{VISIBLE_TEXT_HEADER}\n{visible}\n\n{vocabulary_block}\n\n{questions}")
}

/// The judge input that every vote receives: the VISIBLE TEXT, the READER VOCABULARY block, a CANDIDATES block with one
/// term per line, then the questions.
pub fn judge_input(visible: &str, vocabulary_block: &str, candidates: &[String], questions: &str) -> String {
  format!(
    "{VISIBLE_TEXT_HEADER}\n{visible}\n\n{vocabulary_block}\n\nCANDIDATES\n{}\n\n{questions}",
    candidates.join("\n")
  )
}

/// One model call of the check: its name, its seconds, the pool member that answered, and each member that failed before
/// that answer with its error. A call with no answer is an error of the check, so its trace is not kept.
pub struct CallTrace {
  pub name: &'static str,
  pub secs: f64,
  pub backend: Option<String>,
  pub attempts: Vec<(String, String)>,
}

/// What each step of one opening check produced. `failed` is the check's finding list.
pub struct OpeningTrace {
  /// The terms the proposal call named.
  pub proposed: Vec<String>,
  /// Every answer the proposal call read, in order: a reader fault is read again, so the last one is `proposal`'s.
  pub proposal_reads: Vec<String>,
  /// The terms code decided as findings, in order of first occurrence. The judge does not see them.
  pub findings: Vec<String>,
  /// The findings that are listed agent-work terms. The refusal asks for plain words in their place.
  pub agent_work: Vec<String>,
  /// The candidates that the judge votes received, in order. Empty when no candidate survived code's selection.
  pub candidates: Vec<String>,
  /// The judge input that every vote received: the prompt with the candidates. `None` when no judge call ran.
  pub judge_input: Option<String>,
  /// Each vote's reads in order, off-form reads included, one list per vote in vote order. Empty when no judge call
  /// ran.
  pub judge_reads: Vec<Vec<String>>,
  /// Each vote's accepted answer, in vote order. Empty when no judge call ran.
  pub judge_replies: Vec<String>,
  /// Each candidate's verdict in each vote and its majority, in candidate order. Empty when no judge call ran.
  pub judge_votes: Vec<CandidateVote>,
  /// The check's findings: code's findings and the candidates the judge's majority fails, in order of first occurrence.
  pub failed: Vec<String>,
  /// The proposal's terms that no mark holds. They are reported, and they decide nothing.
  pub reported: Vec<String>,
  /// The model calls that ran, in order, with their seconds and members.
  pub calls: Vec<CallTrace>,
}

/// The verdict of one opening block: the terms that refuse the page, the findings among them that are listed agent-work
/// terms, the failed terms that the page marks as coined labels, and the proposal's terms that no mark holds.
pub struct OpeningVerdict {
  pub failed: Vec<String>,
  pub agent_work: Vec<String>,
  pub coined: Vec<String>,
  pub reported: Vec<String>,
}

/// The verdict of one opening block; see `trace_opening`.
pub fn check_opening(host: &CliHost, opening: &str, session_dir: &Path) -> anyhow::Result<OpeningVerdict> {
  let trace = trace_opening(host, opening, session_dir)?;
  let marked = cold_read_coined::marked_terms(opening)?;
  let coined = trace.failed.iter().filter(|term| marked.contains(term)).cloned().collect();
  Ok(OpeningVerdict { failed: trace.failed, agent_work: trace.agent_work, coined, reported: trace.reported })
}

/// One opening check with each step's output. The page's `?session=` links and `session_dir` supply the user's words
/// that quoted spans may stand for. The calls and the log reads share one `ReadBudget` of `COLD_READ_TOTAL_TIMEOUT`,
/// and each attempt of a call runs inside it. A call that no light backend answers fails the check, with each failed
/// attempt in the message; an answer that is off-form is read again (`cold_read_reread::read_until_readable`), and the
/// last off-form read ends the check with a reader-fault error.
pub fn trace_opening(host: &CliHost, opening: &str, session_dir: &Path) -> anyhow::Result<OpeningTrace> {
  let budget = ReadBudget::new(cold_read::COLD_READ_TOTAL_TIMEOUT);
  let cold_read::VisibleText { text: visible, code_spans } = cold_read::visible_page(opening)?;
  let vocabulary =
    reader_vocabulary::load(&host.repo_root, host.cfg.ui.user_name.as_deref(), &host.cfg.ui.known_terms)?;
  let checkout = host.repo_root.clone();
  let (propose_system, propose_questions) =
    cold_read::load_prompt_pair(&checkout, OPENING_PROPOSE_SYSTEM_SECTION, OPENING_PROPOSE_QUESTIONS_SECTION)?;
  let (judge_system, judge_questions) =
    cold_read::row(OPENING).expect("the opening row is registered").prompt_pair(&checkout)?;
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let mut calls = Vec::new();

  let propose_prompt = propose_input(&visible, &vocabulary.opening_block, &propose_questions);
  let mut proposal_reads = Vec::new();
  let proposal = cold_read_reread::read_until_readable(
    budget.remaining(),
    |read_budget| {
      let (answer, call) = runtime.block_on(ask(host, "proposal", &propose_prompt, &propose_system, read_budget))?;
      calls.push(call);
      proposal_reads.push(answer.clone());
      Ok(answer)
    },
    |answer| cold_read_answer::parse_term_list(answer).err().map(|error| format!("{error:#}")),
    |tries, reason| anyhow::anyhow!("cold-read reader fault after {tries} reads: {reason}"),
  )?;
  let proposed = cold_read_answer::parse_term_list(&proposal)?;

  let mut session_dirs = vec![session_dir.to_path_buf()];
  session_dirs.extend(cold_read_opening_terms::linked_session_dirs(opening, &host.cfg.sessions_dir())?);
  let segments = cold_read_opening_terms::quoted_segments(&visible)?;
  let user_texts = cold_read_opening_terms::user_texts(&session_dirs, &segments, || {
    cold_read_probe::budget_left(&budget, &[]).map(|_| ())
  })?;
  let marked = cold_read_coined::marked_terms(opening)?;
  let fork_labels = cold_read_opening_terms::fork_labels(opening)?;
  let selection =
    cold_read_opening_terms::select(&visible, &code_spans, &vocabulary, &proposed, &marked, &user_texts, &fork_labels)?;
  let findings: Vec<String> = selection.findings.iter().map(|term| term.text.clone()).collect();
  let reported = selection.reported_texts();
  let candidates = selection.candidate_texts();
  if cold_read_judge_vote::vote_count(&candidates) == 0 {
    let failed = selection.failed(&[]);
    return Ok(OpeningTrace {
      proposed,
      proposal_reads,
      findings,
      agent_work: selection.agent_work,
      candidates,
      judge_input: None,
      judge_reads: Vec::new(),
      judge_replies: Vec::new(),
      judge_votes: Vec::new(),
      failed,
      reported,
      calls,
    });
  }

  let judge_prompt = judge_input(&visible, &vocabulary.opening_block, &candidates, &judge_questions);
  let votes = judge_votes(host, &judge_prompt, &judge_system, &candidates, budget.remaining())?;
  let mut judge_reads = Vec::new();
  let mut judge_replies = Vec::new();
  let mut failed_per_vote = Vec::new();
  for vote in votes {
    calls.extend(vote.calls);
    judge_reads.push(vote.reads);
    judge_replies.push(vote.answer);
    failed_per_vote.push(vote.failed);
  }
  let tally = cold_read_judge_vote::tally(&candidates, &failed_per_vote);
  let failed = selection.failed(&cold_read_judge_vote::majority_failed(&tally));
  Ok(OpeningTrace {
    proposed,
    proposal_reads,
    findings,
    agent_work: selection.agent_work,
    candidates,
    judge_input: Some(judge_prompt),
    judge_reads,
    judge_replies,
    judge_votes: tally,
    failed,
    reported,
    calls,
  })
}

/// One judge vote: its reads, its calls with their traces, its accepted answer and the candidates that answer fails.
struct JudgeVote {
  reads: Vec<String>,
  calls: Vec<CallTrace>,
  answer: String,
  failed: Vec<String>,
}

/// The judge votes of one check: `cold_read_judge_vote::vote_count` votes on the same prompt. Each vote runs on its own
/// thread with its own runtime, so the calls run in parallel, and every vote shares the `total` time left in the check's
/// budget. A vote whose call fails ends the check with that call's error, as a single call would.
fn judge_votes(
  host: &CliHost,
  prompt: &str,
  system_prompt: &str,
  candidates: &[String],
  total: Duration,
) -> anyhow::Result<Vec<JudgeVote>> {
  std::thread::scope(|scope| {
    let handles: Vec<_> = (0..cold_read_judge_vote::vote_count(candidates))
      .map(|_| scope.spawn(|| judge_vote(host, prompt, system_prompt, candidates, total)))
      .collect();
    handles.into_iter().map(|handle| handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
  })
}

/// One judge vote: its answer is read until it reads (`cold_read_reread::read_until_readable`), within `total`.
fn judge_vote(
  host: &CliHost,
  prompt: &str,
  system_prompt: &str,
  candidates: &[String],
  total: Duration,
) -> anyhow::Result<JudgeVote> {
  let runtime = Builder::new_current_thread().enable_all().build()?;
  let mut reads = Vec::new();
  let mut calls = Vec::new();
  let answer = cold_read_reread::read_until_readable(
    total,
    |read_budget| {
      let (answer, call) = runtime.block_on(ask(host, "judge", prompt, system_prompt, read_budget))?;
      calls.push(call);
      reads.push(answer.clone());
      Ok(answer)
    },
    |answer| cold_read_opening_terms::failed_terms(answer, candidates).err().map(|error| format!("{error:#}")),
    |tries, reason| anyhow::anyhow!("cold-read reader fault after {tries} reads: {reason}"),
  )?;
  let failed = cold_read_opening_terms::failed_terms(&answer, candidates)?;
  Ok(JudgeVote { reads, calls, answer, failed })
}

/// One call of the check: the answer of the first light backend that answers within the budget, with the call's
/// trace. A call that no backend answers is an error, which names each failed attempt.
async fn ask(
  host: &CliHost,
  name: &'static str,
  prompt: &str,
  system_prompt: &str,
  budget: &ReadBudget,
) -> anyhow::Result<(String, CallTrace)> {
  let started = Instant::now();
  let probe = cold_read::run_probe_within(host, prompt, system_prompt, budget).await?;
  let trace = CallTrace {
    name,
    secs: started.elapsed().as_secs_f64(),
    backend: probe.backend_id.clone(),
    attempts: probe.attempts.clone(),
  };
  let Some(answer) = probe.answer else {
    let attempts: Vec<String> =
      probe.attempts.iter().map(|(backend, error)| format!("attempt {backend} failed: {error}")).collect();
    anyhow::bail!("no light backend answered the opening check\n{}", attempts.join("\n"));
  };
  Ok((answer, trace))
}

/// The refusal lines for one page: one `FAIL opening` line per failed term, naming the page. A listed agent-work term
/// asks for plain words in its place, and a gloss does not pass it. A coined label asks for its bracket at its first
/// use. Any other term is an ordinary word the reader does not know, and asks for plain words or for its omission, never
/// for a bracket. Empty when no term fails, which lets the page through.
pub fn refusal_lines(page_label: &str, verdict: &OpeningVerdict) -> Vec<String> {
  verdict
    .failed
    .iter()
    .map(|term| {
      if verdict.agent_work.contains(term) {
        format!("FAIL opening ({page_label}): {term} is a rule term for agent work; {AGENT_WORK_ADVICE}")
      } else if verdict.coined.contains(term) {
        format!(
          "FAIL opening ({page_label}): {term} is a coined label not explained where the page first uses it; gloss it \
           in a bracket with its key point in plain words at its first occurrence"
        )
      } else {
        format!(
          "FAIL opening ({page_label}): {term} is not explained where the page first uses it; {PLAIN_WORDS_ADVICE}"
        )
      }
    })
    .collect()
}

/// The note lines for one page: one `NOTE opening` line per proposed term that no mark holds. A note decides nothing and
/// refuses nothing; it names a term that the page should mark at its first use.
pub fn report_lines(page_label: &str, reported: &[String]) -> Vec<String> {
  reported
    .iter()
    .map(|term| format!("NOTE opening ({page_label}): {term} is not marked where the page first uses it"))
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;
  use charliebot_core::repo_root::RepoRoot;

  fn repo_root_at(path: &Path) -> RepoRoot {
    RepoRoot::new(Some(path.as_os_str().to_os_string())).expect("repo root is valid")
  }

  const PLAN_OPENING: &str =
    "现行长期变更单只覆盖 A–D；可成交评测需要同批快照，所以在 D 读回后增加 E，并请用户批准完整修订单。";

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
  fn the_check_reads_only_the_first_section_so_a_later_explanation_does_not_count() {
    let page = plan_page(PLAN_OPENING);
    let input = propose_input(&cold_read::visible_text(first_section(&page).unwrap()).unwrap(), "BLOCK", "questions");
    assert!(input.contains(PLAN_OPENING), "{input}");
    assert!(!input.contains("后文解释"), "{input}");
    assert!(input.ends_with("\n\nquestions"), "{input}");
    assert!(input.contains("\n\nBLOCK\n\n"), "{input}");
  }

  #[test]
  fn the_judge_input_lists_each_candidate_on_its_own_line_before_the_questions() {
    let candidates = ["这条线".to_string(), "agent".to_string()];
    let input = judge_input("visible", "BLOCK", &candidates, "questions");
    assert!(input.ends_with("\n\nCANDIDATES\n这条线\nagent\n\nquestions"), "{input}");
  }

  #[test]
  fn an_unexplained_opening_names_each_term_in_the_refusal() {
    let terms = ["长期变更单".to_string(), "同批快照".to_string()];
    let verdict =
      OpeningVerdict { failed: terms.to_vec(), agent_work: Vec::new(), coined: Vec::new(), reported: Vec::new() };
    let lines = refusal_lines("plan_01.html", &verdict);
    assert_eq!(lines.len(), terms.len());
    for term in terms {
      assert!(lines.iter().any(|line| line.contains(&term)), "{term} missing from {lines:?}");
    }
    let passing =
      OpeningVerdict { failed: Vec::new(), agent_work: Vec::new(), coined: Vec::new(), reported: Vec::new() };
    assert!(refusal_lines("plan_01.html", &passing).is_empty());
  }

  /// The refusal lines that the code decides for `visible`, with the repo's real reader vocabulary and no judge call.
  fn code_refusal(visible: &str) -> Vec<String> {
    let repo = repo_root_at(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.."));
    let vocabulary = reader_vocabulary::load(&repo, None, &[]).unwrap();
    let selection = cold_read_opening_terms::select(visible, &[], &vocabulary, &[], &[], &[], &[]).unwrap();
    let verdict = OpeningVerdict {
      failed: selection.failed(&[]),
      agent_work: selection.agent_work.clone(),
      coined: Vec::new(),
      reported: Vec::new(),
    };
    refusal_lines("sitrep_01.html", &verdict)
  }

  #[test]
  #[ignore = "integration"]
  fn a_rule_term_is_refused_even_with_its_gloss_and_the_refusal_asks_for_plain_words() {
    let lines = code_refusal("线上读回（上线后用真实回合检查一次）通过");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("读回") && lines[1].contains("回合"), "{lines:?}");
    for line in &lines {
      assert!(line.contains("replace it with plain words"), "{line}");
      assert!(!line.contains("gloss"), "the refusal never offers a gloss: {line}");
    }
  }

  #[test]
  #[ignore = "integration"]
  fn the_same_point_in_plain_words_passes_the_check() {
    assert!(code_refusal("上线后用一次真实对话检查，通过").is_empty());
  }

  #[test]
  fn an_unlisted_ordinary_word_is_refused_and_the_refusal_asks_for_plain_words_not_a_gloss() {
    // A word that the reader does not know, and that the host list does not hold, is refused as before. The refusal asks
    // for plain words in its place and offers no bracket.
    let verdict =
      OpeningVerdict { failed: vec!["Harbor review".into()], agent_work: vec![], coined: vec![], reported: vec![] };
    let lines = refusal_lines("plan", &verdict);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("Harbor review") && lines[0].contains("replace it with plain words"), "{lines:?}");
    assert!(!lines[0].contains("gloss"), "{lines:?}");
  }

  #[test]
  fn an_agent_message_has_no_opening_so_its_rule_terms_are_never_checked() {
    // The check reads a page's opening: a plan's section 1 or a page genre's opening conclusion. A message between
    // agents is not a page, so it has no opening to check, whatever rule term it holds.
    assert!(page_opening("读回 是 agent 之间的话", "message.txt").is_err());
  }

  #[test]
  fn only_plan_file_names_are_exempt() {
    assert!(is_plan_page("plan_01.html"));
    assert!(!is_plan_page("waiting_page.html"));
    assert!(!is_plan_page("explain_page.html"));
  }

  #[test]
  fn charliebot_and_the_configured_user_name_pass_the_check_of_a_plan_section() {
    // `plan present` and `web status set` select with the same vocabulary, read from the Vocabulary section of the
    // repo's explaining.md and the configured `ui.user_name`. The concept listed there and the name pass; no proposal
    // is involved.
    let repo = repo_root_at(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.."));
    let vocabulary = reader_vocabulary::load(&repo, Some("Morgan"), &[]).unwrap();
    let page = plan_page("CharlieBot 的 manager 与 Morgan 的 worker 在这份计划里推进。");
    let visible = cold_read::visible_text(first_section(&page).unwrap()).unwrap();
    let selection = cold_read_opening_terms::select(&visible, &[], &vocabulary, &[], &[], &[], &[]).unwrap();
    assert!(selection.findings.is_empty(), "{:?}", selection.failed(&[]));
    // The heading's own words are the judge's to decide; the concept and the name are known, so no candidate holds them.
    for known in ["CharlieBot", "manager", "worker", "Morgan"] {
      assert!(!selection.candidate_texts().iter().any(|candidate| candidate == known), "{known}");
    }
  }

  #[test]
  fn a_host_known_term_is_no_candidate_and_the_same_phrase_is_one_when_the_list_is_unset() {
    // `ui.known_terms` joins the known terms, so the judge never sees a listed name. With the list unset, the same
    // phrases are candidates, and the judge decides them as before.
    let repo = repo_root_at(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.."));
    let page = plan_page("Harbor review 的结果与 Mira Vale 的回复在这份计划里。");
    let visible = cold_read::visible_text(first_section(&page).unwrap()).unwrap();
    let listed = reader_vocabulary::load(&repo, None, &["Harbor review".into(), "Mira Vale".into()]).unwrap();
    let selection = cold_read_opening_terms::select(&visible, &[], &listed, &[], &[], &[], &[]).unwrap();
    assert!(selection.findings.is_empty(), "{:?}", selection.failed(&[]));
    // The heading's own words ("Problem", "Goal") are the judge's to decide, as the test above says.
    for listed_name in ["Harbor review", "Mira Vale"] {
      assert!(!selection.candidate_texts().iter().any(|candidate| candidate == listed_name), "{listed_name}");
    }
    let unset = reader_vocabulary::load(&repo, None, &[]).unwrap();
    let selection = cold_read_opening_terms::select(&visible, &[], &unset, &[], &[], &[], &[]).unwrap();
    for name in ["Harbor review", "Mira Vale"] {
      assert!(selection.candidate_texts().iter().any(|candidate| candidate == name), "{name}");
    }
  }
}
