//! How a claim gives up its refs: the delete of each ref it holds, including one that a push with no reported
//! success moved.

use super::{Change, Claim, Pushed, TURN_REF};

impl Claim {
  /// Deletes the refs this claim still holds. A ref that a pruner or a newer head moved is forgotten, and the rest are
  /// deleted in a further push, because the atomic push deleted nothing while one of its leases failed. A refusal
  /// with every held ref still in place is an error.
  pub async fn release(&mut self) -> anyhow::Result<()> {
    self.site.pushes_ended().await;
    let adopted = self.adopt_unconfirmed().await;
    if self.held_deletes().is_empty() {
      return adopted;
    }
    // A failed read leaves the delete to try: origin accepts it only when each ref still stands where this claim last
    // saw it, which shows that no unconfirmed push applied.
    loop {
      let changes = self.held_deletes();
      if changes.is_empty() {
        return Ok(());
      }
      match self.site.push(&changes, &[]).await? {
        Pushed::Done => {
          self.turn = None;
          self.entry = None;
          return Ok(());
        }
        Pushed::Refused(_) if !self.unconfirmed.is_empty() => {
          // The first read failed. Check the pending leases before treating a move as someone else's.
          self.adopt_unconfirmed().await?;
        }
        Pushed::Refused(err) => {
          let view = self.site.read().await?;
          let moved: Vec<&Change> =
            changes.iter().filter(|change| !self.is_held_in(&view, change)).collect();
          if moved.is_empty() {
            anyhow::bail!("could not release the landing queue refs of {}: {err}", self.holder);
          }
          for change in moved {
            if change.refname() == TURN_REF {
              self.turn = None;
            } else {
              self.entry = None;
            }
          }
        }
      }
    }
  }

  /// Takes over each ref that stands at an unconfirmed heartbeat of this claim: origin applied that push. A ref that a
  /// newer call of the same owner moved stands at that call's commit, so it is not taken.
  async fn adopt_unconfirmed(&mut self) -> anyhow::Result<()> {
    if self.unconfirmed.is_empty() {
      return Ok(());
    }
    let view = self.site.read().await?;
    if let Some(turn) = view.turn.filter(|turn| self.unconfirmed.contains(&turn.sha)) {
      self.turn = Some(turn.sha);
    }
    for (name, beat) in view.entries {
      if let Some(entry) = &mut self.entry
        && entry.refname == name.refname()
        && self.unconfirmed.contains(&beat.sha)
      {
        entry.sha = beat.sha;
      }
    }
    self.unconfirmed.clear();
    Ok(())
  }

  pub(super) fn held_deletes(&self) -> Vec<Change> {
    let mut changes = Vec::new();
    if let Some(turn) = &self.turn {
      changes.push(Change::Delete { refname: TURN_REF.to_string(), from: turn.clone() });
    }
    if let Some(entry) = &self.entry {
      changes.push(Change::Delete { refname: entry.refname.clone(), from: entry.sha.clone() });
    }
    changes
  }
}
