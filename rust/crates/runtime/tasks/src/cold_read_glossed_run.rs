//! The terms that a gloss explains through the word run right before it. A parenthetical with
//! non-blank content explains that run when the run ends with the term. In `前缀术语（释义）` and
//! in `术语（释义）` the gloss explains 术语. A run that only contains a term explains nothing:
//! in `术语的草稿（释义）` the gloss does not explain 术语.

const OPENERS: [char; 2] = ['（', '('];
const CLOSERS: [char; 2] = ['）', ')'];

/// Whether a word run that a gloss directly follows, in one of `texts`, ends with `term`. The
/// match ignores ASCII case.
pub fn ends_a_glossed_run(term: &str, texts: &[&str]) -> bool {
  let term = term.to_ascii_lowercase();
  texts.iter().any(|text| {
    glossed_runs(text).any(|run| {
      let run = run.to_ascii_lowercase();
      run.ends_with(term.as_str())
    })
  })
}

/// The word runs that a gloss directly follows in `text`: for each parenthetical with non-blank
/// content, the run that ends before its opening mark.
fn glossed_runs(text: &str) -> impl Iterator<Item = &str> {
  text.char_indices().filter_map(move |(open, mark)| {
    if !OPENERS.contains(&mark) {
      return None;
    }
    let body_start = open + mark.len_utf8();
    let close = text[body_start..].find(|c: char| CLOSERS.contains(&c))?;
    if text[body_start..body_start + close].trim().is_empty() {
      return None;
    }
    Some(&text[run_start(text, open)?..open])
  })
}

/// The byte index where the word run that ends before `open` starts: the word characters that
/// directly precede it. One ASCII space stays in the run between two ASCII words, so `ab cd词`
/// is one run; any other mark or space ends it.
fn run_start(text: &str, open: usize) -> Option<usize> {
  let mut chars = text[..open].char_indices().rev().peekable();
  let mut start = None;
  while let Some((index, c)) = chars.next() {
    if is_word_char(c) {
      start = Some(index);
    } else if c == ' '
      && start.is_some_and(|first| text[first..].starts_with(|w: char| w.is_ascii_alphanumeric()))
      && chars.peek().is_some_and(|(_, before)| before.is_ascii_alphanumeric())
    {
      continue;
    } else {
      break;
    }
  }
  start
}

fn is_word_char(c: char) -> bool {
  c.is_alphanumeric() || matches!(c, '-' | '_' | '/')
}

#[cfg(test)]
mod tests {
  use super::ends_a_glossed_run;

  const ITEM_TEXT: &str = "介绍汇总脚本如何绘图的展板草稿已备好";
  const CONTEXT: &str =
    "展览中用paper kite汇总脚本（统计每天参观人数的程序）跑的同步任务每天生成一张彩色图表";

  #[test]
  fn a_term_that_ends_a_glossed_run_is_explained_wherever_the_gloss_stands() {
    assert!(ends_a_glossed_run("汇总脚本", &[ITEM_TEXT, CONTEXT]));
    assert!(ends_a_glossed_run("汇总脚本", &["汇总脚本（统计每天参观人数的程序）"]));
  }

  #[test]
  fn a_term_earlier_in_a_glossed_run_or_in_a_later_run_is_not_explained() {
    let sentence = "展览中用paper kite汇总脚本（统计每天参观人数的程序）跑的同步任务每天生成一张彩色图表（见下）";

    assert!(ends_a_glossed_run("汇总脚本", &[sentence]));
    assert!(!ends_a_glossed_run("同步任务", &[sentence]));
    assert!(!ends_a_glossed_run("paper kite", &[sentence]));
  }

  #[test]
  fn a_run_that_contains_a_term_but_does_not_end_with_it_explains_nothing() {
    assert!(!ends_a_glossed_run("汇总脚本", &["介绍汇总脚本如何配色的展板草稿（已备好）"]));
  }

  #[test]
  fn a_run_without_a_gloss_or_with_a_blank_one_explains_nothing() {
    assert!(!ends_a_glossed_run("汇总脚本", &["展览中用paper kite汇总脚本跑的同步任务"]));
    assert!(!ends_a_glossed_run("汇总脚本", &["展览中用paper kite汇总脚本（ ）跑的同步任务"]));
  }

  #[test]
  fn a_gloss_of_another_term_and_a_coined_label_without_a_gloss_explain_nothing() {
    assert!(!ends_a_glossed_run("同步任务", &[CONTEXT]));
    assert!(!ends_a_glossed_run(
      "同步任务",
      &["同步任务 paper kite汇总脚本（统计每天参观人数的程序）"]
    ));
    assert!(!ends_a_glossed_run("F12", &["复测用 F12 的结果，见上一轮"]));
  }
}
