//! The term selection of the opening check. Code decides every term that needs no model. A quoted span that the user
//! did not write is a finding unless a gloss follows its first occurrence or a fork option line defines it. A quoted
//! span that holds a listed agent-work term is a finding unless the user wrote it, and so is a listed agent-work term
//! at its first occurrence outside quotes, glossed or not: a gloss explains a term the reader does not know, and a rule
//! term is replaced by plain words instead. A term the reader knows, a marked or proposed term
//! whose first occurrence a gloss follows, and the user's own quoted words are not. Every marked term without such a
//! gloss is a candidate, whatever its words, and so is each Latin phrase of the visible text that no rule above decides,
//! except the phrases that `cold_read_context` explains from their context. A Latin phrase is decided by its first
//! occurrence, as the other terms are. A file path is an address: its tokens are blanked before the candidates, the
//! marked terms and the proposal are searched (`cold_read_path`), so no part of a path is a candidate at its place. A
//! path that opens a code element is found whatever stands before the element. The session ids and the agent-work hits
//! are found in the text with its paths. The judge votes decide the candidates by
//! majority (`cold_read_opening`, `cold_read_judge_vote`). A term the proposal call names and the page does not mark is
//! only reported: the proposal is a best-effort extra. Each step is a pure function of the visible text, the reader
//! vocabulary, the fork option labels and the words that the session logs hold.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_store::chat_events;
use serde_json::Value;
use uuid::Uuid;

use crate::cold_read_context;
use crate::cold_read_identifier::{DASHES, identifier_shaped};
use crate::cold_read_path;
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
    (c == '.' || c == ':' || c == '_') && alphanumeric(index.checked_sub(1)) && alphanumeric(Some(index + 1))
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
/// proposal call's terms, and `user_texts` the user's messages that the quoted spans may stand for. `code_spans` are the
/// code elements' byte ranges in `visible` (`cold_read::visible_page`). The result holds the findings that code decides,
/// the candidates for the judge, and the proposal's terms that no mark holds.
pub fn select(
  visible: &str,
  code_spans: &[(usize, usize)],
  vocabulary: &ReaderVocabulary,
  proposed: &[String],
  marked: &[String],
  user_texts: &[String],
  fork_labels: &[String],
) -> anyhow::Result<Selection> {
  let quotes = quotes(visible)?;
  let masked = masked_text(visible, &quotes);
  // The candidates, the marked terms and the proposal are searched outside the paths: a path is an address.
  let terms = cold_read_path::blank_paths(&masked, code_spans);

  // A quote is decided by its first occurrence: the user's own words, a gloss after the first occurrence, or a fork
  // option label that its own option line defines, explain it, and so does the same text anywhere else on the opening.
  // A quote that holds a listed agent-work term is explained by the user's own words only: text for the user takes
  // plain words in its place (explaining.md). A quote with none of these is a finding.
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
    let agent_work = vocabulary.agent_work_terms.iter().any(|term| !whole_word_hits(&text, term).is_empty());
    let by_gloss_or_label = glossed_at(visible, quote.end) || names_a_fork_label(&text, fork_labels);
    let explained = quoted_by_user(&parts, user_texts) || (!agent_work && by_gloss_or_label);
    if explained {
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

  let mut removed = known_spans(&terms, &vocabulary.known_terms);
  removed.extend(ids);
  for term in &vocabulary.agent_work_terms {
    removed.extend(whole_word_hits(&terms, term).into_iter().map(|start| (start, start + term.len())));
  }
  // A known term never forms a Latin candidate, since `removed` holds its spans. A proposed Latin term that a gloss
  // follows, or that a listed agent-work term decides, is no candidate.
  // A Latin term is decided by its first occurrence outside quotes, as a marked term and an agent-work term are: a
  // later unglossed use of a term whose first use has a gloss is no candidate.
  let latin: Vec<Term> = latin_phrases(&terms, &removed)
    .into_iter()
    .map(|(start, end)| Term { text: terms[start..end].to_string(), start })
    .collect();
  // A marked term decides the words it spans, glossed or not: a Latin phrase that overlaps one is no candidate, and the
  // marked loop below judges the term. The phrases are not split at the term, so no run gains a candidate it did not have.
  let marked_spans: Vec<(usize, usize)> = marked
    .iter()
    .flat_map(|term| whole_word_hits(&terms, term).into_iter().map(move |start| (start, start + term.len())))
    .collect();
  let mut candidates = first_per_text(latin);
  candidates.retain(|term| {
    let agent_work = vocabulary.agent_work_terms.iter().any(|listed| listed.eq_ignore_ascii_case(&term.text));
    let marked_word = marked_spans.iter().any(|&(start, end)| term.start < end && start < term.start + term.text.len());
    !agent_work && !marked_word && !exempt.contains(&term.text) && !glossed_at(visible, term.start + term.text.len())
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
    let Some(&start) = whole_word_hits(&terms, term).first() else { continue };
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
    let Some(&start) = whole_word_hits(&terms, term).first() else { continue };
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
#[path = "cold_read_opening_terms_tests.rs"]
mod tests;
