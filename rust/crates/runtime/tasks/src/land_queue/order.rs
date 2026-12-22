//! The names and order of landing-queue entries.

use std::cmp::Ordering;

use anyhow::Context as _;
use time::OffsetDateTime;

use super::beat::Beat;

/// The prefix of every waiting entry's ref.
pub const ENTRY_PREFIX: &str = "refs/land-queue/";

/// One waiting entry's order: a repair goes ahead of every waiting entry, and an ordinary entry is ordered by its time.
/// Repairs with the same reserved time are ordered by PR number, then owner key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueOrder {
  Front,
  Timed(u64),
}

/// An entry's priority. `Front` sorts before `Timed`; a live turn holder is placed ahead of both in `QueueView`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EntryPriority {
  Front,
  Timed,
}

/// One waiting entry's name: its priority, order time in milliseconds, PR, and owner key, which is a session's token
/// or a merge's owner id as it is. Timed entries order by time, then the lower PR number, then the owner key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryName {
  priority: EntryPriority,
  pub order_ms: u64,
  pub pr: u64,
  pub owner: String,
}

impl EntryName {
  pub fn new(order_ms: u64, pr: u64, owner: &str) -> Self {
    let priority = if order_ms == 0 { EntryPriority::Front } else { EntryPriority::Timed };
    Self { priority, order_ms, pr, owner: owner.to_string() }
  }

  pub fn from_order(order: QueueOrder, pr: u64, owner: &str) -> Self {
    let (priority, order_ms) = match order {
      QueueOrder::Front => (EntryPriority::Front, 0),
      QueueOrder::Timed(order_ms) => {
        (if order_ms == 0 { EntryPriority::Front } else { EntryPriority::Timed }, order_ms)
      }
    };
    Self { priority, order_ms, pr, owner: owner.to_string() }
  }

  pub fn is_front(&self) -> bool {
    self.priority == EntryPriority::Front
  }

  pub fn refname(&self) -> String {
    format!("{ENTRY_PREFIX}{:013}-{}-{}", self.order_ms, self.pr, self.owner)
  }

  /// The entry a ref name spells; a name that is not this form is an error, never skipped.
  pub fn parse(refname: &str) -> anyhow::Result<Self> {
    let rest = refname
      .strip_prefix(ENTRY_PREFIX)
      .ok_or_else(|| anyhow::anyhow!("{refname} is not a landing queue entry"))?;
    let (ms, rest) =
      rest.split_once('-').ok_or_else(|| anyhow::anyhow!("{refname} has no order time"))?;
    let (pr, owner) =
      rest.split_once('-').ok_or_else(|| anyhow::anyhow!("{refname} has no PR number"))?;
    if ms.len() != 13 || owner.is_empty() {
      anyhow::bail!("{refname} is not <13-digit ms>-<pr>-<owner>");
    }
    let order_ms = ms.parse().with_context(|| format!("{refname} has a bad order time"))?;
    let priority = if order_ms == 0 { EntryPriority::Front } else { EntryPriority::Timed };
    Ok(Self {
      priority,
      order_ms,
      pr: pr.parse().with_context(|| format!("{refname} has a bad PR number"))?,
      owner: owner.to_string(),
    })
  }
}

/// The queue order of a repair. Time zero sorts ahead of every timed entry; an active turn still holds the write.
pub fn order_at_front() -> QueueOrder {
  QueueOrder::Front
}

/// The ordinary queue order of an entry that no check holds: its time is the moment it queues.
pub fn order_now() -> anyhow::Result<QueueOrder> {
  Ok(QueueOrder::Timed(u64::try_from(
    OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000,
  )?))
}

/// Sorts the live entries with a turn holder first, then repairs, then timed entries.
pub(super) fn sort_entries(turn: Option<&Beat>, entries: &mut [(EntryName, Beat)]) {
  entries.sort_by(|left, right| {
    let holder = turn.map(|turn| turn.holder.as_str());
    let left_holds_turn = holder == Some(left.0.refname().as_str());
    let right_holds_turn = holder == Some(right.0.refname().as_str());
    match (left_holds_turn, right_holds_turn) {
      (true, false) => Ordering::Less,
      (false, true) => Ordering::Greater,
      _ => left.0.cmp(&right.0),
    }
  });
}

#[cfg(test)]
mod tests {
  use super::super::beat::Beat;
  use super::{EntryName, QueueOrder, order_at_front, sort_entries};

  fn beat(name: &EntryName) -> Beat {
    Beat {
      refname: name.refname(),
      sha: "a".repeat(40),
      parent: "b".repeat(40),
      beat_at: 0,
      holder: name.refname(),
    }
  }

  #[test]
  fn a_repair_sorts_after_the_holder_and_before_waiters_with_earlier_or_tied_times() {
    let holder = EntryName::new(1_795_000_000_000, 10, "s1");
    let earlier_waiter = EntryName::new(1_794_999_999_000, 9, "old-pr-merge");
    let tied_waiter = EntryName::new(1_795_000_000_001, 1, "s2");
    let later_waiter = EntryName::new(1_795_000_000_500, 12, "s3");
    let repair = EntryName::from_order(QueueOrder::Front, 99, "repair");
    let turn = beat(&holder);
    let mut entries = [
      (earlier_waiter.clone(), beat(&earlier_waiter)),
      (tied_waiter.clone(), beat(&tied_waiter)),
      (later_waiter.clone(), beat(&later_waiter)),
      (repair.clone(), beat(&repair)),
      (holder.clone(), turn.clone()),
    ];

    sort_entries(Some(&turn), &mut entries);

    let order: Vec<String> = entries.iter().map(|(name, _)| name.refname()).collect();
    assert_eq!(
      order,
      [
        holder.refname(),
        repair.refname(),
        earlier_waiter.refname(),
        tied_waiter.refname(),
        later_waiter.refname()
      ]
    );
    let mut free = [
      (earlier_waiter.clone(), beat(&earlier_waiter)),
      (tied_waiter.clone(), beat(&tied_waiter)),
      (repair.clone(), beat(&repair)),
    ];
    sort_entries(None, &mut free);
    assert_eq!(free[0].0, repair, "a repair is first when the turn is free");
  }

  #[test]
  fn a_repair_uses_the_zero_time_that_old_queue_readers_sort_first() {
    let order = order_at_front();
    let repair = EntryName::from_order(order, 10, "s1");
    assert_eq!(repair.refname(), "refs/land-queue/0000000000000-10-s1");
    assert!(repair.is_front(), "the current reader marks zero as repair priority");
    assert_eq!(EntryName::parse(&repair.refname()).expect("the entry parses"), repair);
    assert_eq!(repair.order_ms, 0);
  }
}
