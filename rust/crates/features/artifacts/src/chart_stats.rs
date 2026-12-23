//! The numbers behind `charliebot artifact chart`: the rows file, its refusals, the groups of each grouping, their
//! percentiles and their histogram bins. No HTML is written here.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, anyhow, bail};
use csv::{Position, Reader};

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
  let column = |name: &str| -> anyhow::Result<usize> {
    let mut found = header.iter().enumerate().filter(|(_, cell)| *cell == name);
    let (index, _) = found
      .next()
      .ok_or_else(|| anyhow!("column '{name}' is missing from the header on line 1"))?;
    if found.next().is_some() {
      bail!("column '{name}' appears twice in the header on line 1");
    }
    Ok(index)
  };
  let value_columns =
    values.iter().map(|spec| column(&spec.columns[0])).collect::<anyhow::Result<Vec<_>>>()?;
  let key_columns = groupings
    .iter()
    .map(|spec| spec.columns.iter().map(|name| column(name)).collect::<anyhow::Result<Vec<_>>>())
    .collect::<anyhow::Result<Vec<_>>>()?;
  let count_column = count.map(column).transpose()?;

  let mut rows = Rows {
    values: vec![Vec::new(); values.len()],
    keys: vec![Vec::new(); groupings.len()],
    counts: count_column.map(|_| Vec::new()),
    len: 0,
    single: false,
  };
  let mut lines = Vec::new();
  for record in reader.records() {
    let record = record.map_err(|error| {
      let line = error.position().map_or(0, Position::line);
      anyhow!("line {line}: {error}")
    })?;
    let line = record.position().map_or(0, Position::line);
    lines.push(line);
    rows.len += 1;
    for (slot, (&index, spec)) in value_columns.iter().zip(values).enumerate() {
      let cell = record[index].trim();
      let number = if cell.is_empty() {
        None
      } else {
        let number = cell.parse::<f64>().ok().filter(|number| number.is_finite());
        Some(number.ok_or_else(|| {
          anyhow!("column '{}' on line {line}: '{cell}' is not a number", spec.columns[0])
        })?)
      };
      rows.values[slot].push(number);
    }
    for (slot, indexes) in key_columns.iter().enumerate() {
      rows.keys[slot].push(indexes.iter().map(|&index| record[index].to_owned()).collect());
    }
    if let (Some(index), Some(counts)) = (count_column, rows.counts.as_mut()) {
      let cell = record[index].trim();
      counts.push(cell.parse().map_err(|_| {
        anyhow!(
          "column '{}' on line {line}: '{cell}' is not a sample count",
          count.unwrap_or_default()
        )
      })?);
    }
  }

  let last_line = lines.last().copied().unwrap_or(1);
  for (spec, numbers) in values.iter().zip(&rows.values) {
    if numbers.iter().all(Option::is_none) {
      bail!(
        "column '{}': no usable row up to line {last_line}; every row is blank or the file has none",
        spec.columns[0]
      );
    }
  }
  let repeats = rows.keys.iter().find_map(|keys| {
    let mut seen = HashSet::new();
    keys.iter().position(|key| !seen.insert(key))
  });
  rows.single = !groupings.is_empty() && repeats.is_none();
  if let Some(name) = count
    && !rows.single
  {
    let line = repeats.map_or(1, |row| lines[row]);
    bail!(
      "column '{name}': --count needs a file with one row per group in every --by, and line {line} \
       repeats a group"
    );
  }
  Ok(rows)
}

/// The percentile `fraction` of ascending values, by linear interpolation between closest ranks.
pub(crate) fn quantile(sorted: &[f64], fraction: f64) -> f64 {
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

/// Which rows a group holds. The words for it belong to the page.
#[derive(Debug, PartialEq)]
pub(crate) enum GroupName {
  /// The grouping's cells.
  Key(Vec<String>),
  /// Every counted row, under no split.
  All,
  /// The smallest groups folded together, with their number.
  Others(usize),
}

/// One group's rows: their values ascending and where they fall on the axis.
pub(crate) struct Group {
  pub name: GroupName,
  pub sorted: Vec<f64>,
  pub bins: [usize; BINS],
  pub below: usize,
  pub above: usize,
}

impl Group {
  fn new(name: GroupName, mut sorted: Vec<f64>, axis: &Axis) -> Group {
    sorted.sort_by(f64::total_cmp);
    let mut group = Group { name, sorted: Vec::new(), bins: [0; BINS], below: 0, above: 0 };
    for &value in &sorted {
      if value < axis.lo {
        group.below += 1;
      } else if value > axis.hi {
        group.above += 1;
      } else {
        group.bins[((BINS as f64 * axis.position(value)) as usize).min(BINS - 1)] += 1;
      }
    }
    group.sorted = sorted;
    group
  }

  pub(crate) fn len(&self) -> usize {
    self.sorted.len()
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
pub(crate) fn distribution(rows: &Rows, value: usize) -> Distribution {
  let counted = rows.values[value]
    .iter()
    .enumerate()
    .filter_map(|(row, number)| number.map(|number| (row, number)))
    .collect::<Vec<_>>();
  let mut all = counted.iter().map(|&(_, number)| number).collect::<Vec<_>>();
  all.sort_by(f64::total_cmp);
  let axis = Axis::of(&all);
  let mut splits = vec![vec![Group::new(GroupName::All, all.clone(), &axis)]];
  splits.extend(rows.keys.iter().map(|keys| split(&counted, keys, &axis)));
  Distribution {
    total: Group::new(GroupName::All, all, &axis),
    blank: rows.len - counted.len(),
    axis,
    splits,
  }
}

/// The groups of one grouping, largest first, ties in order of first appearance.
fn split(counted: &[(usize, f64)], keys: &[Vec<String>], axis: &Axis) -> Vec<Group> {
  let mut slots: HashMap<&[String], usize> = HashMap::new();
  let mut members: Vec<(Vec<String>, Vec<f64>)> = Vec::new();
  for &(row, number) in counted {
    let slot = *slots.entry(keys[row].as_slice()).or_insert_with(|| {
      members.push((keys[row].clone(), Vec::new()));
      members.len() - 1
    });
    members[slot].1.push(number);
  }
  members.sort_by_key(|(_, numbers)| Reverse(numbers.len()));
  let others = (members.len() > MAX_GROUPS).then(|| members.split_off(MAX_GROUPS - 1));
  let mut groups = members
    .into_iter()
    .map(|(key, numbers)| Group::new(GroupName::Key(key), numbers, axis))
    .collect::<Vec<_>>();
  if let Some(rest) = others {
    let name = GroupName::Others(rest.len());
    let numbers = rest.into_iter().flat_map(|(_, numbers)| numbers).collect();
    groups.push(Group::new(name, numbers, axis));
  }
  groups
}

#[cfg(test)]
mod tests {
  use super::*;

  fn specs(arguments: &[&str], parse: fn(&str) -> Spec) -> Vec<Spec> {
    arguments.iter().map(|argument| parse(argument)).collect()
  }

  fn rows(text: &str, by: &[&str], count: Option<&str>) -> anyhow::Result<Rows> {
    read_rows(text, &specs(&["v"], Spec::value), &specs(by, Spec::grouping), count)
  }

  #[test]
  fn counts_percentiles_and_bins_match_a_hand_derivation() {
    // Values 1..=5 under `a`, 11 under `b`, one blank. Sorted: 1 2 3 4 5 11.
    let text = "v,g\n3,a\n1,a\n11,b\n,b\n5,a\n2,a\n4,a\n";
    let found = distribution(&rows(text, &["g"], None).unwrap(), 0);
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
    let by_g = &found.splits[1];
    assert_eq!(by_g[0].name, GroupName::Key(vec!["a".to_owned()]));
    assert_eq!((by_g[0].len(), by_g[0].quantile(0.5), by_g[0].below), (5, 3.0, 1));
    assert_eq!((by_g[1].len(), by_g[1].quantile(0.5), by_g[1].above), (1, 11.0, 1));
  }

  #[test]
  fn every_grouping_adds_up_to_the_total_and_each_histogram_accounts_for_every_row() {
    let mut text = "v,few,many\n".to_owned();
    for row in 0..400 {
      let value = if row % 13 == 0 { String::new() } else { (row * row % 977 + 1).to_string() };
      text.push_str(&format!("{value},f{},m{}\n", row % 3, row % 11));
    }
    let found = distribution(&rows(&text, &["few", "many", "few+many"], None).unwrap(), 0);
    assert_eq!(found.total.len() + found.blank, 400);
    assert_eq!(found.splits.len(), 4);
    assert_eq!(found.splits[2].len(), MAX_GROUPS);
    assert_eq!(found.splits[2][MAX_GROUPS - 1].name, GroupName::Others(4));
    for groups in &found.splits {
      assert_eq!(groups.iter().map(Group::len).sum::<usize>(), found.total.len());
      for group in groups {
        assert_eq!(group.bins.iter().sum::<usize>() + group.below + group.above, group.len());
      }
    }
  }

  #[test]
  fn each_refusal_names_the_column_and_the_line() {
    let refusal = |text: &str, by: &[&str], count: Option<&str>| {
      rows(text, by, count).err().expect("the rows are refused").to_string()
    };
    for (found, column, line) in [
      (refusal("x,g\n1,a\n", &["g"], None), "'v'", "line 1"),
      (refusal("v,g\n1,a\n", &["g+h"], None), "'h'", "line 1"),
      (refusal("v,g\n1,a\n", &["g"], Some("n")), "'n'", "line 1"),
      (refusal("v,g\n1,a\n\"two\nlines\",b\n", &["g"], None), "'v'", "line 3"),
      (refusal("v,g\nNaN,a\n", &["g"], None), "'v'", "line 2"),
      (refusal("v,g\n", &["g"], None), "'v'", "line 1"),
      (refusal("v,g\n,a\n,b\n", &["g"], None), "'v'", "line 3"),
      (refusal("v,g,n\n1,a,3\n2,a,4\n", &["g"], Some("n")), "'n'", "line 3"),
      (refusal("v,g,n\n1,a,many\n", &["g"], Some("n")), "'n'", "line 2"),
    ] {
      assert!(found.contains(column) && found.contains(line), "{column} {line}: {found}");
    }
  }
}
