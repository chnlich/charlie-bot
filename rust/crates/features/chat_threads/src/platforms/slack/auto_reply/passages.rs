//! The passages of one file that hold a search's words. A long document keeps the lines around its
//! rarest words, so the writer reads the part that the search is about and not the top of the file.

use std::collections::BTreeSet;

/// The lines a passage holds on each side of a line that matches.
const LINES_AROUND: usize = 6;
/// The lines a passage holds after a heading that matches: the start of its section.
const LINES_AFTER_HEADING: usize = 24;
/// What a word in a heading counts against one in the text: the heading says what its section is
/// about.
const HEADING_WEIGHT: f64 = 2.0;
/// The fewest characters of a word that counts. Han words are short, so the limit is for other
/// scripts.
const MIN_WORD_CHARS: usize = 3;
/// What stands between two passages of one file.
const GAP: &str = "[…]";

/// The text of `file` when it fits `budget` characters. Otherwise its passages about `searches` in
/// file order, each under its nearest heading, up to `budget`. None when no word of the searches is
/// in the file.
pub fn of(file: &str, searches: &[String], budget: usize) -> Option<String> {
  let lines: Vec<&str> = file.lines().collect();
  let lowered: Vec<String> = lines.iter().map(|line| line.to_lowercase()).collect();
  let mut scores = vec![0.0_f64; lines.len()];
  for word in words(searches) {
    let hits: Vec<usize> = (0..lines.len()).filter(|at| lowered[*at].contains(&word)).collect();
    for at in &hits {
      let weight = if is_heading(lines[*at]) { HEADING_WEIGHT } else { 1.0 };
      scores[*at] += weight / hits.len() as f64;
    }
  }
  let mut ranked: Vec<usize> = (0..lines.len()).filter(|at| scores[*at] > 0.0).collect();
  if ranked.is_empty() {
    return None;
  }
  if file.chars().count() <= budget {
    return Some(file.to_string());
  }
  ranked.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]).then(a.cmp(b)));
  let mut kept: BTreeSet<usize> = BTreeSet::new();
  let mut used = 0;
  for center in ranked {
    let (first, last) = if is_heading(lines[center]) {
      (center, center + LINES_AFTER_HEADING)
    } else {
      (center.saturating_sub(LINES_AROUND), center + LINES_AROUND)
    };
    let last = last.min(lines.len() - 1);
    let heading = (0..first).rev().find(|at| is_heading(lines[*at]));
    let added: Vec<usize> =
      heading.into_iter().chain(first..=last).filter(|at| !kept.contains(at)).collect();
    let size: usize = added.iter().map(|at| lines[*at].chars().count() + 1).sum();
    if used + size > budget && !kept.is_empty() {
      continue;
    }
    used += size;
    kept.extend(added);
  }
  let mut text = String::new();
  let mut previous = None;
  for at in kept {
    if previous.is_some_and(|before| before + 1 != at) {
      text.push_str(GAP);
      text.push('\n');
    }
    text.push_str(lines[at]);
    text.push('\n');
    previous = Some(at);
  }
  Some(text.chars().take(budget).collect())
}

fn is_heading(line: &str) -> bool {
  line.starts_with('#')
}

/// The distinct words of `searches`, in lower case.
fn words(searches: &[String]) -> BTreeSet<String> {
  searches
    .iter()
    .flat_map(|search| search.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_'))
    .filter(|word| !word.is_ascii() || word.len() >= MIN_WORD_CHARS)
    .filter(|word| !word.is_empty())
    .map(str::to_lowercase)
    .collect()
}

#[cfg(test)]
mod tests {
  use super::of;

  fn searches(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
  }

  #[test]
  fn a_long_file_keeps_the_passage_of_its_rarest_word_under_its_heading() {
    let filler = "the job runs on the queue\n".repeat(200);
    let file = format!("# Guide\n{filler}## Limits\n{filler}minRuntime is 5m\n{filler}");
    let text = of(&file, &searches(&["job minRuntime"]), 600).unwrap();
    assert!(text.contains("## Limits\n"), "{text}");
    assert!(text.contains("minRuntime is 5m"));
    assert!(text.chars().count() <= 600);
  }

  #[test]
  fn a_word_in_a_heading_keeps_the_start_of_its_section() {
    let filler = "the database runs on the queue\n".repeat(200);
    let file = format!(
      "# Guide\n{filler}## Databases\n{}the records are in a table\n{filler}",
      "line\n".repeat(20)
    );
    let text = of(&file, &searches(&["database"]), 600).unwrap();
    assert!(text.contains("the records are in a table"), "{text}");
  }

  #[test]
  fn a_short_file_is_kept_whole_and_a_file_without_the_words_gives_none() {
    assert_eq!(
      of("# Tool\nruns agents\n", &searches(&["Agents"]), 600).unwrap(),
      "# Tool\nruns agents\n"
    );
    assert_eq!(of("# Tool\n", &searches(&["agents"]), 600), None);
  }
}
