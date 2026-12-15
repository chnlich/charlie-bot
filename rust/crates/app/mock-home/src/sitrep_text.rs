//! The deck that a sitrep page's prose draws from. A sitrep page states each fact in one slot (`sitrep-one-place`), so
//! its prose draws each sentence once: the deck holds every sentence of the page's language, shuffled, and a draw takes
//! the next one. The shared pool repeats its sentences, which the other genres allow. A sitrep page needs about ninety
//! draws, more than the shared pool holds, so the deck adds the `SITREP_*` pools of `text.rs` for sitrep pages only.

use std::collections::VecDeque;

use crate::Language;
use crate::rng::Rng;
use crate::text::{EN_SENTENCES, SITREP_EN_SENTENCES, SITREP_ZH_SENTENCES, ZH_SENTENCES};

/// Every sentence of `language` that a sitrep deck holds: English only under `English`, both languages under `Mixed`,
/// as `text::phrase` chooses them.
pub(crate) fn sentences(language: Language) -> Vec<&'static str> {
  let mut all: Vec<&'static str> = EN_SENTENCES.iter().chain(SITREP_EN_SENTENCES).copied().collect();
  if language == Language::Mixed {
    all.extend(ZH_SENTENCES.iter().chain(SITREP_ZH_SENTENCES).copied());
  }
  all
}

/// The deck of a sitrep page: `sentences(language)` in a random order, each sentence drawn once.
pub(crate) fn deck(rng: &mut Rng, language: Language) -> VecDeque<&'static str> {
  let mut all = sentences(language);
  rng.shuffle(&mut all);
  all.into()
}
