//! Whole words of Chinese text for the opening check. The segmenter is jieba-rs, pinned in the workspace manifest. Its
//! dictionary is embedded in the crate, so the version pin also pins the segmentation: the same text cuts the same way
//! on every run.
//!
//! A Chinese term is a whole word when it is one or more whole segments. Its first character must start a segment and
//! its last character must end one, so 主线程 holds no whole 主线 when it is one segment, and 副主线 holds none when it
//! is one segment too.

use std::sync::OnceLock;

use jieba_rs::Jieba;

/// The compound words that contain a listed term. The embedded dictionary cuts 主线程 as 主线 and 程, and 副主线 as 副
/// and 主线, so these words are added to it. A compound that the list does not name is cut by the embedded dictionary
/// alone. The list is code, not a data file: the structure check reads each file a module embeds as product text.
const COMPOUND_WORDS: [&str; 3] = ["主线程", "副主线", "放行权"];

/// The segmenter, built once: the embedded dictionary and the compound words.
fn segmenter() -> &'static Jieba {
  static SEGMENTER: OnceLock<Jieba> = OnceLock::new();
  SEGMENTER.get_or_init(|| {
    let mut jieba = Jieba::new();
    for word in COMPOUND_WORDS {
      jieba.add_word(word, None, None);
    }
    jieba
  })
}

/// The segments of `text` as byte ranges, in order. They cover the text without gaps.
pub fn segment_ranges(text: &str) -> Vec<(usize, usize)> {
  segmenter().cut(text, true).into_iter().map(|token| (token.byte_start, token.byte_end)).collect()
}

/// The byte offsets where `term` stands as whole segments of `text`: the term's first character starts a segment and
/// its end ends one. A term that matches inside a longer segment is not a hit.
pub fn whole_segment_hits(text: &str, term: &str) -> Vec<usize> {
  if term.is_empty() || !text.contains(term) {
    return Vec::new();
  }
  // A term that is the whole text is a hit whatever the cut: the segments cover the text, so one starts at 0 and one
  // ends at the term's end. The check then needs no segmenter, whose dictionary is built on first use.
  if text == term {
    return vec![0];
  }
  let ranges = segment_ranges(text);
  text
    .match_indices(term)
    .map(|(start, _)| start)
    .filter(|&start| {
      let end = start + term.len();
      ranges.iter().any(|&(segment_start, _)| segment_start == start)
        && ranges.iter().any(|&(_, segment_end)| segment_end == end)
    })
    .collect()
}

/// Whether a Chinese phrase is made only of everyday words: it holds a Chinese character, and none of its segments
/// carries a noun tag. Such a phrase reads as a clause of verbs and adjectives, as 设计保持简单 does, and it names no
/// thing. A phrase with a noun names something, as 方向文件 does, so it stays a candidate.
pub fn everyday_phrase(text: &str) -> bool {
  let has_chinese = text.chars().any(is_han);
  has_chinese && segmenter().tag(text, true).iter().all(|tag| !tag.tag.starts_with('n'))
}

/// Whether a character is a Chinese ideograph of the common block.
pub fn is_han(c: char) -> bool {
  ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// Whether `text` is one word of the pinned dictionary: the segmenter cuts it into one segment without the HMM. An
/// out-of-dictionary compound is cut into more than one segment, so the page coins it.
pub fn is_dictionary_word(text: &str) -> bool {
  segmenter().cut(text, false).len() == 1
}

/// The segments of `text`, as strings, for the probe that shows how the pinned segmenter cuts a phrase.
pub fn segments(text: &str) -> Vec<&str> {
  segment_ranges(text).into_iter().map(|(start, end)| &text[start..end]).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  // Each #[ignore = "integration"] test below builds `Jieba::new()` from the 349k-entry embedded dictionary (~0.20 s
  // per nextest process, over the 0.15 s unit gate), so Integration runs them.

  #[test]
  #[ignore = "integration"]
  fn the_segments_cover_the_text_in_order() {
    let text = "放行了，这条线的主线";
    assert_eq!(segments(text).concat(), text);
  }

  #[test]
  #[ignore = "integration"]
  fn a_term_is_a_hit_only_when_it_is_whole_segments() {
    // 这条线 is one segment of 这条线的 before 的, so it is a whole word.
    assert_eq!(whole_segment_hits("这条线的主线", "这条线"), [0]);
    // 主线 sits inside the longer segment 主线程, so it is no hit.
    assert!(whole_segment_hits("主线程在跑", "主线").is_empty());
  }
}
