//! The body of a genre template with its prose replaced by synthetic text. A run of prose takes the length of the
//! template's run times the caller's prose scale, and a heading keeps its length. The markup, the figures,
//! the code and identifiers, the section headings and the labels keep their bytes, so a synthetic page has the blocks
//! of its template, and the checks that read those blocks see the template's shape. A run of prose keeps the
//! punctuation at its ends and the quoted option names inside it.

use anyhow::{Result, bail};

use crate::Language;
use crate::rng::Rng;
use crate::text;

/// The elements whose text keeps its bytes: a figure, its code, a section heading and a table's header.
const KEPT_ELEMENTS: [&str; 7] = ["svg", "code", "pre", "h2", "th", "script", "style"];
/// The classes whose text keeps its bytes: the numbers, labels and anchors that the checks read, and the requester's
/// words that the requester check matches against their session.
const KEPT_CLASSES: [&str; 23] = [
  "f", "tag", "n", "nb", "sn", "fn", "slot", "status", "k", "src", "b", "ar", "asked", "inf",
  "check", "dl", "dl-local", "kicker", "kv", "lb", "fact", "guess", "unk",
];
/// The elements that have no closing tag.
const VOID_ELEMENTS: [&str; 14] = [
  "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
  "track", "wbr",
];
/// The elements whose text is raw: a script or a style runs to its closing tag.
const RAW_ELEMENTS: [&str; 2] = ["script", "style"];
/// The paragraphs whose label, up to its colon, keeps its bytes: the checks name them by their class.
const LABELLED_PARAGRAPHS: [&str; 3] = ["added-state", "non-goals", "dropped"];
/// The fewest characters a run of prose holds before it is filled. Shorter runs are the words that join a sentence.
const MIN_FILL_CHARS: usize = 6;
/// The option-name quotes of a fork, which a question, its options and its recommendation share.
const OPTION_OPEN: char = '「';
const OPTION_CLOSE: char = '」';

/// How a run of text fills: kept as it is, filled as a sentence, or filled as a short heading or label.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fill {
  Kept,
  Prose,
  Heading,
}

/// An open element of the body, with the policy of its text.
struct Open {
  name: String,
  fill: Fill,
  /// The character that ends the label at the head of the element's first run of text, which keeps its bytes.
  lead: Option<char>,
}

/// A non-repeating deck of sentences per language, reshuffled only once every sentence in that language is used.
struct PhraseDeck<'a> {
  rng: &'a mut Rng,
  language: Language,
  zh: Vec<&'static str>,
  en: Vec<&'static str>,
}

impl<'a> PhraseDeck<'a> {
  fn new(rng: &'a mut Rng, language: Language) -> Self {
    Self { rng, language, zh: Vec::new(), en: Vec::new() }
  }

  fn next(&mut self) -> &'static str {
    let chinese = self.rng.unit() < 0.5 && self.language == Language::Mixed;
    let (deck, base, extra) = if chinese {
      (&mut self.zh, text::ZH_SENTENCES, text::PAGE_ZH_SENTENCES)
    } else {
      (&mut self.en, text::EN_SENTENCES, text::PAGE_EN_SENTENCES)
    };
    if deck.is_empty() {
      deck.extend_from_slice(base);
      deck.extend_from_slice(extra);
      self.rng.shuffle(deck);
    }
    deck.pop().expect("a non-empty sentence pool")
  }
}

/// The body with its prose filled. Comments are dropped, as the page never carries them. Each run of sentence prose
/// takes `prose_scale` times its template length; headings and labels keep their length.
pub(crate) fn fill_body(
  body: &str,
  rng: &mut Rng,
  language: Language,
  prose_scale: usize,
) -> Result<String> {
  let mut out = String::with_capacity(body.len());
  let mut open: Vec<Open> = Vec::new();
  let mut deck = PhraseDeck::new(rng, language);
  let mut rest = body;
  while !rest.is_empty() {
    if rest.starts_with("<!--") {
      let Some(end) = rest.find("-->") else {
        bail!("a genre template's body holds an unclosed comment")
      };
      rest = &rest[end + 3..];
    } else if is_tag_start(rest) {
      let end = tag_end(rest)?;
      let tag = &rest[..end];
      rest = &rest[end..];
      out.push_str(tag);
      if let Some(name) = closing_name(tag) {
        close(&mut open, &name)?;
      } else {
        let name = opening_name(tag);
        if !VOID_ELEMENTS.contains(&name.as_str()) && !tag.ends_with("/>") {
          let raw = RAW_ELEMENTS.contains(&name.as_str());
          let closing = format!("</{name}");
          open.push(open_element(name, tag, rest));
          if raw {
            // A raw element's text runs to its closing tag, which the loop reads as the element's close.
            let Some(stop) = rest.find(&closing) else {
              bail!("a genre template's body holds an unclosed {closing}")
            };
            out.push_str(&rest[..stop]);
            rest = &rest[stop..];
          }
        }
      }
    } else {
      let skip = rest.chars().next().map_or(0, char::len_utf8);
      let end = rest[skip..].find('<').map_or(rest.len(), |index| index + skip);
      let run = &rest[..end];
      rest = &rest[end..];
      out.push_str(&fill_run(run, &mut open, &mut deck, prose_scale));
    }
  }
  Ok(out)
}

/// Whether the text at the start of `rest` opens or closes a tag.
fn is_tag_start(rest: &str) -> bool {
  rest.starts_with('<') && rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/')
}

/// The byte offset just past the `>` that ends the tag at the start of `text`. A `>` inside a quoted attribute value
/// does not end it.
fn tag_end(text: &str) -> Result<usize> {
  let mut quote: Option<u8> = None;
  let indexed_bytes_after_first = text.bytes().enumerate().skip(1);
  for (index, byte) in indexed_bytes_after_first {
    match (quote, byte) {
      (None, b'"' | b'\'') => quote = Some(byte),
      (Some(open), byte) if byte == open => quote = None,
      (None, b'>') => return Ok(index + 1),
      _ => {}
    }
  }
  bail!("a genre template's body holds an unclosed tag")
}

/// The name of a closing tag, such as `div` in `</div>`.
fn closing_name(tag: &str) -> Option<String> {
  tag.strip_prefix("</").map(|rest| name_chars(rest).to_ascii_lowercase())
}

/// The name of an opening tag, such as `section` in `<section class="x">`.
fn opening_name(tag: &str) -> String {
  name_chars(&tag[1..]).to_ascii_lowercase()
}

/// The leading characters of a tag name.
fn name_chars(text: &str) -> &str {
  let end = text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).unwrap_or(text.len());
  &text[..end]
}

/// The class names of an opening tag.
fn class_names(tag: &str) -> Vec<&str> {
  let Some(start) = tag.find("class=\"") else { return Vec::new() };
  let value = &tag[start + "class=\"".len()..];
  let end = value.find('"').unwrap_or(value.len());
  value[..end].split_whitespace().collect()
}

/// The policy of an opening element, which `rest` (the text after its tag) completes for a heading.
fn open_element(name: String, tag: &str, rest: &str) -> Open {
  let classes = class_names(tag);
  // A heading whose number span is kept keeps its text too: `4.1 Schema` names the section by its number.
  let numbered_heading =
    name == "h3" && rest.find("</h3>").is_some_and(|end| rest[..end].contains("class=\"sn"));
  let kept = KEPT_ELEMENTS.contains(&name.as_str())
    || classes.iter().any(|class| KEPT_CLASSES.contains(class))
    || numbered_heading;
  let fill = if kept {
    Fill::Kept
  } else if matches!(name.as_str(), "h1" | "h3" | "summary") || classes.contains(&"mtag") {
    Fill::Heading
  } else {
    Fill::Prose
  };
  let lead = if classes.contains(&"mtag") {
    Some('·')
  } else if name == "p" && classes.iter().any(|class| LABELLED_PARAGRAPHS.contains(class)) {
    Some(':')
  } else {
    None
  };
  Open { name, fill, lead }
}

/// Closes the innermost open element named `name`, and every element opened inside it.
fn close(open: &mut Vec<Open>, name: &str) -> Result<()> {
  let Some(index) = open.iter().rposition(|element| element.name == name) else {
    bail!("a genre template's body closes </{name}> with no open element of that name");
  };
  open.truncate(index);
  Ok(())
}

/// One run of text, filled by the policy of the innermost open element.
fn fill_run(run: &str, open: &mut [Open], deck: &mut PhraseDeck<'_>, prose_scale: usize) -> String {
  if run.trim().is_empty() || open.iter().any(|element| element.fill == Fill::Kept) {
    return run.to_string();
  }
  let Some(innermost) = open.last_mut() else { return run.to_string() };
  // A bold label ends with its colon (`<b>Recommendation:</b>`), and such a label keeps its bytes.
  if innermost.name == "b" && run.trim_end().ends_with(':') {
    return run.to_string();
  }
  let fill = innermost.fill;
  let lead = innermost.lead.take();

  let trimmed = run.trim_start();
  let head = &run[..run.len() - trimmed.len()];
  let tail_len = trimmed.len() - trimmed.trim_end().len();
  let core = &trimmed[..trimmed.len() - tail_len];
  let tail = &trimmed[trimmed.len() - tail_len..];

  let mut out = head.to_string();
  let mut body = core;
  let cut = lead.and_then(|end| body.find(end).map(|index| index + end.len_utf8()));
  if let Some(cut) = cut {
    out.push_str(&body[..cut]);
    body = &body[cut..];
  }
  for piece in option_pieces(body) {
    match piece {
      Piece::Option(text) => out.push_str(text),
      Piece::Prose(text) => out.push_str(&fill_prose(text, fill, deck, prose_scale)),
    }
  }
  out.push_str(tail);
  out
}

/// A part of a run: an option name in its quotes, which keeps its bytes, or prose that fills.
enum Piece<'a> {
  Option(&'a str),
  Prose(&'a str),
}

/// The pieces of `text` split at each option name in its quotes.
fn option_pieces(text: &str) -> Vec<Piece<'_>> {
  let mut pieces = Vec::new();
  let mut rest = text;
  while let Some(start) = rest.find(OPTION_OPEN) {
    let Some(close) = rest[start..].find(OPTION_CLOSE) else { break };
    let end = start + close + OPTION_CLOSE.len_utf8();
    if start > 0 {
      pieces.push(Piece::Prose(&rest[..start]));
    }
    pieces.push(Piece::Option(&rest[start..end]));
    rest = &rest[end..];
  }
  if !rest.is_empty() {
    pieces.push(Piece::Prose(rest));
  }
  pieces
}

/// Whether a character at the end of a run of prose is kept: a space or a sentence mark, which joins the run to its
/// neighbours. Brackets, quotes and dashes belong to the text they wrap, so the synthetic text replaces them.
fn joins_run(c: char) -> bool {
  c.is_whitespace() || ".,;:!?。，；：！？".contains(c)
}

/// A run of prose with its leading and trailing joins kept, replaced by synthetic text of its middle's length times
/// `prose_scale`, or of its middle's length for a heading.
fn fill_prose(text: &str, fill: Fill, deck: &mut PhraseDeck<'_>, prose_scale: usize) -> String {
  let lead = &text[..text.len() - text.trim_start_matches(joins_run).len()];
  let rest = &text[lead.len()..];
  let middle = rest.trim_end_matches(joins_run);
  let trail = &rest[middle.len()..];
  let chars = middle.chars().count();
  if chars < MIN_FILL_CHARS {
    return text.to_string();
  }
  let generated = match fill {
    Fill::Heading => heading(deck, chars),
    _ => sentences(deck, chars * prose_scale),
  };
  format!("{lead}{generated}{trail}")
}

/// Sentences of the language, joined, until they reach `chars` characters. The text of at least `chars` characters
/// comes first; the callers cut it to its length or trim its end.
fn synthetic(deck: &mut PhraseDeck<'_>, chars: usize) -> String {
  let mut out = String::new();
  while out.chars().count() < chars {
    let sentence = deck.next();
    if !out.is_empty() && sentence.is_ascii() {
      out.push(' ');
    }
    out.push_str(sentence);
  }
  out
}

/// Sentences of `chars` characters or a little more, joined into one sentence so the run keeps the single label that
/// follows it. The result carries no trailing punctuation: the run keeps its own.
fn sentences(deck: &mut PhraseDeck<'_>, chars: usize) -> String {
  let mut parts: Vec<String> = Vec::new();
  let mut length = 0;
  while length < chars {
    let sentence = deck.next();
    let body = sentence.trim_end_matches(['.', '。', '!', '！', '?', '？']).to_owned();
    length += body.chars().count() + 2;
    parts.push(body);
  }
  let mut out = String::new();
  for (index, part) in parts.iter().enumerate() {
    if index > 0 {
      let previous = &parts[index - 1];
      out.push_str(if previous.is_ascii() { ", " } else { "，" });
    }
    out.push_str(part);
  }
  out
}

/// A heading of `chars` characters: the synthetic text cut to that length, at a word boundary when the cut splits a
/// word.
fn heading(deck: &mut PhraseDeck<'_>, chars: usize) -> String {
  let all = synthetic(deck, chars);
  let mut cut: String = all.chars().take(chars).collect();
  let splits_word = all.chars().nth(chars).is_some_and(char::is_alphanumeric);
  let word_end = cut.rfind(' ').filter(|_| splits_word);
  if let Some(index) = word_end {
    cut.truncate(index);
  }
  cut.trim_end_matches(|c: char| !c.is_alphanumeric()).to_string()
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use super::*;

  #[test]
  fn a_filled_run_stays_one_sentence_so_its_label_covers_it() {
    for language in [Language::English, Language::Mixed] {
      let mut rng = Rng::new(11);
      let mut deck = PhraseDeck::new(&mut rng, language);
      let text = sentences(&mut deck, 400);
      for marker in [". ", "! ", "? ", "。", "！", "？"] {
        assert!(!text.contains(marker), "{language:?}: {text}");
      }
    }
  }

  #[test]
  fn phrase_deck_draws_every_sentence_once_before_reshuffling() {
    for language in [Language::English, Language::Mixed] {
      let mut rng = Rng::new(42);
      let mut deck = PhraseDeck::new(&mut rng, language);
      let pool_size = text::EN_SENTENCES.len() + text::PAGE_EN_SENTENCES.len();
      let drawn: Vec<&str> = (0..pool_size).map(|_| deck.next()).collect();
      let unique: HashSet<&str> = drawn.iter().copied().collect();
      assert_eq!(
        unique.len(),
        pool_size,
        "{language:?}: repeated a sentence before exhausting the pool"
      );
    }
  }
}
