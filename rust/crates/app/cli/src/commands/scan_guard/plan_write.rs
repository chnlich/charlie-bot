//! Refuses a write to a plan version file that its session's `plans.json` has registered. A registered version is fixed:
//! a new version is a new file, registered by `charliebot plan amend` or `charliebot plan present`. The traversal is the
//! metadata guard's, so the file tools, `apply_patch`, shell redirects, file-writing commands and embedded scripts are
//! all judged here. Reads stay free, and so do writes to files no registry binds. A session whose `plans.json` exists
//! but does not read refuses every write under its directory, because the guard cannot tell which files it binds.

use std::path::Path;

use charliebot_artifacts::plans;
use charliebot_core::config::SESSIONS_DIR_NAME;
use charliebot_core::paths;
use serde_json::Value;

use super::metadata_write::{self, Roots, WriteRule, resolve};

/// The refusal for a command the guard cannot read.
const UNREADABLE: &str = "scan-guard could not read this command well enough to check it for a write to a registered plan version";

/// The refusal for a write to a registered plan version file. The version stays as it is; the new text goes to a new
/// file that `plan amend` or `plan present` registers.
const REGISTERED_REASON: &str = "scan-guard refuses to overwrite a registered plan version file. A plan version is \
   fixed once its plans.json names it; write the revision to a new file and register it with `charliebot plan amend` \
   (or `charliebot plan present` for a new plan)";

/// The refusal for a write under a session whose `plans.json` does not read.
const UNREADABLE_REGISTRY_REASON: &str = "scan-guard refuses writes under a session whose plans.json does not read; \
   repair the plan registry through `charliebot plan` before writing in this session";

/// The plan write rule: every embedded script is analysed, because the guard does not know which file a script names.
fn plan_rule() -> WriteRule<'static> {
  WriteRule { judge: &judge, probe: None, unreadable: UNREADABLE, for_loops: false }
}

/// The refusal for a hook event under the plan version rule, or `None` when the call writes no registered version.
pub(super) fn refusal(event: &Value) -> Result<Option<String>, String> {
  metadata_write::refusal_with(event, &plan_rule())
}

/// The refusal for one write target: `Some` when the target is a registered version of its session, or lies under a
/// session whose registry does not read. The target is judged both as written and through its symlinks, so a link
/// that reaches a registered version is the same write.
fn judge(text: &str, dir: Option<&str>, roots: &Roots) -> Option<String> {
  let lexical = resolve(text, dir, roots)?;
  let real = paths::realpath(Path::new(&lexical));
  let sessions = paths::realpath(&roots.store).join(SESSIONS_DIR_NAME);
  let mut session_dirs = Vec::new();
  for target in [real.as_path(), Path::new(&lexical)] {
    if let Ok(rest) = target.strip_prefix(&sessions)
      && let Some(session) = rest.components().next()
    {
      let session_dir = sessions.join(session);
      if !session_dirs.contains(&session_dir) {
        session_dirs.push(session_dir);
      }
    }
  }
  session_dirs.iter().find_map(|session_dir| session_refusal(session_dir, &real))
}

/// The refusal for `target` under one session directory: its registry's binding of `target`, or the read failure.
fn session_refusal(session_dir: &Path, target: &Path) -> Option<String> {
  match plans::read_session_plans(session_dir) {
    Ok(None) => None,
    Ok(Some(plans)) => {
      let bound = plans
        .iter()
        .flat_map(version_files)
        .any(|file| paths::realpath(&session_dir.join(file)) == target);
      bound.then(|| REGISTERED_REASON.to_string())
    }
    Err(error) => Some(format!("{UNREADABLE_REGISTRY_REASON}: {error:#}")),
  }
}

/// The session-relative file of each version a plan lineage records.
fn version_files(plan: &Value) -> impl Iterator<Item = &str> {
  plan
    .get("versions")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|version| version.get("file").and_then(Value::as_str))
}
