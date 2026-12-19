//! The improve launcher's member-kind contract: which backend types a keyed improve round, or its `improve_review`
//! resolution, may run on.
//!
//! `dev/improve/member_kinds.txt` lists the kinds the launcher accepts, one per line; `dev/improve/remote-launch.sh`
//! and `dev/improve/remote-runner.sh` read the same file. [`member_kind`] maps a backend type to its kind, and the
//! keyed member selection and the `improve_review` resolution share [`member_kind_accepted`], so a member the
//! launcher cannot run is never picked.

use charliebot_core::backend_types;

/// The member kinds that the improve launcher accepts, one per line. `dev/improve/remote-launch.sh`,
/// `dev/improve/remote-runner.sh`, and this module all read this one file.
const MEMBER_KINDS_TEXT: &str = include_str!("../../../../../dev/improve/member_kinds.txt");

/// The member kinds that a keyed round may run, read from the kind list text. A list with no kind is an error.
pub fn member_kinds() -> anyhow::Result<Vec<&'static str>> {
  parse_member_kinds(MEMBER_KINDS_TEXT)
}

/// The member kinds `text` lists, one per line. A list with no kind is an error.
pub fn parse_member_kinds(text: &str) -> anyhow::Result<Vec<&str>> {
  let kinds = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>();
  anyhow::ensure!(!kinds.is_empty(), "dev/improve/member_kinds.txt lists no member kind");
  Ok(kinds)
}

/// The member kind of a backend type: `claude` for the two types whose Claude Code member reaches its model directly,
/// `codex` for the codex type, and `None` for any other type, which no keyed round may run on. A `cc-openai-compatible`
/// member has no kind: it reaches its model through this server's proxy route, and its Claude Code token is this
/// server's access key.
pub fn member_kind(backend_type: &str) -> Option<&'static str> {
  match backend_type {
    backend_types::CC_CLAUDE | backend_types::CC_ANTHROPIC_COMPATIBLE => Some("claude"),
    backend_types::CODEX => Some("codex"),
    _ => None,
  }
}

/// Whether a member of `backend_type` can run on the improve host: its member kind is one of `kinds`, the kinds the
/// launcher accepts.
pub fn member_kind_accepted(backend_type: &str, kinds: &[&str]) -> bool {
  member_kind(backend_type).is_some_and(|kind| kinds.contains(&kind))
}

/// Why the improve launcher cannot run a member of `backend_type`. The caller asks only for a type that
/// [`member_kind_accepted`] refuses under the accepted kinds.
pub fn member_kind_reason(backend_type: &str) -> String {
  if backend_type == backend_types::CC_OPENAI_COMPATIBLE {
    "reaches its model through this CharlieBot server's own proxy route, \
     which an improve round on its improve_host cannot reach; its Claude Code token is this server's access key"
      .to_string()
  } else {
    "has no member kind that the improve launcher accepts; a round runs only claude or codex"
      .to_string()
  }
}
