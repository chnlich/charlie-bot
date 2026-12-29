//! The fixed words of an `artifact chart` figure, in the report's language: Chinese when the population text holds
//! Chinese characters, and English otherwise.

use charliebot_core::str_methods::group_thousands;

/// A group with fewer rows says that it has few rows.
const FEW_ROWS: u64 = 30;

/// One fixed text, in Chinese and in English.
pub(crate) type Text = (&'static str, &'static str);

pub(crate) const ALL: Text = ("全部", "All");
pub(crate) const TOTAL: Text = ("合计", "Total");
pub(crate) const SCOPE: Text = ("范围", "Rows");
pub(crate) const SAMPLE_COUNT: Text = ("样本数", "n");
pub(crate) const SHARE: Text = ("占全部", "share");
pub(crate) const MEAN: Text = ("均值", "mean");
pub(crate) const MAX: Text = ("最大", "max");
pub(crate) const NO_SPLIT: Text = ("不分组", "No split");
pub(crate) const HISTOGRAM: Text = ("直方图", "Histogram");
pub(crate) const CUMULATIVE: Text = ("累计分布", "Cumulative");
pub(crate) const COMPARE_GROUPS: Text = ("各组对比", "Compare groups");
pub(crate) const GROUP_BY: Text = ("分组", "Group by");
pub(crate) const VIEW: Text = ("看法", "View");
pub(crate) const VALUE: Text = ("数值", "Value");
pub(crate) const WHAT_COUNTS: Text = ("算的是哪部分", "What this counts");
pub(crate) const COLON: Text = ("：", ": ");
pub(crate) const FACT: Text = ("事实", "Fact");
pub(crate) const LOG_AXIS: Text = ("，对数横轴", ", log axis");
pub(crate) const BIN_SHARE: Text = ("落在每一格里的占比", "Share of rows per bin");
pub(crate) const BIN_SHARE_PER_GROUP: Text = (
  "落在每一格里的占比，每组各自合计100%，纵轴相同",
  "Share of rows per bin; each group adds up to 100%, same vertical scale",
);
pub(crate) const SHARE_AT_OR_BELOW: Text = ("不超过横轴数值的占比", "Share at or below the value");

#[derive(Clone, Copy)]
pub(crate) struct Words {
  zh: bool,
}

impl Words {
  pub(crate) fn of(population: &str) -> Words {
    Words { zh: population.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) }
  }

  pub(crate) fn pick(self, (zh, en): Text) -> &'static str {
    if self.zh { zh } else { en }
  }

  /// A group's cells as one name.
  pub(crate) fn key(self, cells: &[String]) -> String {
    cells
      .iter()
      .map(|cell| if cell.is_empty() { self.pick(("（空）", "(blank)")) } else { cell })
      .collect::<Vec<_>>()
      .join(" · ")
  }

  /// The name of the smallest groups folded together, `count` of them.
  pub(crate) fn others(self, count: usize) -> String {
    if self.zh { format!("其他{count}组") } else { format!("{count} others") }
  }

  /// The note after a group of `rows` rows, empty from `FEW_ROWS` on.
  pub(crate) fn few(self, rows: u64) -> &'static str {
    if rows < FEW_ROWS {
      self.pick((" · 样本少，只看大概", " · few rows, read loosely"))
    } else {
      ""
    }
  }

  /// The count text of a figure that draws `drawn` of the file's rows, one per group.
  pub(crate) fn single_count(self, drawn: usize, samples: Option<u64>, file: usize) -> String {
    let samples = samples.map(group_thousands);
    let blank = (file > drawn).then(|| group_thousands(file - drawn));
    let [groups, file] = [drawn, file].map(group_thousands);
    if self.zh {
      let samples =
        samples.map_or("数据里没有样本数".to_owned(), |n| format!("由{n}个样本算出"));
      let left = blank.map_or(String::new(), |n| format!("，其中{n}行没有数值、没有画"));
      return format!("这张图比较{groups}组，每组一个数，{samples}；数据共{file}行{left}。");
    }
    let samples =
      samples.map_or("the data gives no sample count".to_owned(), |n| format!("from {n} samples"));
    let left = blank.map_or(String::new(), |n| format!("; {n} have no value and are not drawn"));
    format!(
      "This figure compares {groups} groups, one number each, {samples}, of {file} rows in the data{left}."
    )
  }

  /// The count text of a figure with several rows per group. `split` holds the number of groups and their sum.
  pub(crate) fn rows_count(
    self,
    counted: usize,
    blank: usize,
    below: usize,
    above: usize,
    split: Option<(usize, usize)>,
  ) -> String {
    let split = split.map(|(groups, sum)| (groups, group_thousands(sum)));
    let left_out = (blank > 0).then(|| group_thousands(blank));
    let [counted, file, below, above] =
      [counted, counted + blank, below, above].map(group_thousands);
    if self.zh {
      let groups =
        split.map_or(String::new(), |(n, sum)| format!("，分成{n}组，各组相加等于{sum}"));
      let left = left_out.map_or(String::new(), |n| format!("，其中{n}条没有数值、没有算入"));
      return format!(
        "这张图算了{counted}条{groups}；数据共{file}条{left}。太小的{below}条和太大的{above}条画不进图，占比和表里都算了。"
      );
    }
    let groups =
      split.map_or(String::new(), |(n, sum)| format!(" in {n} groups that add up to {sum}"));
    let left = left_out.map_or(String::new(), |n| format!("; {n} have no value and are left out"));
    format!(
      "This figure counts {counted} rows{groups}, of {file} in the data{left}. {below} rows below and {above} \
       above the plotted range count in the shares and the table."
    )
  }
}
