//! The fixed words of an `artifact chart` figure, in the report's language: Chinese when the population text holds
//! Chinese characters, and English otherwise.

use crate::chart_stats::{Group, GroupName};

/// A group with fewer rows says that it has few rows.
const FEW_ROWS: u64 = 30;

/// The numbers of the count text of a figure drawn from several rows per group, already formatted.
pub(crate) struct RowsCount<'a> {
  pub counted: &'a str,
  /// The number of groups and their sum, under a split.
  pub split: Option<(usize, &'a str)>,
  pub file: &'a str,
  /// The rows left out for a blank value, when there are any.
  pub blank: Option<&'a str>,
  pub below: &'a str,
  pub above: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) struct Words {
  zh: bool,
}

impl Words {
  pub(crate) fn of(population: &str) -> Words {
    Words { zh: population.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) }
  }

  fn pick(self, zh: &'static str, en: &'static str) -> &'static str {
    if self.zh { zh } else { en }
  }

  /// A group's cells as one name.
  pub(crate) fn key(self, cells: &[String]) -> String {
    cells
      .iter()
      .map(|cell| if cell.is_empty() { self.pick("（空）", "(blank)") } else { cell })
      .collect::<Vec<_>>()
      .join(" · ")
  }

  pub(crate) fn name(self, group: &Group) -> String {
    match &group.name {
      GroupName::Key(cells) => self.key(cells),
      GroupName::All => self.all().to_owned(),
      GroupName::Others(count) if self.zh => format!("其他{count}组"),
      GroupName::Others(count) => format!("{count} others"),
    }
  }

  /// The note after a group of `rows` rows, empty from `FEW_ROWS` on.
  pub(crate) fn few(self, rows: u64) -> &'static str {
    if rows < FEW_ROWS {
      self.pick(" · 样本少，只看大概", " · few rows, read loosely")
    } else {
      ""
    }
  }

  pub(crate) fn all(self) -> &'static str {
    self.pick("全部", "All")
  }

  pub(crate) fn total(self) -> &'static str {
    self.pick("合计", "Total")
  }

  pub(crate) fn scope(self) -> &'static str {
    self.pick("范围", "Rows")
  }

  pub(crate) fn sample_count(self) -> &'static str {
    self.pick("样本数", "n")
  }

  pub(crate) fn share(self) -> &'static str {
    self.pick("占全部", "share")
  }

  pub(crate) fn mean(self) -> &'static str {
    self.pick("均值", "mean")
  }

  pub(crate) fn max(self) -> &'static str {
    self.pick("最大", "max")
  }

  pub(crate) fn no_split(self) -> &'static str {
    self.pick("不分组", "No split")
  }

  pub(crate) fn histogram(self) -> &'static str {
    self.pick("直方图", "Histogram")
  }

  /// The view buttons: histogram, cumulative distribution, compare groups.
  pub(crate) fn views(self) -> [&'static str; 3] {
    [self.histogram(), self.pick("累计分布", "Cumulative"), self.pick("各组对比", "Compare groups")]
  }

  pub(crate) fn group_by(self) -> &'static str {
    self.pick("分组", "Group by")
  }

  pub(crate) fn view(self) -> &'static str {
    self.pick("看法", "View")
  }

  pub(crate) fn value(self) -> &'static str {
    self.pick("数值", "Value")
  }

  pub(crate) fn what_counts(self) -> &'static str {
    self.pick("算的是哪部分", "What this counts")
  }

  pub(crate) fn colon(self) -> &'static str {
    self.pick("：", ": ")
  }

  pub(crate) fn fact(self) -> &'static str {
    self.pick("事实", "Fact")
  }

  pub(crate) fn log_axis(self) -> &'static str {
    self.pick("，对数横轴", ", log axis")
  }

  /// The heading of the histogram view, over one group or several.
  pub(crate) fn bin_share(self, many: bool) -> &'static str {
    if many {
      self.pick(
        "落在每一格里的占比，每组各自合计100%，纵轴相同",
        "Share of rows per bin; each group adds up to 100%, same vertical scale",
      )
    } else {
      self.pick("落在每一格里的占比", "Share of rows per bin")
    }
  }

  pub(crate) fn share_at_or_below(self) -> &'static str {
    self.pick("不超过横轴数值的占比", "Share at or below the value")
  }

  /// The count text of a figure with one row per group.
  pub(crate) fn single_count(
    self,
    groups: &str,
    samples: Option<&str>,
    file: &str,
    blank: Option<&str>,
  ) -> String {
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

  /// The count text of a figure with several rows per group.
  pub(crate) fn rows_count(self, count: &RowsCount<'_>) -> String {
    let RowsCount { counted, split, file, blank, below, above } = count;
    if self.zh {
      let groups =
        split.map_or(String::new(), |(n, sum)| format!("，分成{n}组，各组相加等于{sum}"));
      let left = blank.map_or(String::new(), |n| format!("，其中{n}条没有数值、没有算入"));
      return format!(
        "这张图算了{counted}条{groups}；数据共{file}条{left}。太小的{below}条和太大的{above}条画不进图，占比和表里都算了。"
      );
    }
    let groups =
      split.map_or(String::new(), |(n, sum)| format!(" in {n} groups that add up to {sum}"));
    let left = blank.map_or(String::new(), |n| format!("; {n} have no value and are left out"));
    format!(
      "This figure counts {counted} rows{groups}, of {file} in the data{left}. {below} rows below and {above} \
       above the plotted range count in the shares and the table."
    )
  }
}
