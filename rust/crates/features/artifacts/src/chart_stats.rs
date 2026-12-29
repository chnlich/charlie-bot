//! The numbers behind `charliebot artifact chart`: the rows file, its refusals, the groups of each grouping, their
//! percentiles and their histogram bins. No HTML is written here.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, anyhow, bail};
use csv::{Position, Reader};

use crate::chart_words::{ALL, Words};

/// The histogram's bin count.
pub(crate) const BINS: usize = 50;
/// The most groups a grouping draws. Past it, the largest `MAX_GROUPS - 1` stay and the rest fold into one.
pub(crate) const MAX_GROUPS: usize = 8;
/// The quantiles that bound the plotted range.
const RANGE_QUANTILES: (f64, f64) = (0.001, 0.999);
/// A positive range wider than this ratio is plotted on a log axis.
const LOG_RATIO: f64 = 20.0;

/// One `--value` or `--by` argument: the columns it names and the label the figure shows.
pub(crate) struct Spec {
  pub columns: Vec<String>,
  pub label: String,
}

impl Spec {
  /// `COLUMN[=LABEL]`.
  pub(crate) fn value(argument: &str) -> Spec {
    let (column, label) = argument.split_once('=').unwrap_or((argument, argument));
    Spec { columns: vec![column.to_owned()], label: label.to_owned() }
  }

  /// `COLUMN[+COLUMN...][=LABEL]`.
  pub(crate) fn grouping(argument: &str) -> Spec {
    let (columns, label) = argument.split_once('=').unwrap_or((argument, argument));
    Spec { columns: columns.split('+').map(str::to_owned).collect(), label: label.to_owned() }
  }
}

/// What the figure reads from the rows file.
pub(crate) struct Rows {
  /// Per `--value`, each row's number, `None` for a blank cell.
  pub values: Vec<Vec<Option<f64>>>,
  /// Per `--by`, each row's cells of the grouping's columns.
  pub keys: Vec<Vec<Vec<String>>>,
  /// Each row's `--count` cell, when the option is given.
  pub counts: Option<Vec<u64>>,
  pub len: usize,
  /// Whether every grouping holds one row per group, so the figure draws one bar per row.
  pub single: bool,
}

/// Reads the CSV text. Every refusal names the column and the line.
pub(crate) fn read_rows(
  text: &str,
  values: &[Spec],
  groupings: &[Spec],
  count: Option<&str>,
) -> anyhow::Result<Rows> {
  let text = text.strip_prefix('\u{feff}').unwrap_or(text);
  let mut reader = Reader::from_reader(text.as_bytes());
  let header = reader.headers().context("line 1: the header line is not readable CSV")?.clone();
  let column = |name: &str| {
    let mut found = header.iter().enumerate().filter(|(_, cell)| *cell == name);
    match (found.next(), found.next()) {
      (Some((index, _)), None) => Ok(index),
      (None, _) => bail!("column '{name}' is missing from the header on line 1"),
      _ => bail!("column '{name}' appears twice in the header on line 1"),
    }
  };
  let value_columns =
    values.iter().map(|spec| column(&spec.columns[0])).collect::<anyhow::Result<Vec<_>>>()?;
  let key_columns = groupings
    .iter()
    .map(|spec| spec.columns.iter().map(|name| column(name)).collect::<anyhow::Result<Vec<_>>>())
    .collect::<anyhow::Result<Vec<_>>>()?;
  let count = count.map(|name| anyhow::Ok((name, column(name)?))).transpose()?;

  let mut numbers = vec![Vec::new(); values.len()];
  let mut keys = vec![Vec::new(); groupings.len()];
  let mut counts = count.map(|_| Vec::new());
  let mut lines = Vec::new();
  for record in reader.records() {
    let record = record
      .map_err(|error| anyhow!("line {}: {error}", error.position().map_or(0, Position::line)))?;
    let line = record.position().map_or(0, Position::line);
    lines.push(line);
    for ((column, &index), spec) in numbers.iter_mut().zip(&value_columns).zip(values) {
      let cell = record[index].trim();
      let number = cell.parse::<f64>().ok().filter(|number| number.is_finite());
      if number.is_none() && !cell.is_empty() {
        bail!("column '{}' on line {line}: '{cell}' is not a number", spec.columns[0]);
      }
      column.push(number);
    }
    for (column, indexes) in keys.iter_mut().zip(&key_columns) {
      column.push(indexes.iter().map(|&index| record[index].to_owned()).collect::<Vec<_>>());
    }
    if let (Some((name, index)), Some(counts)) = (count, &mut counts) {
      let cell = record[index].trim();
      counts.push(
        cell
          .parse()
          .map_err(|_| anyhow!("column '{name}' on line {line}: '{cell}' is not a sample count"))?,
      );
    }
  }

  if let Some(blank) = numbers.iter().position(|column| column.iter().all(Option::is_none)) {
    bail!(
      "column '{}': no usable row up to line {}; every row is blank or the file has none",
      values[blank].columns[0],
      lines.last().unwrap_or(&1)
    );
  }
  let repeat = keys.iter().find_map(|column| {
    let mut seen = HashSet::new();
    column.iter().position(|key| !seen.insert(key))
  });
  let single = !groupings.is_empty() && repeat.is_none();
  if let (Some((name, _)), false) = (count, single) {
    bail!(
      "column '{name}': --count needs a file with one row per group in every --by, and line {} \
       repeats a group",
      repeat.map_or(1, |row| lines[row])
    );
  }
  Ok(Rows { values: numbers, keys, counts, len: lines.len(), single })
}

/// The percentile `fraction` of ascending values, by linear interpolation between closest ranks.
fn quantile(sorted: &[f64], fraction: f64) -> f64 {
  let rank = (sorted.len() - 1) as f64 * fraction;
  let below = rank.floor() as usize;
  let above = (below + 1).min(sorted.len() - 1);
  sorted[below] + (sorted[above] - sorted[below]) * (rank - below as f64)
}

/// The plotted range of one value column and its bins.
pub(crate) struct Axis {
  pub lo: f64,
  pub hi: f64,
  pub log: bool,
}

impl Axis {
  fn of(sorted: &[f64]) -> Axis {
    let lo = quantile(sorted, RANGE_QUANTILES.0);
    let mut hi = quantile(sorted, RANGE_QUANTILES.1);
    let log = lo > 0.0 && hi / lo > LOG_RATIO;
    if hi <= lo {
      hi = lo + 1.0;
    }
    Axis { lo, hi, log }
  }

  fn scale(&self, value: f64) -> f64 {
    if self.log { value.log10() } else { value }
  }

  /// The position of `value` across the range, 0 at `lo` and 1 at `hi`.
  pub(crate) fn position(&self, value: f64) -> f64 {
    (self.scale(value) - self.scale(self.lo)) / (self.scale(self.hi) - self.scale(self.lo))
  }

  /// The lower edge of bin `index`; `BINS` gives the range's upper end.
  pub(crate) fn edge(&self, index: usize) -> f64 {
    let (low, high) = (self.scale(self.lo), self.scale(self.hi));
    let at = low + (high - low) * index as f64 / BINS as f64;
    if self.log { 10f64.powf(at) } else { at }
  }
}

/// One group's rows: their values ascending and where they fall on the axis.
pub(crate) struct Group {
  pub name: String,
  pub sorted: Vec<f64>,
  pub bins: [usize; BINS],
  pub below: usize,
  pub above: usize,
}

impl Group {
  fn new(name: String, mut sorted: Vec<f64>, axis: &Axis) -> Group {
    sorted.sort_by(f64::total_cmp);
    let mut group = Group { name, sorted, bins: [0; BINS], below: 0, above: 0 };
    for &value in &group.sorted {
      if value < axis.lo {
        group.below += 1;
      } else if value > axis.hi {
        group.above += 1;
      } else {
        group.bins[((BINS as f64 * axis.position(value)) as usize).min(BINS - 1)] += 1;
      }
    }
    group
  }

  pub(crate) fn len(&self) -> usize {
    self.sorted.len()
  }

  /// The part of the group's rows that `count` rows are.
  pub(crate) fn share(&self, count: usize) -> f64 {
    count as f64 / self.len() as f64
  }

  pub(crate) fn mean(&self) -> f64 {
    self.sorted.iter().sum::<f64>() / self.len() as f64
  }

  pub(crate) fn quantile(&self, fraction: f64) -> f64 {
    quantile(&self.sorted, fraction)
  }
}

/// One value column's figure: its axis, the total over all counted rows, and the groups of each split.
pub(crate) struct Distribution {
  pub axis: Axis,
  pub total: Group,
  /// Rows left out for a blank value.
  pub blank: usize,
  /// Per split, "no split" first and then each `--by`, the groups largest first.
  pub splits: Vec<Vec<Group>>,
}

/// The distribution of value column `value` under no split and under each grouping.
pub(crate) fn distribution(rows: &Rows, value: usize, words: Words) -> Distribution {
  let counted = rows.values[value]
    .iter()
    .enumerate()
    .filter_map(|(row, number)| number.map(|number| (row, number)))
    .collect::<Vec<_>>();
  let mut all = counted.iter().map(|&(_, number)| number).collect::<Vec<_>>();
  all.sort_by(f64::total_cmp);
  let axis = Axis::of(&all);
  let total = || Group::new(words.pick(ALL).to_owned(), all.clone(), &axis);
  let mut splits = vec![vec![total()]];
  splits.extend(rows.keys.iter().map(|keys| split(&counted, keys, &axis, words)));
  Distribution { total: total(), blank: rows.len - counted.len(), axis, splits }
}

/// The groups of one grouping, largest first, ties in order of first appearance.
fn split(counted: &[(usize, f64)], keys: &[Vec<String>], axis: &Axis, words: Words) -> Vec<Group> {
  let mut slots = HashMap::new();
  let mut members: Vec<(String, Vec<f64>)> = Vec::new();
  for &(row, number) in counted {
    let slot = *slots.entry(&keys[row]).or_insert_with(|| {
      members.push((words.key(&keys[row]), Vec::new()));
      members.len() - 1
    });
    members[slot].1.push(number);
  }
  members.sort_by_key(|(_, numbers)| Reverse(numbers.len()));
  if members.len() > MAX_GROUPS {
    let rest = members.split_off(MAX_GROUPS - 1);
    let name = words.others(rest.len());
    members.push((name, rest.into_iter().flat_map(|(_, numbers)| numbers).collect()));
  }
  members.into_iter().map(|(name, numbers)| Group::new(name, numbers, axis)).collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn rows(text: &str, by: &[&str], count: Option<&str>) -> anyhow::Result<Rows> {
    let by = by.iter().map(|argument| Spec::grouping(argument)).collect::<Vec<_>>();
    read_rows(text, &[Spec::value("v")], &by, count)
  }

  fn distribution_of(text: &str, by: &[&str]) -> Distribution {
    distribution(&rows(text, by, None).unwrap(), 0, Words::of(""))
  }

  #[test]
  fn counts_percentiles_and_bins_match_a_hand_derivation() {
    // Values 1..=5 under `a`, 11 under `b`, one blank. Sorted: 1 2 3 4 5 11.
    let found = distribution_of("\u{feff}v,g\n11,b\n3,a\n1,a\n,b\n5,a\n2,a\n4,a\n", &["g"]);
    assert_eq!((found.total.len(), found.blank), (6, 1));
    // Rank 5 * 0.5 = 2.5 lies between 3 and 4; rank 5 * 0.9 = 4.5 between 5 and 11.
    assert_eq!((found.total.quantile(0.5), found.total.quantile(0.9)), (3.5, 8.0));
    assert!((found.total.mean() - 26.0 / 6.0).abs() < 1e-12);
    // The range is q(.001) = 1.005 to q(.999) = 10.97, a ratio under 20, so the axis is linear.
    assert!((found.axis.lo - 1.005).abs() < 1e-9 && (found.axis.hi - 10.97).abs() < 1e-9);
    assert!(!found.axis.log);
    // 1 lies below the range and 11 above it. A bin is (10.97 - 1.005) / 50 = 0.1993 wide: 2 is in bin 4, 3 in
    // bin 10, 4 in bin 15, 5 in bin 20.
    assert_eq!((found.total.below, found.total.above), (1, 1));
    let filled = (0..BINS).filter(|&bin| found.total.bins[bin] > 0).collect::<Vec<_>>();
    assert_eq!(filled, [4, 10, 15, 20]);
    let by_g = found.splits[1].iter().map(|g| (g.name.as_str(), g.len(), g.quantile(0.5), g.above));
    assert_eq!(by_g.collect::<Vec<_>>(), [("a", 5, 3.0, 0), ("b", 1, 11.0, 1)]);
  }

  #[test]
  fn every_grouping_adds_up_to_the_total_and_each_histogram_accounts_for_every_row() {
    let mut text = "v,few,many\n".to_owned();
    for row in 0..400 {
      let value = if row % 13 == 0 { String::new() } else { (row * row % 977 + 1).to_string() };
      text.push_str(&format!("{value},f{},m{}\n", row % 3, row % 11));
    }
    let found = distribution_of(&text, &["few", "many", "few+many"]);
    assert!(found.axis.log);
    assert_eq!(found.total.len() + found.blank, 400);
    assert_eq!(
      found.splits.iter().map(Vec::len).collect::<Vec<_>>(),
      [1, 3, MAX_GROUPS, MAX_GROUPS]
    );
    assert_eq!(found.splits[2][MAX_GROUPS - 1].name, "4 others");
    for groups in &found.splits {
      assert_eq!(groups.iter().map(Group::len).sum::<usize>(), found.total.len());
      for group in groups {
        assert_eq!(group.bins.iter().sum::<usize>() + group.below + group.above, group.len());
      }
    }
  }

  #[test]
  fn each_refusal_names_the_column_and_the_line() {
    for (text, by, count, column, line) in [
      ("x,g\n1,a\n", "g", None, "'v'", "line 1"),
      ("v,v,g\n1,1,a\n", "g", None, "'v' appears twice", "line 1"),
      ("v,g\n1,a\n", "g+h", None, "'h'", "line 1"),
      ("v,g\n1,a\n", "g", Some("n"), "'n'", "line 1"),
      ("v,g\n1,a\n\"two\nlines\",b\n", "g", None, "'v'", "line 3"),
      ("v,g\nNaN,a\n", "g", None, "'v'", "line 2"),
      ("v,g\n", "g", None, "'v'", "line 1"),
      ("v,g\n,a\n,b\n", "g", None, "'v'", "line 3"),
      ("v,g,n\n1,a,3\n2,a,4\n", "g", Some("n"), "'n'", "line 3"),
      ("v,g,n\n1,a,many\n", "g", Some("n"), "'n'", "line 2"),
    ] {
      let refusal = rows(text, &[by], count).err().expect("the rows are refused").to_string();
      assert!(refusal.contains(column) && refusal.contains(line), "{column} {line}: {refusal}");
    }
  }
}
