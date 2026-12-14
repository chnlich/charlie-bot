//! The candidates that the visible text explains from its own context, so the judge never votes on them: a number in a
//! unit that the text already defined, when its clause gives the number's role, and an identifier that a noun phrase
//! names. `cold_read_opening_terms::select` asks each candidate's first occurrence.

/// Whether the visible text explains the candidate `text` at byte offset `start` from its context.
pub fn explained(_visible: &str, _text: &str, _start: usize) -> bool {
  false
}
