//! A rebase that conflicts at landing. The landing reads the conflicting paths and the base commit before it aborts the
//! rebase, and records them in the landing record's `error`. The task's review run resolves them as a conflict round
//! of the chain, counted apart from its fix rounds. A conflict past the chain's last conflict round ends
//! `landing-error`, and the task ends blocked.

use std::path::Path;

use super::record::{MAX_CONFLICT_ROUNDS, STATE_LANDING_ERROR, STATE_REBASE_CONFLICT};
use super::shared::GIT_READ_TIMEOUT;
use crate::git;

/// The paths that a conflicting rebase could not apply, and the base commit that it was onto.
pub(super) struct Conflict {
  paths: Vec<String>,
  base: String,
}

/// What a landing records for a rebase conflict: the state and its cause.
pub(super) struct Outcome {
  pub state: &'static str,
  pub cause: String,
}

/// Reads the conflict of the rebase in progress in `worktree` onto `base_ref`. Call it before the rebase is aborted.
pub(super) async fn capture(worktree: &Path, base_ref: &str) -> anyhow::Result<Conflict> {
  let (ok, out, err) = git::git_stdout(
    worktree,
    &["diff", "--name-only", "--diff-filter=U"],
    GIT_READ_TIMEOUT,
    "git diff",
  )
  .await;
  if !ok {
    anyhow::bail!("git diff --name-only --diff-filter=U failed in {}: {err}", worktree.display());
  }
  let paths: Vec<String> = out.lines().map(str::to_string).collect();
  anyhow::ensure!(
    !paths.is_empty(),
    "the rebase onto {base_ref} conflicts, but names no path in {}",
    worktree.display()
  );
  let base = git::git_rev_parse(worktree, base_ref)
    .await
    .ok_or_else(|| anyhow::anyhow!("{base_ref} does not resolve in {}", worktree.display()))?;
  Ok(Conflict { paths, base })
}

impl Conflict {
  /// The state and cause that a landing records when its rebase meets this conflict. `conflict_rounds` is the chain's
  /// count for this landing. The conflict opens a conflict round while that count is below `MAX_CONFLICT_ROUNDS`; then
  /// the conflict rounds are used up and the landing ends blocked.
  pub(super) fn outcome(&self, conflict_rounds: i64) -> Outcome {
    let paths = self.paths.join(", ");
    if conflict_rounds < MAX_CONFLICT_ROUNDS {
      let cause = format!(
        "the rebase onto {} conflicts on {paths}; resolve these paths as a conflict round of the task, check the resolved \
         change against the review checklist, and land it again",
        self.base
      );
      return Outcome { state: STATE_REBASE_CONFLICT, cause };
    }
    let cause = format!(
      "the rebase onto {} conflicts on {paths}; the chain's {MAX_CONFLICT_ROUNDS} conflict rounds are used up, so the task ends \
       blocked",
      self.base
    );
    Outcome { state: STATE_LANDING_ERROR, cause }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn conflict(paths: &[&str]) -> Conflict {
    Conflict {
      paths: paths.iter().map(|path| path.to_string()).collect(),
      base: "1234abcd".to_string(),
    }
  }

  #[test]
  fn each_allowed_conflict_round_names_its_paths_and_base() {
    for rounds in 0..MAX_CONFLICT_ROUNDS {
      let outcome = conflict(&["src/a.rs", "src/b.rs"]).outcome(rounds);
      assert_eq!(outcome.state, STATE_REBASE_CONFLICT);
      assert!(outcome.cause.contains("src/a.rs, src/b.rs"), "{}", outcome.cause);
      assert!(outcome.cause.contains("1234abcd"), "{}", outcome.cause);
    }
  }

  #[test]
  fn a_conflict_past_the_last_conflict_round_ends_blocked_and_names_its_paths() {
    let outcome = conflict(&["a.txt"]).outcome(MAX_CONFLICT_ROUNDS);
    assert_eq!(outcome.state, STATE_LANDING_ERROR);
    assert!(
      outcome.cause.contains("a.txt") && outcome.cause.contains("used up"),
      "{}",
      outcome.cause
    );
    assert!(outcome.cause.contains("1234abcd"), "{}", outcome.cause);
  }
}
