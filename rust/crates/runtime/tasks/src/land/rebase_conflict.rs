//! A rebase that conflicts at landing. The landing reads the conflicting paths and the base commit before it aborts the
//! rebase, and records them in the landing record's `error`. The task's review run resolves them as a fix round of the
//! chain. Past the chain's last fix round, the landing ends `landing-error` and names the same paths.

use std::path::Path;

use super::record::{MAX_FIX_ROUNDS, STATE_LANDING_ERROR, STATE_REBASE_CONFLICT};
use super::shared::GIT_READ_TIMEOUT;
use crate::git;

/// The paths that a conflicting rebase could not apply, and the base commit that it was onto.
pub(super) struct Conflict {
  paths: Vec<String>,
  base: String,
}

/// Reads the conflict of the rebase in progress in `worktree` onto `base_ref`. Call it before the rebase is aborted.
pub(super) async fn capture(worktree: &Path, base_ref: &str) -> anyhow::Result<Conflict> {
  let (ok, out, err) =
    git::git_stdout(worktree, &["diff", "--name-only", "--diff-filter=U"], GIT_READ_TIMEOUT, "git diff").await;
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
  /// The state and the cause that a landing records when its rebase meets this conflict. `fix_rounds` is the chain's
  /// count for this landing. The conflict opens the next fix round, which the chain counts at the landing that follows
  /// it, so the round opens only while that count stays within `MAX_FIX_ROUNDS`. Past the limit the landing ends
  /// blocked.
  pub(super) fn outcome(&self, fix_rounds: i64) -> (&'static str, String) {
    let paths = self.paths.join(", ");
    if fix_rounds + 1 > MAX_FIX_ROUNDS {
      let cause = format!(
        "the rebase onto {} conflicts on {paths}; the chain's {MAX_FIX_ROUNDS} fix rounds are used up, so the next fix \
         is refused and the task ends blocked",
        self.base
      );
      (STATE_LANDING_ERROR, cause)
    } else {
      let cause = format!(
        "the rebase onto {} conflicts on {paths}; resolve these paths as a fix round of the task, check the resolved \
         change against the review checklist, and land it again",
        self.base
      );
      (STATE_REBASE_CONFLICT, cause)
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn conflict(paths: &[&str]) -> Conflict {
    Conflict { paths: paths.iter().map(|path| path.to_string()).collect(), base: "1234abcd".to_string() }
  }

  #[test]
  fn a_conflict_within_the_limit_opens_a_fix_round_that_names_its_paths_and_base() {
    let (state, cause) = conflict(&["src/a.rs", "src/b.rs"]).outcome(0);
    assert_eq!(state, STATE_REBASE_CONFLICT);
    assert!(cause.contains("src/a.rs, src/b.rs"), "{cause}");
    assert!(cause.contains("1234abcd"), "{cause}");
  }

  #[test]
  fn the_round_the_last_allowed_count_opens_is_still_a_fix_round() {
    let (state, _) = conflict(&["a.txt"]).outcome(MAX_FIX_ROUNDS - 1);
    assert_eq!(state, STATE_REBASE_CONFLICT);
  }

  #[test]
  fn a_conflict_past_the_last_fix_round_ends_blocked_and_names_its_paths() {
    let (state, cause) = conflict(&["a.txt"]).outcome(MAX_FIX_ROUNDS);
    assert_eq!(state, STATE_LANDING_ERROR);
    assert!(cause.contains("a.txt"), "{cause}");
    assert!(cause.contains("1234abcd"), "{cause}");
  }
}
