//! The usage page's rows: the ledger's per-(source, model) rows folded into one page row per model, and each account
//! attributed to the card it counts under.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use charliebot_core::config::CharlieBotConfig;
use charliebot_services::RuntimeHooks;
use charliebot_services::usage::{
  SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS, UsageSource,
};
use serde_json::{Value, json};

use crate::count::Count;
use crate::ledger::{LedgerAccount, LedgerRow};
use crate::list_usd::{UsdFigure, UsdMap};
use crate::run_fields::{CHARLIE_BOT_SOURCE, backend_source};

/// One model's usage over every ledger part that names it. `accounts` ranks the (card · account) sub-rows by total,
/// and `segments` holds one entry per card the model ran on, in card order.
pub(crate) struct PageRow {
  pub model: String,
  pub calls: i64,
  pub in_fresh: Count,
  pub cache_write: Count,
  pub cache_read: Count,
  pub in_unsplit: Count,
  pub output: Count,
  pub total: Count,
  pub fallback_output: Count,
  /// The list-price figure of the row's requests in its window.
  pub usd: UsdFigure,
  pub accounts: Vec<PageAccount>,
  pub segments: Vec<Segment>,
  pub window: String,
}

pub(crate) struct PageAccount {
  pub name: String,
  pub calls: i64,
  pub output: Count,
  pub total: Count,
}

pub(crate) struct Segment {
  /// The card's position from 1, in card order.
  pub slot: usize,
  pub tally: Tally,
}

impl PageRow {
  /// The row as the page's payload and the template context carry it: the keys in the row's field order.
  pub fn to_json(&self) -> Value {
    json!({
      "model": self.model,
      "calls": self.calls,
      "in_fresh": count_json(self.in_fresh),
      (SNAPSHOT_CACHE_WRITE_TOKENS): count_json(self.cache_write),
      (SNAPSHOT_CACHE_READ_TOKENS): count_json(self.cache_read),
      "in_unsplit": count_json(self.in_unsplit),
      "output": count_json(self.output),
      "total": count_json(self.total),
      "fallback_output": count_json(self.fallback_output),
      "accounts": self.accounts.iter().map(PageAccount::to_json).collect::<Vec<_>>(),
      "segments": self.segments.iter().map(Segment::to_json).collect::<Vec<_>>(),
      "window": self.window,
    })
  }
}

impl PageAccount {
  fn to_json(&self) -> Value {
    json!({"name": self.name, "calls": self.calls, "output": count_json(self.output), "total": count_json(self.total)})
  }
}

impl Segment {
  fn to_json(&self) -> Value {
    json!({
      "slot": self.slot,
      "calls": self.tally.calls,
      "in_fresh": count_json(self.tally.in_fresh),
      (SNAPSHOT_CACHE_WRITE_TOKENS): count_json(self.tally.cache_write),
      (SNAPSHOT_CACHE_READ_TOKENS): count_json(self.tally.cache_read),
      "in_unsplit": count_json(self.tally.in_unsplit),
      "output": count_json(self.tally.output),
      "total": count_json(self.tally.total),
    })
  }
}

/// The token sums of one account, one card, or one page row's share of either.
#[derive(Default)]
pub(crate) struct Tally {
  pub calls: i64,
  pub in_fresh: Count,
  pub cache_write: Count,
  pub cache_read: Count,
  pub in_unsplit: Count,
  pub output: Count,
  pub total: Count,
}

impl Tally {
  fn add(&mut self, account: &LedgerAccount) -> anyhow::Result<()> {
    self.calls += account.calls;
    self.in_fresh = self.in_fresh.add(account.in_fresh, "page tally in-fresh")?;
    self.cache_write = self.cache_write.add(account.cache_write, "page tally cache-write")?;
    self.cache_read = self.cache_read.add(account.cache_read, "page tally cache-read")?;
    self.in_unsplit = self.in_unsplit.add(account.in_unsplit, "page tally in-unsplit")?;
    self.output = self.output.add(account.output, "page tally output")?;
    self.total = self.total.add(account.total, "page tally total")?;
    Ok(())
  }
}

/// The page rows, ranked by output then model. Rows group on the casefolded model leaf, so a
/// spelling one source gives a model merges with the others. Versions stay apart. The output ranking is the one the
/// page's hero, charts and both tables share.
pub(crate) fn merge(
  rows: &[LedgerRow],
  usd: &UsdMap,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  cards: &[&UsageSource],
) -> anyhow::Result<Vec<PageRow>> {
  let mut groups: BTreeMap<String, Vec<&LedgerRow>> = BTreeMap::new();
  for row in rows {
    groups.entry(canonical_model(&row.model)).or_default().push(row);
  }
  let mut merged = groups
    .values()
    .map(|parts| merge_group(parts, usd, config, registry, cards))
    .collect::<anyhow::Result<Vec<_>>>()?;
  merged.sort_by(|left, right| {
    right.output.compare(left.output).then_with(|| left.model.cmp(&right.model))
  });
  Ok(merged)
}

fn merge_group(
  parts: &[&LedgerRow],
  usd: &UsdMap,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
  cards: &[&UsageSource],
) -> anyhow::Result<PageRow> {
  let mut accounts: BTreeMap<(String, String, bool), Tally> = BTreeMap::new();
  let mut card_tallies: BTreeMap<String, Tally> = BTreeMap::new();
  for part in parts {
    for account in &part.accounts {
      let (source, fallback) = account_source(part, &account.name, config, registry)?;
      accounts.entry((source.clone(), account.name.clone(), fallback)).or_default().add(account)?;
      card_tallies.entry(source).or_default().add(account)?;
    }
  }
  let mut ranked: Vec<((String, String, bool), Tally)> = accounts.into_iter().collect();
  ranked.sort_by(|(left_key, left), (right_key, right)| {
    right.total.compare(left.total).then_with(|| left_key.cmp(right_key))
  });
  let segments = cards
    .iter()
    .enumerate()
    .filter_map(|(index, card)| {
      card_tallies.remove(card.name).map(|tally| Segment { slot: index + 1, tally })
    })
    .collect();
  let first = parts
    .iter()
    .map(|part| part.first.as_str())
    .filter(|stamp| !stamp.is_empty())
    .min()
    .unwrap_or("");
  let last = parts
    .iter()
    .map(|part| part.last.as_str())
    .filter(|stamp| !stamp.is_empty())
    .max()
    .unwrap_or("");
  let spelling = first_max_by(parts, |part| part.total).expect("a group holds at least one part");
  Ok(PageRow {
    model: model_leaf(&spelling.model).to_string(),
    calls: parts.iter().map(|part| part.calls).sum(),
    in_fresh: sum_counts(parts.iter().map(|part| &part.in_fresh), "page row in-fresh")?,
    cache_write: sum_counts(parts.iter().map(|part| &part.cache_write), "page row cache-write")?,
    cache_read: sum_counts(parts.iter().map(|part| &part.cache_read), "page row cache-read")?,
    in_unsplit: sum_counts(parts.iter().map(|part| &part.in_unsplit), "page row in-unsplit")?,
    output: sum_counts(parts.iter().map(|part| &part.output), "page row output")?,
    total: sum_counts(parts.iter().map(|part| &part.total), "page row total")?,
    fallback_output: sum_counts(
      parts.iter().map(|part| &part.fallback_output),
      "page row fallback output",
    )?,
    usd: sum_usd(parts, usd)?,
    accounts: ranked
      .into_iter()
      .map(|((source, name, fallback), tally)| PageAccount {
        name: format!("{source} · {name}{}", if fallback { " (fallback)" } else { "" }),
        calls: tally.calls,
        output: tally.output,
        total: tally.total,
      })
      .collect(),
    segments,
    window: if first.is_empty() && last.is_empty() {
      String::new()
    } else {
      format!("{first} → {last}")
    },
  })
}

/// The list-price figure of a group's requests: the sum over every account of every part, or the first error.
fn sum_usd(parts: &[&LedgerRow], usd: &UsdMap) -> anyhow::Result<UsdFigure> {
  let mut total: UsdFigure = Ok(0.0);
  for part in parts {
    for account in &part.accounts {
      let Some(figure) = usd.figure(&part.source, &part.model, &account.name) else {
        anyhow::bail!(
          "no list-price figure for {} · {} · {}",
          part.source,
          part.model,
          account.name
        );
      };
      total = match (total, figure) {
        (Ok(sum), Ok(usd)) => Ok(sum + usd),
        (Ok(_), Err(error)) => Err(error.clone()),
        (Err(error), _) => Err(error),
      };
    }
  }
  Ok(total)
}

/// The card name an account counts under, and whether it is a fallback. A row of another source
/// keeps its own source. A charlie-bot row's account is a backend id, which attributes to the CLI that ran the call.
/// That CLI's card marks the account a fallback unless the card reads only CharlieBot's own logs.
pub(crate) fn account_source(
  row: &LedgerRow,
  account: &str,
  config: &CharlieBotConfig,
  registry: &RuntimeHooks,
) -> anyhow::Result<(String, bool)> {
  if row.source != CHARLIE_BOT_SOURCE {
    return Ok((row.source.clone(), false));
  }
  let source = backend_page_source(account, config, registry)?;
  Ok((source.name.to_string(), !source.run_logs_only))
}

/// `backend_page_source`: the usage source one charlie-bot account id counts under. An id with no source is an error,
/// so a backend with no collection rule never lands under a wrong CLI.
pub(crate) fn backend_page_source<'a>(
  backend: &str,
  config: &CharlieBotConfig,
  registry: &'a RuntimeHooks,
) -> anyhow::Result<&'a UsageSource> {
  backend_source(backend, config, registry)?.ok_or_else(|| {
    anyhow::anyhow!(
      "{backend}: neither a registered backend type nor a known type prefix has a usage source"
    )
  })
}

/// The last `/` segment minus a trailing ` (provider)` suffix, with its case kept.
pub(crate) fn model_leaf(model: &str) -> &str {
  let leaf = model.rsplit('/').next().expect("rsplit yields at least one piece");
  let Some(inner) = leaf.strip_suffix(')') else {
    return leaf;
  };
  let Some(open) = inner.rfind('(') else {
    return leaf;
  };
  if inner[open + 1..].contains(')') {
    return leaf;
  }
  leaf[..open].trim_end()
}

/// The name a model's rows group on: the model leaf's full case fold. The fold covers Unicode's `CaseFolding`
/// table, so names whose letters the upper-then-lower round trip spells differently
/// (`ı` stays itself, `ẞ` folds to `ss`) group on their folded spelling.
pub(crate) fn canonical_model(model: &str) -> String {
  caseless::default_case_fold_str(model_leaf(model))
}

/// A count in K, M or B with at most two decimals (`1.23M`, `456K`), else the count with comma groups.
pub(crate) fn compact(count: Count) -> String {
  let value = count.as_f64();
  for (cut, suffix) in [(1e9, "B"), (1e6, "M"), (1e3, "K")] {
    if value.abs() >= cut {
      let text = format!("{:.2}", value / cut);
      return format!("{}{suffix}", text.trim_end_matches('0').trim_end_matches('.'));
    }
  }
  group_thousands(count)
}

/// The grouped digits of the count's integer part: the value truncates toward zero, then the digits go in groups of
/// three, with a leading minus for a negative value.
pub(crate) fn group_thousands(value: Count) -> String {
  let whole = match value {
    Count::Int(number) => number,
    Count::Real(number) => number as i64,
  };
  let digits = whole.unsigned_abs().to_string();
  let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
  let indexed_digits = digits.chars().enumerate();
  for (index, digit) in indexed_digits {
    if index > 0 && (digits.len() - index).is_multiple_of(3) {
      grouped.push(',');
    }
    grouped.push(digit);
  }
  if whole < 0 { format!("-{grouped}") } else { grouped }
}

/// The count as a JSON number keeping its variant: an integer stays an integer, a real prints with its decimal
/// point.
pub(crate) fn count_json(count: Count) -> Value {
  match count {
    Count::Int(number) => json!(number),
    Count::Real(number) => json!(number),
  }
}

/// The sum of the counts.
pub(crate) fn sum_counts<'a>(
  items: impl Iterator<Item = &'a Count>,
  label: &'static str,
) -> anyhow::Result<Count> {
  let mut sum = Count::Int(0);
  for item in items {
    sum = sum.add(*item, label)?;
  }
  Ok(sum)
}

/// The first item of the largest key, so a tie keeps the earlier item.
pub(crate) fn first_max_by<T>(items: &[T], key: impl Fn(&T) -> Count) -> Option<&T> {
  items.iter().reduce(
    |best, item| if key(item).compare(key(best)) == Ordering::Greater { item } else { best },
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn compact_counts_in_the_largest_unit_with_two_decimals() {
    let cases: [(Count, &str); 8] = [
      (Count::Int(999), "999"),
      (Count::Int(1_000), "1K"),
      (Count::Int(1_500), "1.5K"),
      (Count::Int(456_000), "456K"),
      (Count::Int(1_000_000), "1M"),
      (Count::Int(1_234_567), "1.23M"),
      (Count::Int(2_000_000_000), "2B"),
      (Count::Real(1_500.5), "1.5K"),
    ];
    for (count, expected) in cases {
      assert_eq!(compact(count), expected, "compact({count:?})");
    }
  }

  #[test]
  fn group_thousands_puts_commas_between_digit_groups() {
    assert_eq!(group_thousands(Count::Int(1_234_567)), "1,234,567");
    assert_eq!(group_thousands(Count::Int(999)), "999");
    assert_eq!(group_thousands(Count::Int(-1_234)), "-1,234");
    assert_eq!(group_thousands(Count::Real(-1_500.5)), "-1,500");
  }

  #[test]
  fn canonical_model_casefolds_the_leaf() {
    assert_eq!(canonical_model("zai-org/GLM-5.3-Flash"), "glm-5.3-flash");
    assert_eq!(canonical_model("Kimi-K3 (amd-kimi-k3)"), "kimi-k3");
    assert_eq!(canonical_model("a/b/ß-Model"), "ss-model");
    assert_eq!(canonical_model("ẞ-Model"), "ss-model");
    assert_eq!(canonical_model("ı-Model"), "ı-model");
    assert_eq!(canonical_model("ST-Model"), canonical_model("ﬅ-Model"));
  }

  #[test]
  fn model_leaf_drops_the_path_and_the_provider_suffix() {
    assert_eq!(model_leaf("zai-org/GLM-5.3-Flash"), "GLM-5.3-Flash");
    assert_eq!(model_leaf("Kimi-K3 (amd-kimi-k3)"), "Kimi-K3");
    assert_eq!(model_leaf("a (b) (c)"), "a (b)");
    assert_eq!(model_leaf("claude-fable-5-1"), "claude-fable-5-1");
  }

  #[test]
  fn first_max_by_keeps_the_earlier_of_equal_keys() {
    let items = [("a", 5), ("b", 5), ("c", 1)];
    assert_eq!(first_max_by(&items, |item| Count::Int(item.1)).map(|item| item.0), Some("a"));
  }
}
