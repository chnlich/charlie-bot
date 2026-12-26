//! The script policy of the artifact view's default answer: only the server's scripts and the explain template's math
//! scripts run.

use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use charliebot_html::script_policy::AllowedScripts;
use charliebot_tasks::prompts::EXPLAIN_TEMPLATE;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The math scripts of the explain template, which a page copies with its head. They come from the template itself, so
/// the two cannot differ.
pub(crate) fn math_scripts() -> &'static AllowedScripts {
  &MATH_SCRIPTS
}

static MATH_SCRIPTS: LazyLock<AllowedScripts> =
  LazyLock::new(|| AllowedScripts::of(EXPLAIN_TEMPLATE).expect("the explain template parses"));

/// The sources `script-src` admits beside the nonce: the math files by address and the inline math script by hash.
static MATH_SOURCES: LazyLock<String> = LazyLock::new(|| {
  let hashes = MATH_SCRIPTS
    .inline
    .iter()
    .map(|text| format!("'sha256-{}'", STANDARD.encode(Sha256::digest(text.as_bytes()))));
  MATH_SCRIPTS.srcs.iter().cloned().chain(hashes).collect::<Vec<_>>().join(" ")
});

/// A nonce that no page can predict, one per answer.
pub(crate) fn new_nonce() -> String {
  Uuid::new_v4().simple().to_string()
}

/// The default view's policy, with the `extra` directives of a page kind appended.
pub(crate) fn nonce_policy(nonce: &str, extra: &str) -> String {
  let base = format!(
    "script-src 'nonce-{nonce}' {}; base-uri 'none'; form-action 'none'; object-src 'none'",
    *MATH_SOURCES
  );
  if extra.is_empty() { base } else { format!("{base}; {extra}") }
}
