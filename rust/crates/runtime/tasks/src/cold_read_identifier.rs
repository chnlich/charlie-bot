//! The shape of the Latin words that the opening check reads as identifiers. A word is identifier-shaped when it holds a
//! digit or a dash, or a capital letter after its first character, as `61K`, `improve-decoupling` or `TRELLIS` does.
//! The term selection (`cold_read_opening_terms`) and the context check (`cold_read_context`) share this shape, so one
//! word gets one decision.

/// The marks that a Latin term may hold beside its letters and digits.
pub(crate) const DASHES: [char; 2] = ['-', '–'];

/// Whether a Latin word looks like an identifier: it holds a digit or a dash, or a capital letter after its first one.
pub(crate) fn identifier_shaped(word: &str) -> bool {
  word
    .char_indices()
    .any(|(index, c)| c.is_ascii_digit() || DASHES.contains(&c) || (index > 0 && c.is_ascii_uppercase()))
}
