//! Where the first sentence of a streamed answer ends. The codec (`codec`) stores that sentence as a row of its own.

/// Whether the first sentence of `text` is complete. A sentence ends at `。`, `！`, `？`, `!`, `?` or `.`, or at a line
/// break at the end of the text; closing quotes and brackets after the mark do not hold it back. The decision reads the
/// held text alone, so a codec rebuilt from recorded output makes the same rows.
pub(super) fn first_sentence_complete(text: &str) -> bool {
  for (index, c) in text.char_indices() {
    let ends = match c {
      '。' | '！' | '？' | '!' | '?' => true,
      '\n' => index + 1 == text.len(),
      '.' => !period_continues(text, index),
      _ => false,
    };
    if ends {
      return true;
    }
  }
  false
}

/// Whether the period at byte `dot` belongs to a number, a list marker, an abbreviation or a file name instead of
/// ending the sentence. Only the held text decides: a mark at its end counts as an end, so a chunk border inside a file
/// name such as `memo.` + `md` may split it.
fn period_continues(text: &str, dot: usize) -> bool {
  let bytes = text.as_bytes();
  let next = bytes.get(dot + 1).copied();
  // "1.5", "memo.md", "e.g", ".5" and "Wait..": the period sits inside a word or an ellipsis.
  if next.is_some_and(|b| b.is_ascii_alphanumeric()) || next == Some(b'.') {
    return true;
  }
  let Some(prev) = dot.checked_sub(1).map(|index| bytes[index]) else {
    return false;
  };
  if prev.is_ascii_digit() {
    // A list marker is digits alone back to the line start: "1. ", "12. ".
    let mut start = dot;
    while start > 0 && bytes[start - 1].is_ascii_digit() {
      start -= 1;
    }
    return start == 0 || bytes[start - 1] == b'\n';
  }
  if prev.is_ascii_alphabetic() {
    // The period follows a word: it ends the sentence unless the word is a lone letter ("J.", the tail of "e.g." or
    // "U.S.A.") or an abbreviation ("etc.", "Mr.").
    let mut start = dot;
    while start > 0 && bytes[start - 1].is_ascii_alphabetic() {
      start -= 1;
    }
    let word = &text[start..dot];
    return word.len() == 1
      || ABBREVIATIONS.iter().any(|abbreviation| word.eq_ignore_ascii_case(abbreviation));
  }
  false
}

/// Latin abbreviations whose trailing period does not end the sentence.
const ABBREVIATIONS: &[&str] = &[
  "adm", "al", "approx", "apr", "assn", "aug", "ave", "blvd", "bros", "capt", "cf", "cmdr", "col",
  "co", "corp", "ct", "dec", "dept", "dr", "etc", "feb", "fig", "gen", "gov", "hon", "hwy", "inc",
  "jan", "jul", "jun", "jr", "lt", "ltd", "maj", "mar", "may", "mr", "mrs", "ms", "msg", "mt",
  "no", "nov", "oct", "pkwy", "pp", "pres", "prof", "rd", "rev", "sen", "sep", "sept", "sgt", "sr",
  "st", "univ", "vs", "vol",
];
