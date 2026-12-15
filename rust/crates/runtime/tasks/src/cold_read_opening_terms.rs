//! The term selection of the opening check. Code decides every term that needs no model. A quoted span that the user
//! did not write is a finding unless a gloss follows its first occurrence or a fork option line defines it, and so is a
//! listed agent-work term at its first occurrence outside quotes, glossed or not: a gloss explains a term the reader
//! does not know, and a rule term is replaced by plain words instead. A term the reader knows, a marked or proposed term
//! whose first occurrence a gloss follows, and the user's own quoted words are not. Every marked term without such a
//! gloss is a candidate, whatever its words, and so is each Latin phrase of the visible text that no rule above decides,
//! except the phrases that `cold_read_context` explains from their context. A Latin phrase is decided by its first
//! occurrence, as the other terms are. The judge votes decide the candidates by majority (`cold_read_opening`,
//! `cold_read_judge_vote`). A term the proposal call names and the page does not mark is only reported: the proposal is
//! a best-effort extra. Each step is a pure function of the visible text, the reader vocabulary, the fork option labels
//! and the words that the session logs hold.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_store::chat_events;
use serde_json::Value;
use uuid::Uuid;

use crate::cold_read_context;
use crate::cold_read_identifier::{DASHES, identifier_shaped};
use crate::cold_read_segment::{everyday_phrase, is_dictionary_word, is_han, whole_segment_hits};
use crate::reader_vocabulary::ReaderVocabulary;

/// The characters that open a gloss after a term: a parenthesis or a colon, ASCII or full-width.
const GLOSS_OPENERS: [char; 4] = ['(', '（', ':', '：'];
/// The quote marks that enclose a quoted span of the page, as (open, close) pairs.
const QUOTE_PAIRS: [(char, char); 2] = [('「', '」'), ('“', '”')];
/// The marks that split a quoted span into segments: the ellipsis and three ASCII periods.
const ELLIPSES: [&str; 2] = ["…", "..."];
/// The most Latin words that one phrase joins. A longer run of words is prose, and only its identifier-shaped words
/// stand.
const MAX_PHRASE_WORDS: usize = 3;
/// The name of the session that a `?session=` link points at.
const SESSION_LINK: &str = "?session=";
/// The characters that end a `?session=` value in page source.
const LINK_VALUE_END: [char; 4] = ['"', '\'', '&', '<'];

/// A quoted span of the visible text: its byte range, quote marks included, and its content.
struct Quote {
  start: usize,
  end: usize,
  content: String,
}

/// A term at one place in the visible text: its text and the byte offset of its first character.
#[derive(Clone)]
pub struct Term {
  pub text: String,
  pub start: usize,
}

/// The terms of one opening, split by who decides them. `findings` are decided by code and are final. `candidates` go
/// to the judge votes, in the order of their first occurrence. `reported` are the proposal's terms that no mark holds:
/// the check names them and decides nothing about them. `agent_work` names the findings that are listed agent-work
/// terms: the refusal asks for plain words in their place.
pub struct Selection {
  pub findings: Vec<Term>,
  pub agent_work: Vec<String>,
  pub candidates: Vec<Term>,
  pub reported: Vec<Term>,
}

impl Selection {
  /// The check's findings in order of first occurrence: the code's findings and the candidates the judge failed.
  pub fn failed(&self, judged_failed: &[String]) -> Vec<String> {
    let mut failed: Vec<&Term> = self.findings.iter().collect();
    failed.extend(self.candidates.iter().filter(|term| judged_failed.contains(&term.text)));
    failed.sort_by_key(|term| term.start);
    failed.into_iter().map(|term| term.text.clone()).collect()
  }

  /// The candidate texts that the judge votes receive, in order.
  pub fn candidate_texts(&self) -> Vec<String> {
    self.candidates.iter().map(|term| term.text.clone()).collect()
  }

  /// The reported texts, in order of first occurrence.
  pub fn reported_texts(&self) -> Vec<String> {
    self.reported.iter().map(|term| term.text.clone()).collect()
  }
}

/// One whole-word occurrence of a listed agent-work term outside the quoted spans of the visible text.
pub struct AgentWorkHit {
  pub term: String,
  pub text: String,
  pub start: usize,
}

/// The quoted spans of `visible`, in order. A quote mark with no closing mark is an error, because the reader would
/// otherwise judge its words as plain text.
fn quotes(visible: &str) -> anyhow::Result<Vec<Quote>> {
  let mut quotes = Vec::new();
  let mut position = 0;
  while let Some(offset) = visible[position..].find(|c: char| QUOTE_PAIRS.iter().any(|(open, _)| *open == c)) {
    let start = position + offset;
    let open = visible[start..].chars().next().expect("the match is a character");
    let close = QUOTE_PAIRS.iter().find(|(candidate, _)| *candidate == open).map(|(_, close)| *close).expect("a pair");
    let content_start = start + open.len_utf8();
    let Some(close_offset) = visible[content_start..].find(close) else {
      bail!("the opening has a quote mark {open} with no closing {close}");
    };
    let end = content_start + close_offset + close.len_utf8();
    quotes.push(Quote { start, end, content: visible[content_start..content_start + close_offset].to_string() });
    position = end;
  }
  Ok(quotes)
}

/// The non-empty segments of one quoted span: its text between the ellipses, trimmed.
fn segments(content: &str) -> Vec<&str> {
  let mut parts = vec![content];
  for ellipsis in ELLIPSES {
    parts = parts.into_iter().flat_map(|part| part.split(ellipsis)).collect();
  }
  parts.into_iter().map(str::trim).filter(|segment| !segment.is_empty()).collect()
}

/// The fork option labels of an opening: the names that its visible option lines define, read by the waiting genre's
/// fork grammar. `select` takes them as the labels that quotes may repeat.
pub fn fork_labels(opening: &str) -> anyhow::Result<Vec<String>> {
  charliebot_html::fork_options::option_labels(opening)
}

/// Every segment of every quoted span of `visible`: the texts that the session logs are searched for.
pub fn quoted_segments(visible: &str) -> anyhow::Result<Vec<String>> {
  let mut all = Vec::new();
  for quote in quotes(visible)? {
    all.extend(segments(&quote.content).into_iter().map(str::to_string));
  }
  Ok(all)
}

/// The words of the user's messages in the logs of `session_dirs` that hold one of `segments`, in log order. The logs
/// are read once for all segments. `before_line` runs before each log line, and its error stops the read.
pub fn user_texts(
  session_dirs: &[PathBuf],
  segments: &[String],
  before_line: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<Vec<String>> {
  if segments.is_empty() {
    return Ok(Vec::new());
  }
  let texts: Vec<&str> = segments.iter().map(String::as_str).collect();
  let events = chat_events::events_containing_text(session_dirs, &texts, before_line)?;
  Ok(
    events
      .iter()
      .filter(|event| event_types::is_real_user_message(*event))
      .filter_map(|event| event.get("content").and_then(Value::as_str).map(str::to_string))
      .collect(),
  )
}

/// Whether one quoted span is the user's own words: all of its segments stand in one user message.
fn quoted_by_user(segments: &[&str], user_texts: &[String]) -> bool {
  user_texts.iter().any(|text| segments.iter().all(|segment| text.contains(segment)))
}

/// Whether a quoted text is a fork option label, or the label with words after it, as an undo reply repeats it. The
/// labels are the names that the page's fork option lines define (`charliebot_html::fork_options`).
fn names_a_fork_label(text: &str, labels: &[String]) -> bool {
  labels
    .iter()
    .any(|label| text.strip_prefix(label.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')))
}

/// The visible text with every quoted span blanked to spaces of the same length. The search then sees only the words
/// outside quotes, and each offset still indexes the visible text.
fn masked_text(visible: &str, quotes: &[Quote]) -> String {
  let mut masked = visible.to_string();
  for quote in quotes {
    masked.replace_range(quote.start..quote.end, &" ".repeat(quote.end - quote.start));
  }
  masked
}

/// Whether a character can be part of a Latin term: a letter, a digit, a dash or an underscore.
fn is_term_char(c: char) -> bool {
  c.is_ascii_alphanumeric() || DASHES.contains(&c) || c == '_'
}

/// The byte offsets where `term` stands as a whole word in `text`. A Latin term matches ignoring ASCII case, and no
/// term character may touch it. A Chinese term matches as written, and only when its characters are whole segments of
/// `text` (`cold_read_segment`).
fn whole_word_hits(text: &str, term: &str) -> Vec<usize> {
  if !term.is_ascii() {
    return whole_segment_hits(text, term);
  }
  let mut hits = Vec::new();
  for (start, _) in text.char_indices() {
    let Some(slice) = text.get(start..start + term.len()) else { continue };
    if !slice.eq_ignore_ascii_case(term) {
      continue;
    }
    let end = start + term.len();
    let whole = text[..start].chars().next_back().is_none_or(|c| !is_term_char(c))
      && text[end..].chars().next().is_none_or(|c| !is_term_char(c));
    if whole {
      hits.push(start);
    }
  }
  hits
}

/// Whether a gloss follows the term that ends at `end`: a gloss opener after optional spaces, in the visible text.
fn glossed_at(visible: &str, end: usize) -> bool {
  visible[end..].trim_start_matches(' ').starts_with(GLOSS_OPENERS.as_slice())
}

/// The byte ranges of `text` where a known term stands as whole words: the term matches ignoring ASCII case, and no
/// term character touches either side of it.
fn known_spans(text: &str, known: &[String]) -> Vec<(usize, usize)> {
  let mut spans = Vec::new();
  for term in known.iter().filter(|term| !term.is_empty()) {
    for start in whole_word_hits(text, term) {
      spans.push((start, start + term.len()));
    }
  }
  spans
}

/// The Latin words of `text`: each run of letters, digits and dashes that holds a letter, where a
/// dot, a colon or an underscore between two letters or digits belongs to the word too, as in
/// `23:02:15.289Z` and `im:message.group_msg`. A run's edge dashes are not part of the word.
fn latin_words(text: &str) -> Vec<(usize, usize)> {
  let chars: Vec<(usize, char)> = text.char_indices().collect();
  let in_word = |index: usize| -> bool {
    let c = chars[index].1;
    if c.is_ascii_alphanumeric() || DASHES.contains(&c) {
      return true;
    }
    let alphanumeric = |position: Option<usize>| {
      position.and_then(|position| chars.get(position)).is_some_and(|(_, next)| next.is_ascii_alphanumeric())
    };
    (c == '.' || c == ':' || c == '_')
      && alphanumeric(index.checked_sub(1))
      && alphanumeric(Some(index + 1))
  };
  let mut words = Vec::new();
  let mut index = 0;
  while index < chars.len() {
    if !in_word(index) {
      index += 1;
      continue;
    }
    let run_start = index;
    while index < chars.len() && in_word(index) {
      index += 1;
    }
    let start = chars[run_start].0;
    let end = chars.get(index).map_or(text.len(), |(offset, _)| *offset);
    let run = &text[start..end];
    let word = run.trim_matches(DASHES.as_slice());
    if !word.chars().any(|c| c.is_ascii_alphabetic()) {
      continue;
    }
    let word_start = start + (run.len() - run.trim_start_matches(DASHES.as_slice()).len());
    words.push((word_start, word_start + word.len()));
  }
  words
}

/// The fewest characters of a short session id or a commit hash, such as the eight of a session id on a page.
const ID_MIN_LEN: usize = 8;

/// Whether a Latin word is a session id or a commit hash: a UUID, or at least `ID_MIN_LEN` hexadecimal characters with
/// a digit and a letter. Code decides these; the judge never sees one.
fn is_id_shaped(word: &str) -> bool {
  let groups: Vec<&str> = word.split('-').collect();
  let uuid = groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
    && groups.iter().all(|group| group.chars().all(|c| c.is_ascii_hexdigit()));
  let short = word.len() >= ID_MIN_LEN
    && word.chars().all(|c| c.is_ascii_hexdigit())
    && word.chars().any(|c| c.is_ascii_digit())
    && word.chars().any(|c| c.is_ascii_alphabetic());
  uuid || short
}

/// The byte ranges of the session ids and commit hashes in `text`, in order.
fn id_spans(text: &str) -> Vec<(usize, usize)> {
  latin_words(text).into_iter().filter(|&(start, end)| is_id_shaped(&text[start..end])).collect()
}

/// Whether a Latin word is one letter. Such a word is never a candidate: a single letter names no term.
fn is_single_latin_letter(word: &str) -> bool {
  word.len() == 1 && word.as_bytes()[0].is_ascii_alphabetic()
}

/// The Latin phrases of `text`. Words that each stand one space after the last join into one phrase of at most
/// `MAX_PHRASE_WORDS` words, so `improve loop` is one phrase. A longer run is prose, and only its identifier-shaped
/// words stand alone. The words inside `removed`, the spans of known terms and agent-work terms, are removed before the
/// joining, and so is a single Latin letter.
fn latin_phrases(text: &str, removed: &[(usize, usize)]) -> Vec<(usize, usize)> {
  let words: Vec<(usize, usize)> = latin_words(text)
    .into_iter()
    .filter(|&(start, end)| !removed.iter().any(|&(span_start, span_end)| span_start <= start && end <= span_end))
    .filter(|&(start, end)| !is_single_latin_letter(&text[start..end]))
    .collect();
  let mut runs: Vec<Vec<(usize, usize)>> = Vec::new();
  for word in words {
    let joins = runs
      .last()
      .and_then(|run| run.last())
      .is_some_and(|last| last.1 + 1 == word.0 && text.as_bytes()[last.1] == b' ');
    if joins {
      runs.last_mut().expect("a run to join").push(word);
    } else {
      runs.push(vec![word]);
    }
  }
  let mut phrases = Vec::new();
  for run in runs {
    if run.len() <= MAX_PHRASE_WORDS {
      phrases.push((run[0].0, run[run.len() - 1].1));
    } else {
      phrases.extend(run.into_iter().filter(|&(start, end)| identifier_shaped(&text[start..end])));
    }
  }
  phrases
}

/// Every whole-word occurrence of a listed agent-work term in `masked`, in order. `visible` gives each hit's words.
fn agent_work_occurrences(visible: &str, masked: &str, vocabulary: &ReaderVocabulary) -> Vec<AgentWorkHit> {
  let mut hits = Vec::new();
  for term in &vocabulary.agent_work_terms {
    for start in whole_word_hits(masked, term) {
      let end = start + term.len();
      hits.push(AgentWorkHit { term: term.clone(), text: visible[start..end].to_string(), start });
    }
  }
  hits.sort_by_key(|hit| hit.start);
  hits
}

/// Every whole-word occurrence of a listed agent-work term outside the quoted spans of `visible`, in order.
pub fn agent_work_hits(visible: &str, vocabulary: &ReaderVocabulary) -> anyhow::Result<Vec<AgentWorkHit>> {
  let masked = masked_text(visible, &quotes(visible)?);
  Ok(agent_work_occurrences(visible, &masked, vocabulary))
}

/// Keeps the first term of each text, in order of first occurrence.
fn first_per_text(mut terms: Vec<Term>) -> Vec<Term> {
  terms.sort_by_key(|term| term.start);
  let mut seen = HashSet::new();
  terms.retain(|term| seen.insert(term.text.clone()));
  terms
}

/// Whether a proposal's term is everyday words, which the proposal call names in bulk: an everyday phrase, or a Chinese
/// word of the pinned dictionary. A marked term never takes these filters.
fn everyday_proposal(term: &str) -> bool {
  everyday_phrase(term) || (term.chars().all(is_han) && is_dictionary_word(term))
}

/// Selects the terms of one opening. `marked` holds the page's marked terms (`cold_read_coined`), `proposed` the
/// proposal call's terms, and `user_texts` the user's messages that the quoted spans may stand for. The result holds the
/// findings that code decides, the candidates for the judge, and the proposal's terms that no mark holds.
pub fn select(
  visible: &str,
  vocabulary: &ReaderVocabulary,
  proposed: &[String],
  marked: &[String],
  user_texts: &[String],
  fork_labels: &[String],
) -> anyhow::Result<Selection> {
  let quotes = quotes(visible)?;
  let masked = masked_text(visible, &quotes);

  // A quote is decided by its first occurrence: the user's own words, a gloss after the first occurrence, or a fork
  // option label that its own option line defines, explain it, and so does the same text anywhere else on the opening.
  // A quote with none of these is a finding.
  let mut exempt: HashSet<String> = HashSet::new();
  let mut findings = Vec::new();
  let mut decided_quotes: HashSet<String> = HashSet::new();
  for quote in &quotes {
    let parts = segments(&quote.content);
    if parts.is_empty() {
      continue;
    }
    let text = quote.content.trim().to_string();
    if !decided_quotes.insert(text.clone()) {
      continue;
    }
    if quoted_by_user(&parts, user_texts) || glossed_at(visible, quote.end) || names_a_fork_label(&text, fork_labels) {
      exempt.insert(text);
    } else {
      findings.push(Term { text, start: quote.start });
    }
  }

  // A listed agent-work term is a finding at its first occurrence outside quotes, glossed or not: the refusal asks for
  // plain words in its place, so no gloss makes it pass.
  let mut seen_terms = HashSet::new();
  let mut agent_work_refused = Vec::new();
  for hit in agent_work_occurrences(visible, &masked, vocabulary) {
    if seen_terms.insert(hit.term.clone()) && !exempt.contains(&hit.text) {
      agent_work_refused.push(hit.text.clone());
      findings.push(Term { text: hit.text, start: hit.start });
    }
  }

  // A session id or a commit hash is a finding unless its first occurrence outside quotes has a gloss. An id is never a
  // candidate, so it never reaches the judge.
  let ids = id_spans(&masked);
  let mut seen_ids = HashSet::new();
  for &(start, end) in &ids {
    let text = visible[start..end].to_string();
    if seen_ids.insert(text.clone()) && !glossed_at(visible, end) && !exempt.contains(&text) {
      findings.push(Term { text, start });
    }
  }

  let mut removed = known_spans(&masked, &vocabulary.known_terms);
  removed.extend(ids);
  for term in &vocabulary.agent_work_terms {
    removed.extend(whole_word_hits(&masked, term).into_iter().map(|start| (start, start + term.len())));
  }
  // A known term never forms a Latin candidate, since `removed` holds its spans. A proposed Latin term that a gloss
  // follows, or that a listed agent-work term decides, is no candidate.
  // A Latin term is decided by its first occurrence outside quotes, as a marked term and an agent-work term are: a
  // later unglossed use of a term whose first use has a gloss is no candidate.
  let latin: Vec<Term> = latin_phrases(&masked, &removed)
    .into_iter()
    .map(|(start, end)| Term { text: masked[start..end].to_string(), start })
    .collect();
  let mut candidates = first_per_text(latin);
  candidates.retain(|term| {
    let agent_work = vocabulary.agent_work_terms.iter().any(|listed| listed.eq_ignore_ascii_case(&term.text));
    !agent_work && !exempt.contains(&term.text) && !glossed_at(visible, term.start + term.text.len())
  });
  // A candidate text is decided by its first candidate occurrence, so every occurrence of one text gets one decision.
  let mut first_starts: HashMap<String, usize> = HashMap::new();
  for term in &candidates {
    first_starts.entry(term.text.clone()).and_modify(|start| *start = (*start).min(term.start)).or_insert(term.start);
  }
  candidates.retain(|term| !cold_read_context::explained(visible, &term.text, first_starts[&term.text]));
  // A marked term is decided by its first occurrence outside quotes, as a listed agent-work term is: a gloss after it
  // explains it, and a marked term without one reaches the judge, whatever its words. A marked known term is decided
  // from the vocabulary block. The everyday-phrase and dictionary filters stand for the proposal's terms only. A marked
  // number or identifier that the text explains from its context is no candidate, as on the other paths: the marking
  // does not make it a coined term. An id is code's finding, so it is never a candidate, and the user's own quoted
  // words stay exempt.
  for term in marked {
    let Some(&start) = whole_word_hits(&masked, term).first() else { continue };
    if !glossed_at(visible, start + term.len()) && !cold_read_context::explained(visible, term, start) {
      candidates.push(Term { text: term.clone(), start });
    }
  }
  candidates.retain(|term| id_spans(&term.text).is_empty() && !exempt.contains(&term.text));

  // The proposal's terms that no mark holds are reported, and the check decides nothing about them.
  // A term that the vocabulary, an id, an everyday phrase or the user's own quote covers is no
  // coined term, so it is not reported. Neither is one that a gloss follows at its first use. The
  // user's quoted words are exempt here as they are for the candidates.
  let mut reported = Vec::new();
  for term in proposed {
    let Some(&start) = whole_word_hits(&masked, term).first() else { continue };
    let known = vocabulary.known_terms.iter().any(|known| known.eq_ignore_ascii_case(term));
    let agent_work = vocabulary.agent_work_terms.iter().any(|listed| listed.eq_ignore_ascii_case(term));
    let glossed = glossed_at(visible, start + term.len());
    let covered = known || agent_work || glossed || marked.contains(term) || exempt.contains(term);
    if !covered && id_spans(term).is_empty() && !everyday_proposal(term) {
      reported.push(Term { text: term.clone(), start });
    }
  }

  let findings = first_per_text(findings);
  let finding_texts: HashSet<&str> = findings.iter().map(|term| term.text.as_str()).collect();
  candidates.retain(|term| !finding_texts.contains(term.text.as_str()));
  Ok(Selection {
    findings,
    agent_work: agent_work_refused,
    candidates: first_per_text(candidates),
    reported: first_per_text(reported),
  })
}

/// The session directories of the `?session=` links in one opening's source, each after `sessions_dir`. A link value
/// must be a session id, and its session must hold a chat log. The directories are sorted and unique.
pub fn linked_session_dirs(opening: &str, sessions_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
  let mut dirs = Vec::new();
  for (index, _) in opening.match_indices(SESSION_LINK) {
    let value: String = opening[index + SESSION_LINK.len()..]
      .chars()
      .take_while(|c| !c.is_whitespace() && !LINK_VALUE_END.contains(c) && *c != '#')
      .collect();
    Uuid::parse_str(&value).with_context(|| format!("the opening links {SESSION_LINK}{value}, not a session id"))?;
    let dir = sessions_dir.join(&value);
    if chat_events::session_log_paths(&dir)?.is_empty() {
      bail!("the opening links session {value}, which has no chat log");
    }
    dirs.push(dir);
  }
  dirs.sort();
  dirs.dedup();
  Ok(dirs)
}

/// The terms the judge fails, in candidate order. The answer holds one line per candidate, `<candidate> | PASS` or
/// `<candidate> | FAIL`, in the candidates' order. Any other answer is an error that names the line: the caller reads the
/// judge again (`cold_read_reread::read_until_readable`), and it is never a finding and never a pass.
pub fn failed_terms(answer: &str, candidates: &[String]) -> anyhow::Result<Vec<String>> {
  let lines: Vec<&str> = answer.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
  if lines.len() != candidates.len() {
    bail!("the judge answered {} lines for {} candidates: {answer:?}", lines.len(), candidates.len());
  }
  let mut failed = Vec::new();
  for (line, candidate) in lines.iter().zip(candidates) {
    match line.rsplit_once(" | ") {
      Some((term, verdict)) if term == candidate => match verdict {
        "PASS" => {}
        "FAIL" => failed.push(candidate.clone()),
        _ => bail!("the judge verdict for {candidate} is not PASS or FAIL: {line:?}"),
      },
      _ => bail!("the judge line is outside its form, or not the candidate {candidate}: {line:?}"),
    }
  }
  Ok(failed)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn vocabulary() -> ReaderVocabulary {
    ReaderVocabulary {
      agent_work_terms: vec!["line".into(), "这条线".into(), "放行".into(), "主线".into(), "Waiting on you".into()],
      known_terms: vec!["CharlieBot".into(), "take off".into(), "Chao".into()],
      block: String::new(),
      opening_block: String::new(),
    }
  }

  /// The findings and the candidates of `visible`, as texts. `marked` holds the page's marked terms.
  fn decided(visible: &str, marked: &[&str], user_texts: &[&str]) -> (Vec<String>, Vec<String>) {
    let marked: Vec<String> = marked.iter().map(|term| term.to_string()).collect();
    let user_texts: Vec<String> = user_texts.iter().map(|text| text.to_string()).collect();
    let selection = select(visible, &vocabulary(), &[], &marked, &user_texts, &[]).unwrap();
    let findings = selection.findings.iter().map(|term| term.text.clone()).collect();
    (findings, selection.candidate_texts())
  }

  fn latin(text: &str) -> Vec<&str> {
    latin_phrases(text, &[]).into_iter().map(|(start, end)| &text[start..end]).collect()
  }

  // Tests marked #[ignore = "integration"] call `Jieba::new()` on Chinese text (~0.20 s per nextest process, over
  // the 0.1 s unit gate), so Integration runs them.

  #[test]
  #[ignore = "integration"]
  fn an_unexplained_agent_work_term_is_a_finding_and_a_known_term_is_nothing() {
    let (findings, candidates) = decided("CharlieBot 的 manager 写了这条线，Chao 放行。line 也是", &[], &[]);
    assert_eq!(findings, ["这条线", "放行", "line"]);
    assert_eq!(candidates, ["manager"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_gloss_does_not_explain_an_agent_work_term_because_text_for_the_user_takes_plain_words() {
    assert_eq!(decided("这条线（指线程）后再说", &[], &[]).0, ["这条线"]);
    assert_eq!(decided("这条线：指线程", &[], &[]).0, ["这条线"]);
    assert_eq!(decided("Waiting on you  (the user's turn)", &[], &[]).0, ["Waiting on you"]);
  }

  #[test]
  #[ignore = "integration"]
  fn only_the_first_occurrence_decides_an_agent_work_term() {
    let (findings, _) = decided("这条线指线程。之后这条线（再次）出现", &[], &[]);
    assert_eq!(findings, ["这条线"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_chinese_agent_work_term_inside_a_longer_word_is_not_a_hit() {
    // 主线 is a listed term; 主线程 is a longer word that contains it.
    assert!(decided("主线程在跑", &[], &[]).0.is_empty());
    assert_eq!(decided("这条线的主线", &[], &[]).0, ["这条线", "主线"]);
    // A particle after the term keeps it whole, as in 这条线的.
    assert_eq!(decided("放行了", &[], &[]).0, ["放行"]);
  }

  #[test]
  fn a_latin_agent_work_term_matches_only_as_a_whole_word() {
    assert!(decided("timeline 在跑", &[], &[]).0.is_empty());
    assert!(decided("lines 在跑", &[], &[]).0.is_empty());
    assert_eq!(decided("the line runs", &[], &[]).0, ["line"]);
    assert_eq!(decided("waiting on you 是状态", &[], &[]).0, ["waiting on you"]);
  }

  #[test]
  fn a_quote_the_user_wrote_is_exempt_and_its_text_elsewhere_too() {
    let visible = "「所有agent都应该follow my intention」是用户的话，「读意图」不是，然后 读意图 出现";
    let user = ["我说：所有agent都应该follow my intention rather than what I expressed"];
    let (findings, candidates) = decided(visible, &[], &user);
    assert_eq!(findings, ["读意图"]);
    assert!(candidates.is_empty(), "{candidates:?}");
    let (findings, _) = decided("「re-login needed」是用户的话；另一处 re-login needed", &[], &["re-login needed"]);
    assert!(findings.is_empty(), "{findings:?}");
  }

  #[test]
  fn an_unfound_quote_is_explained_when_a_gloss_follows_its_first_occurrence() {
    let (findings, candidates) = decided("「这台主机上有没有人用」（指主机）", &[], &[]);
    assert!(findings.is_empty(), "{findings:?}");
    assert!(candidates.is_empty(), "{candidates:?}");
    // A later repeat of the quote does not change its first occurrence, which holds no gloss here.
    let (findings, _) = decided("「这台主机上有没有人用」，之后「这台主机上有没有人用」（指主机）", &[], &[]);
    assert_eq!(findings, ["这台主机上有没有人用"]);
    assert_eq!(decided("「这台主机上有没有人用」", &[], &[]).0, ["这台主机上有没有人用"]);
  }

  #[test]
  fn an_unfound_quote_with_a_label_its_own_option_line_defines_is_explained() {
    // The waiting genre's fork option line names its label with text after it and no gloss. The undo text repeats
    // the label with a unit word, and that repeat is explained by the same definition.
    let labels = ["管理会话也用 200K".to_string()];
    let visible = "「管理会话也用 200K」这 12 个会话改回普通分组；撤销：回复“管理会话也用 200K token”，我再切回";
    let selection = select(visible, &vocabulary(), &[], &[], &[], &labels).unwrap();
    assert!(selection.findings.is_empty(), "{:?}", selection.failed(&[]));
    // A label that no option line defines stays a finding, and so does a quote that holds no label.
    let selection = select(visible, &vocabulary(), &[], &[], &[], &[]).unwrap();
    assert_eq!(selection.failed(&[]), ["管理会话也用 200K", "管理会话也用 200K token"]);
    let other = ["管理会话保持不限上限".to_string()];
    let selection = select(visible, &vocabulary(), &[], &[], &[], &other).unwrap();
    assert_eq!(selection.failed(&[]), ["管理会话也用 200K", "管理会话也用 200K token"]);
  }

  #[test]
  fn a_number_in_a_unit_the_text_defined_is_explained_when_its_sentence_gives_its_role() {
    // Every set24 form: a number and its unit word, a bare number, a range and a sum; each sentence gives its role.
    let visible = "200K token 的上下文上限（一次对话最多装 200K token）。余量只有约 8–18K token，一份稍大的材料就会越线。\
      压缩后第 1 次调用约 61K token，每次涨 44–49K token，一次涨约 59K token：第 3 次约 149–159K token，\
      又一次约 179K token，之前模拟过上限约 161K token，压缩后第 1 次调用约 61K，推算第 3 次约 61 + 2×(44–49) = 149–159K token";
    let (_, candidates) = decided(visible, &[], &[]);
    assert_eq!(candidates, ["200K token"]);
  }

  #[test]
  fn a_marked_number_or_identifier_that_the_text_explains_is_no_candidate() {
    // The page marks each number in bold or code at its first use. The marking does not make the number a coined term.
    let visible = "200K 的上下文上限（一次对话最多装 200K token）。压缩后第 1 次调用约 61K token，第 3 次约 149–159K token，\
      又一次约 179K token。12-14 失败的、名为 improve-decoupling 的那一轮的实测";
    let marked = ["200K token", "61K token", "149–159K token", "179K token", "improve-decoupling"];
    let (findings, candidates) = decided(visible, &marked, &[]);
    assert!(findings.is_empty(), "{findings:?}");
    // The first 200K defines nothing before it, so it stays a candidate; every marked term after it is explained.
    assert_eq!(candidates, ["200K"]);
  }

  #[test]
  fn a_number_in_a_unit_the_text_did_not_define_or_with_no_role_stays_a_candidate() {
    // M is defined nowhere in the text, and 6K's sentence is empty: only the 200K definition stands.
    let (_, candidates) = decided("200K token 的上限；之前模拟过约 40M token", &[], &[]);
    assert!(candidates.contains(&"40M token".to_string()), "{candidates:?}");
    let (_, candidates) = decided("200K token 的上限。6K", &[], &[]);
    assert!(candidates.contains(&"6K".to_string()), "{candidates:?}");
  }

  #[test]
  fn a_number_in_a_formula_takes_the_role_its_sentence_gives_before_the_formula() {
    // The 179K sits after a formula `61 + 2×59 =`, which adds no Han characters: the wording before its colon gives
    // its role. The page run showed this miss: the first visible 149–159K sat in a formula sentence and stayed a
    // candidate.
    let visible = "200K token 的上限。压缩后第 1 次调用约 61K token。推算，偏大的一轮：61 + 2×59 = 179K token";
    let (_, candidates) = decided(visible, &[], &[]);
    assert_eq!(candidates, ["200K token"]);
  }

  #[test]
  fn an_identifier_in_parentheses_after_the_noun_it_names_is_explained() {
    let (_, candidates) = decided("12-14 失败那一轮（improve-decoupling）的实测", &[], &[]);
    assert!(candidates.is_empty(), "{candidates:?}");
  }

  #[test]
  fn an_identifier_that_a_naming_phrase_introduces_before_its_noun_is_explained() {
    let (_, candidates) = decided("12-14 失败的、名为 improve-decoupling 的那一轮的实测", &[], &[]);
    assert!(candidates.is_empty(), "{candidates:?}");
  }

  #[test]
  fn a_bare_identifier_with_no_naming_noun_stays_a_candidate() {
    let (_, candidates) = decided("（improve-decoupling）的实测；improve-decoupling 也是", &[], &[]);
    assert_eq!(candidates, ["improve-decoupling"]);
  }

  #[test]
  fn a_bare_identifier_in_parentheses_after_a_verb_stays_a_candidate() {
    // 定 is a verb: the Han character before the parenthesis does not make the identifier a noun phrase's name.
    let visible = "限额不算要登录已由你定（T1915）";
    let (findings, candidates) = decided(visible, &["T1915"], &[]);
    assert!(findings.is_empty(), "{findings:?}");
    assert_eq!(candidates, ["T1915"]);
  }

  #[test]
  fn a_quote_with_an_ellipsis_is_the_user_s_words_when_each_segment_stands_in_one_message() {
    let visible = "「先做…后看」是页面的话";
    assert!(decided(visible, &[], &["先做，然后后看"]).0.is_empty());
    assert_eq!(decided(visible, &[], &["先做"]).0, ["先做…后看"]);
  }

  #[test]
  fn a_quote_mark_holds_a_rule_word_without_counting_it_as_a_hit() {
    // The rule word inside a quote is part of the quote; the quote is the finding, not the word.
    let (findings, _) = decided("「这条线」是页面的话", &[], &[]);
    assert_eq!(findings, ["这条线"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_marked_term_counts_only_when_the_opening_contains_it_outside_quotes() {
    assert_eq!(decided("按意图做事是规则", &["按意图做事", "不在开头"], &[]).1, ["按意图做事"]);
    assert!(decided("「按意图做事」", &["按意图做事"], &[]).1.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn a_marked_term_whose_first_occurrence_is_glossed_is_explained_and_an_unglossed_one_reaches_the_judge() {
    assert!(decided("按意图做事（指意图）", &["按意图做事"], &[]).1.is_empty());
    assert_eq!(decided("这条线（指线程）后再说", &["这条线"], &[]).0, ["这条线"]);
    assert!(decided("这条线（指线程）后再说", &["这条线"], &[]).1.is_empty());
    assert_eq!(decided("按意图做事，然后 ext-4: 说明", &["按意图做事"], &[]).1, ["按意图做事"]);
    // Only the first occurrence decides: a gloss after a bare first use explains nothing.
    assert_eq!(decided("按意图做事，之后按意图做事（指意图）", &["按意图做事"], &[]).1, ["按意图做事"]);
    assert!(decided("ext-4（指账号）", &[], &[]).1.is_empty());
  }

  #[test]
  fn a_marked_term_explained_at_its_first_use_passes_and_an_unexplained_one_reaches_the_judge_and_fails() {
    let (findings, candidates) = decided("tool-a（指远程构建机）后再说", &["tool-a"], &[]);
    assert!(findings.is_empty() && candidates.is_empty(), "{findings:?} {candidates:?}");

    let (findings, candidates) = decided("hot-d 后再说", &["hot-d"], &[]);
    assert!(findings.is_empty());
    assert_eq!(candidates, ["hot-d"]);
    assert_eq!(failed_terms("hot-d | FAIL", &candidates).unwrap(), ["hot-d"]);
  }

  #[test]
  fn repeated_runs_on_one_opening_select_the_same_terms() {
    let visible = "tool-a（指远程构建机）上跑 run-b，hot-d 与 line 在 run-b 里；ext-4 的 hot-d 同样";
    let marked = ["tool-a", "run-b", "hot-d"];
    let first = decided(visible, &marked, &[]);
    assert_eq!(first, (vec!["line".to_string()], vec!["run-b".to_string(), "hot-d".into(), "ext-4".into()]));
    for _ in 0..5 {
      assert_eq!(decided(visible, &marked, &[]), first);
    }
  }

  #[test]
  #[ignore = "integration"]
  fn a_marked_agent_work_term_without_a_gloss_is_a_code_finding_and_no_candidate() {
    let (findings, candidates) = decided("这条线写了，这条线之后", &["这条线"], &[]);
    assert_eq!(findings, ["这条线"]);
    assert!(candidates.is_empty(), "{candidates:?}");
  }

  #[test]
  fn a_latin_term_is_decided_by_its_first_occurrence_outside_quotes() {
    // A later unglossed use does not re-open a term whose first use is glossed.
    assert!(decided("host-x（指远程机器）后，host-x 不可用", &[], &[]).1.is_empty());
    assert_eq!(decided("host-x 不可用，之后 host-x（指远程机器）", &[], &[]).1, ["host-x"]);
  }

  #[test]
  fn a_single_latin_letter_is_never_a_candidate() {
    assert_eq!(decided("A 与 B 的方案 A1", &[], &[]).1, ["A1"]);
  }

  #[test]
  fn a_latin_identifier_with_an_underscore_is_one_term_and_a_gloss_after_it_explains_it() {
    // The underscore joins the identifier's parts as a dot or a colon does: no fragment of it
    // becomes a candidate.
    assert_eq!(decided("这次要包含 im:message.group_msg；之后再说", &[], &[]).1, ["im:message.group_msg"]);
    assert!(decided("这次要包含 im:message.group_msg（读群消息的权限）", &[], &[]).1.is_empty());
    // A proposed part of an identifier is no hit: `im:message.group` does not stand in
    // `im:message.group_msg`.
    let part = ["im:message.group".to_string()];
    let visible = "这次要包含 im:message.group_msg（读群消息的权限）";
    let selection = select(visible, &vocabulary(), &part, &[], &[], &[]).unwrap();
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  }

  #[test]
  fn a_proposed_latin_term_that_a_gloss_follows_at_its_first_use_is_not_reported() {
    let proposed = ["host-x".to_string()];
    let glossed = select("host-x（指远程机器）不可用", &vocabulary(), &proposed, &[], &[], &[]).unwrap();
    assert!(glossed.reported.is_empty(), "{:?}", glossed.reported_texts());
    let bare = select("host-x 不可用", &vocabulary(), &proposed, &[], &[], &[]).unwrap();
    assert_eq!(bare.reported_texts(), ["host-x"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_fork_label_glossed_at_its_first_use_and_defined_by_its_option_line_is_no_finding() {
    let visible = "请你回复「已发布」（表示你在后台发布了含机器人能力的新版本并已获批）或「先不弄」（表示暂时不用飞书）。\n\
      已发布：你在后台发布的版本已获批。先不弄：飞书入口继续关着。";
    let fork_labels = ["已发布".to_string(), "先不弄".to_string()];
    let proposed = ["已发布".to_string(), "先不弄".to_string()];
    let selection = select(visible, &vocabulary(), &proposed, &[], &[], &fork_labels).unwrap();
    let finding_texts: Vec<&str> =
      selection.findings.iter().map(|term| term.text.as_str()).collect();
    assert!(finding_texts.is_empty(), "{finding_texts:?}");
    assert!(selection.candidates.is_empty(), "{:?}", selection.candidate_texts());
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  }

  /// The first section of a waiting page. Its fork labels are glossed at their first use, in the
  /// paragraph above the fork and in the option line. Its permission identifier sits in a clause
  /// that names it.
  #[test]
  #[ignore = "integration"]
  fn a_waiting_page_with_glossed_fork_labels_has_no_finding_and_no_identifier_part_candidate() {
    let html = "<section id=\"q1\"><h2>1. 飞书机器人发布了吗</h2>\
      <p>请你回复「已发布」（表示你在后台发布了含机器人能力的新版本并已获批）或「先不弄」（表示暂时不用飞书）。</p>\
      <div class=\"fork\" id=\"fork-1\">\
      <p class=\"q\"><span class=\"fn\">1</span> 机器人能力和新版本现在发布并通过审批了吗？</p>\
      <ul>\
      <li>「已发布」：你在后台发布的版本含机器人能力和读群消息权限并已获批。</li>\
      <li>「先不弄」：飞书入口继续关着，本项从待办撤掉。</li>\
      </ul>\
      <p class=\"rec\"><b>推荐：</b>你有空时在后台发布版本，然后回「已发布」。</p>\
      <p>依据的先例：T1195（11-4：读群里全部消息，需要管理员批敏感权限 im:message.group_msg；这次后台审批要包含这项权限）。</p>\
      </div></section>";
    let visible = crate::cold_read::visible_text(html).unwrap();
    let marked = crate::cold_read_coined::marked_terms(html).unwrap();
    let fork_labels = fork_labels(html).unwrap();
    let proposed = ["已发布", "先不弄"].map(str::to_string);
    let selection = select(&visible, &vocabulary(), &proposed, &marked, &[], &fork_labels).unwrap();
    let finding_texts: Vec<&str> =
      selection.findings.iter().map(|term| term.text.as_str()).collect();
    assert!(finding_texts.is_empty(), "{finding_texts:?}");
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
    let candidates = selection.candidate_texts();
    assert!(!candidates.iter().any(|text| text == "已发布" || text == "先不弄"), "{candidates:?}");
    let parts = ["msg", "im:message.group"];
    assert!(!candidates.iter().any(|text| parts.contains(&text.as_str())), "{candidates:?}");
    assert_eq!(candidates, ["im:message.group_msg"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_proposed_term_that_no_mark_holds_is_reported_and_never_a_candidate() {
    let selection = select("方向文件只列三类问题", &vocabulary(), &["方向文件".to_string()], &[], &[], &[]).unwrap();
    assert_eq!(selection.reported_texts(), ["方向文件"]);
    assert!(selection.candidates.is_empty());
    assert!(selection.findings.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn a_proposed_term_the_user_quoted_is_not_reported_even_where_the_page_repeats_it_unquoted() {
    let visible = "「方向文件」之外，方向文件只列三类问题";
    let user_texts = ["请按方向文件处理".to_string()];
    let proposed = ["方向文件".to_string()];
    let selection = select(visible, &vocabulary(), &proposed, &[], &user_texts, &[]).unwrap();
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
    assert!(selection.candidates.is_empty());
    assert!(selection.findings.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn a_proposed_term_that_a_mark_holds_is_a_candidate_and_known_or_agent_work_terms_are_not_reported() {
    let marked = ["方向文件".to_string()];
    let selection =
      select("方向文件只列三类问题", &vocabulary(), &["方向文件".to_string()], &marked, &[], &[]).unwrap();
    assert_eq!(selection.candidate_texts(), ["方向文件"]);
    assert!(selection.reported.is_empty());
    let proposed = ["CharlieBot".to_string(), "take off".to_string(), "line".to_string()];
    let selection = select("CharlieBot 的 take off 与 line", &vocabulary(), &proposed, &[], &[], &[]).unwrap();
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
  }

  #[test]
  #[ignore = "integration"]
  fn a_marked_known_term_reaches_the_judge_and_a_proposed_known_term_is_no_report() {
    let vocabulary = ReaderVocabulary { known_terms: vec!["take off".into(), "起飞".into()], ..vocabulary() };
    let marked = ["起飞".to_string(), "take off".to_string()];
    let selection =
      select("现在起飞，take off 之后再看", &vocabulary, &["起飞".to_string()], &marked, &[], &[]).unwrap();
    assert!(selection.reported.is_empty(), "{:?}", selection.reported_texts());
    assert!(selection.findings.is_empty());
    assert_eq!(selection.candidate_texts(), ["起飞", "take off"]);
  }

  #[test]
  fn an_unclosed_quote_mark_is_an_error() {
    assert!(select("「没有结束", &vocabulary(), &[], &[], &[], &[]).is_err());
  }

  #[test]
  fn latin_phrases_join_at_most_three_words_and_keep_identifiers_with_letters() {
    assert_eq!(latin("improve loop, ext-4、A1–A9、12-09、d7645e8f"), ["improve loop", "ext-4", "A1–A9", "d7645e8f"]);
    assert_eq!(latin("the lead session 与"), ["the lead session"]);
  }

  #[test]
  fn an_agent_work_term_is_removed_before_the_latin_words_join() {
    let (findings, candidates) = decided("the line item", &[], &[]);
    assert_eq!(findings, ["line"]);
    assert_eq!(candidates, ["the", "item"]);
  }

  #[test]
  fn a_run_of_four_or_more_words_is_prose_and_only_its_identifiers_stand() {
    assert!(latin("The goal and reason are clear.").is_empty());
    assert_eq!(latin("The ext-4 account and the UTC plan"), ["ext-4", "UTC"]);
  }

  #[test]
  fn a_timestamp_with_dots_and_colons_is_one_word() {
    assert_eq!(latin("状况 23:02:15.289Z 之后"), ["23:02:15.289Z"]);
    assert_eq!(latin("end. next"), ["end", "next"]);
  }

  #[test]
  fn known_terms_are_removed_before_the_latin_words_join() {
    // Known words next to other Latin words leave no phrase: the reader knows each one, so none is a candidate.
    assert!(decided("CharlieBot take off 的结果", &[], &[]).1.is_empty());
    assert!(decided("charliebot TAKE OFF 的结果", &[], &[]).1.is_empty());
    assert_eq!(decided("CharlieBot take off ok 写的", &[], &[]).1, ["ok"]);
    assert_eq!(decided("CharlieBot manager 写的 improve loop", &[], &[]).1, ["manager", "improve loop"]);
    // A known word that is only part of a longer word is not removed.
    assert_eq!(decided("CharlieBotX 写的", &[], &[]).1, ["CharlieBotX"]);
  }

  #[test]
  fn failed_terms_follows_the_judge_form() {
    let candidates = vec!["这条线".to_string(), "agent".to_string()];
    assert_eq!(failed_terms("这条线 | FAIL\nagent | PASS", &candidates).unwrap(), ["这条线"]);
    assert!(failed_terms("这条线 | PASS", &candidates).is_err());
    assert!(failed_terms("这条线 | MAYBE\nagent | PASS", &candidates).is_err());
    assert!(failed_terms("agent | PASS\n这条线 | FAIL", &candidates).is_err());
    assert!(failed_terms("这条线 is unclear\nagent | PASS", &candidates).is_err());
  }

  #[test]
  #[ignore = "integration"]
  fn the_failures_come_back_in_order_of_first_occurrence_across_code_and_judge() {
    let selection = select("放行的 ext-4 与「不转告」", &vocabulary(), &[], &["ext-4".to_string()], &[], &[]).unwrap();
    assert_eq!(selection.candidate_texts(), ["ext-4"]);
    assert_eq!(selection.failed(&["ext-4".to_string()]), ["放行", "ext-4", "不转告"]);
    assert_eq!(selection.failed(&[]), ["放行", "不转告"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_chinese_term_followed_by_an_ordinary_verb_is_still_a_whole_word() {
    assert_eq!(decided("这条线写了草稿", &[], &[]).0, ["这条线"]);
    assert!(decided("主线程在这里", &[], &[]).0.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn a_session_id_is_a_finding_unless_its_first_occurrence_is_glossed() {
    let (findings, candidates) = decided("总控会话 · d7645e8f 写了这条线", &[], &[]);
    assert_eq!(findings, ["d7645e8f", "这条线"]);
    assert!(candidates.is_empty(), "{candidates:?}");
    assert!(decided("总控会话 · d7645e8f（会话编号）", &[], &[]).0.is_empty());
    assert_eq!(decided("d7645e8f 后面，d7645e8f（再次）", &[], &[]).0, ["d7645e8f"]);
  }

  #[test]
  fn a_uuid_and_a_commit_hash_are_ids_and_a_short_word_is_not() {
    assert_eq!(
      decided("见 d7645e8f-da69-5dc9-a149-f303ec84fe07", &[], &[]).0,
      ["d7645e8f-da69-5dc9-a149-f303ec84fe07"]
    );
    assert_eq!(decided("提交 9f49fffd13", &[], &[]).0, ["9f49fffd13"]);
    assert!(decided("ext-4 与 UTC 与 A1 与 deadbeef", &[], &[]).0.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn an_id_never_reaches_the_judge_inside_a_phrase_or_a_proposal() {
    let (_, candidates) = decided("improve d7645e8f loop 与 总控会话 57bbd09d", &["总控会话 57bbd09d"], &[]);
    assert!(candidates.iter().all(|candidate| !candidate.contains("d7645e8f") && !candidate.contains("57bbd09d")));
    assert_eq!(candidates, ["improve", "loop"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_chinese_term_is_whole_only_when_the_pinned_segmenter_cuts_it_so() {
    // 副主线 and 放行权 are each one segment, so neither holds 主线 or 放行 as a whole word.
    assert!(decided("副主线", &[], &[]).0.is_empty());
    assert!(decided("放行权", &[], &[]).0.is_empty());
    assert_eq!(decided("这条线的主线", &[], &[]).0, ["这条线", "主线"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_marked_everyday_phrase_or_dictionary_word_reaches_the_judge() {
    // The page marks these terms, so the judge decides them: the everyday and dictionary filters stand for proposals.
    assert_eq!(decided("设计保持简单", &["设计保持简单"], &[]).1, ["设计保持简单"]);
    assert_eq!(decided("退避之后", &["退避"], &[]).1, ["退避"]);
    assert_eq!(decided("方向文件", &["方向文件"], &[]).1, ["方向文件"]);
  }

  #[test]
  #[ignore = "integration"]
  fn a_proposed_everyday_phrase_or_dictionary_word_is_no_report_and_a_noun_phrase_is() {
    let proposed = ["设计保持简单".to_string(), "退避".to_string(), "方向文件".to_string()];
    let selection = select("设计保持简单，退避，方向文件", &vocabulary(), &proposed, &[], &[], &[]).unwrap();
    assert_eq!(selection.reported_texts(), ["方向文件"]);
  }

  #[test]
  fn a_linked_session_must_be_a_session_id_with_a_log() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    let id = "d7645e8f-da69-5dc9-a149-f303ec84fe07";
    assert!(linked_session_dirs("<a href=\"?session=not-an-id\">x</a>", &sessions).is_err());
    assert!(linked_session_dirs(&format!("?session={id}\""), &sessions).is_err(), "no log");
    let log = sessions.join(id).join("data");
    std::fs::create_dir_all(&log).unwrap();
    std::fs::write(log.join("chat_events.jsonl"), "{\"type\": \"user\", \"content\": \"x\"}\n").unwrap();
    assert_eq!(
      linked_session_dirs(&format!("?session={id}\"&amp;?session={id}\""), &sessions).unwrap(),
      [sessions.join(id)]
    );
  }

  #[test]
  fn user_texts_are_the_string_messages_of_the_user_in_archives_and_the_live_log() {
    use charliebot_store::layout;

    let session = tempfile::tempdir().unwrap();
    let archives = layout::archives_dir(session.path());
    std::fs::create_dir_all(&archives).unwrap();
    std::fs::write(
      archives.join("chat_events.20261201.jsonl"),
      "{\"type\": \"user\", \"content\": \"先做，然后后看\"}\n",
    )
    .unwrap();
    let live = layout::chat_events_path(session.path());
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    std::fs::write(
      &live,
      "{\"type\": \"user\", \"content\": [{\"type\": \"tool_result\", \"text\": \"先做\"}]}\n\
       {\"type\": \"assistant\", \"content\": \"先做\"}\n",
    )
    .unwrap();
    let dirs = vec![session.path().to_path_buf()];
    let segments = ["先做".to_string()];

    assert_eq!(user_texts(&dirs, &segments, || Ok(())).unwrap(), ["先做，然后后看"]);
    assert!(user_texts(&dirs, &segments, || anyhow::bail!("past the deadline")).is_err());
    assert!(user_texts(&dirs, &[], || anyhow::bail!("never read")).unwrap().is_empty());
  }
}
