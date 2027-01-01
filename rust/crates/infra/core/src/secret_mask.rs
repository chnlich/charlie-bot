//! The mask over secret values in agent tool output.
//!
//! The values are those of `credentials.yaml` under a key name that ends in `key`, `token`, `secret` or `password`,
//! the secrets of the files that the host configuration lists ([`files`]), and the run's own token from the
//! environment. A value of `MIN_SECRET_CHARS` characters or more is masked. Each occurrence becomes the value's mask
//! text, `<masked: credentials.yaml section.key>`, `<masked: PATH#ENTRY>` or `<masked: run token>`. The files are
//! read at each load, so a new or changed value counts at once. Beside stored values the mask covers the well-known
//! token shapes of [`shapes`] — JWTs, JWEs, Databricks, GitHub, Google and AWS session tokens — which need no stored
//! value, so they work with no `credentials.yaml`, with a broken secret source, and on the default mask.

mod files;
mod shapes;

use std::path::{Path, PathBuf};

use aho_corasick::{AhoCorasick, MatchKind};

use crate::config::{CREDENTIALS_FILENAME, ConfigError};
use crate::credentials::{Unreadable, load_credentials};
use crate::paths::realpath;
use crate::run_token::RUN_TOKEN_ENV;
use files::is_secret_name;
pub use files::{FileSecret, Listed, load_listed};

/// A shorter value is left readable: it is a setting or a placeholder, and masking it would hit ordinary text.
const MIN_SECRET_CHARS: usize = 16;

/// The fixed text that every mask text starts with.
pub const MASK_PREFIX: &str = "<masked: ";

/// The start of the mask text of a `credentials.yaml` value.
const CREDENTIALS_PREFIX: &str = "<masked: credentials.yaml ";

/// The mask text of the run's own token, taken from the environment like a stored value.
pub(crate) const RUN_TOKEN_MASK: &str = "<masked: run token>";

struct Secret {
  value: Vec<u8>,
  mask: String,
}

/// The secret values of one profile and the matcher over them, in one order. The token shapes of
/// [`shapes`] always apply beside them.
pub struct SecretMask {
  secrets: Vec<Secret>,
  /// `None` when there is no value to match.
  matcher: Option<AhoCorasick>,
  /// The secret entries that are references without a value, so their values are not covered.
  uncovered: Vec<Unreadable>,
  /// The listed secret files.
  files: Vec<PathBuf>,
}

impl Default for SecretMask {
  fn default() -> Self {
    let secrets: Vec<Secret> = env_secret().into_iter().collect();
    let matcher = (!secrets.is_empty())
      .then(|| {
        AhoCorasick::builder()
          .match_kind(MatchKind::LeftmostLongest)
          .build(secrets.iter().map(|secret| &secret.value))
          .ok()
      })
      .flatten();
    Self { secrets, matcher, uncovered: Vec::new(), files: Vec::new() }
  }
}

impl SecretMask {
  /// The complete mask of the profile at `home`: an error when a source of secrets cannot be read.
  pub fn load(home: &Path) -> Result<Self, ConfigError> {
    match Self::load_partial(home) {
      (mask, None) => Ok(mask),
      (_, Some(error)) => Err(error),
    }
  }

  /// The mask over every source that can be read, and the error that names each one that cannot. A missing
  /// `credentials.yaml` masks nothing. The error names files alone: a parser's message can quote the file's content.
  pub fn load_partial(home: &Path) -> (Self, Option<ConfigError>) {
    let mut faults = Vec::new();
    let mut secrets = Vec::new();
    let mut uncovered = Vec::new();
    match load_credentials(home) {
      Ok(credentials) => {
        uncovered =
          credentials.unreadable().filter(|entry| is_secret_name(&entry.key)).cloned().collect();
        secrets.extend(
          credentials.text_entries().filter(|(_, key, _)| is_secret_name(key)).filter_map(
            |(section, key, text)| secret(text, format!("{CREDENTIALS_PREFIX}{section}.{key}>")),
          ),
        );
      }
      Err(_) => faults.push(format!(
        "secret mask: cannot read {}, so its values are not masked",
        home.join(CREDENTIALS_FILENAME).display()
      )),
    }
    let listed = load_listed(home);
    for found in &listed.secrets {
      let mask = format!("{MASK_PREFIX}{}>", found.name);
      secrets.extend(found.patterns.iter().filter_map(|text| secret(text, mask.clone())));
    }
    secrets.extend(env_secret());
    faults.extend(listed.faults);
    // Leftmost-longest, so a value that holds another one wins.
    let matcher = (!secrets.is_empty())
      .then(|| {
        AhoCorasick::builder()
          .match_kind(MatchKind::LeftmostLongest)
          .build(secrets.iter().map(|secret| &secret.value))
      })
      .transpose()
      .unwrap_or_else(|_| {
        secrets.clear();
        faults.push("secret mask: cannot build the matcher, so no value is masked".to_string());
        None
      });
    let error = (!faults.is_empty()).then(|| ConfigError(faults.join("; ")));
    (Self { secrets, matcher, uncovered, files: listed.files }, error)
  }

  /// Whether `path` is one of the listed secret files.
  pub fn lists(&self, path: &Path) -> bool {
    let target = realpath(path);
    self.files.iter().any(|file| realpath(file) == target)
  }

  /// The secret entries this mask cannot cover, each with its reason.
  pub fn uncovered(&self) -> &[Unreadable] {
    &self.uncovered
  }

  /// The mask text of each value that this mask covers, and of each token shape.
  pub fn mask_texts(&self) -> impl Iterator<Item = &str> {
    self.secrets.iter().map(|secret| secret.mask.as_str()).chain(shapes::MASK_TEXTS.iter().copied())
  }

  /// The description of a value that `bytes` hold ([`describe`]), or `None` when they hold none.
  pub fn entry_in(&self, bytes: &[u8]) -> Option<String> {
    let stored = self
      .matcher
      .as_ref()
      .and_then(|matcher| matcher.find(bytes))
      .map(|found| (found.start(), found.pattern().as_usize()));
    let (shape_matches, _) = shapes::scan(bytes, &[], true);
    let shape = shape_matches.first().map(|found| (found.start, found.mask));
    let found = match (stored, shape) {
      (Some((stored_at, index)), Some((shape_at, mask))) => {
        if stored_at <= shape_at {
          describe(&self.secrets[index].mask)
        } else {
          describe(mask)
        }
      }
      (Some((_, index)), None) => describe(&self.secrets[index].mask),
      (None, Some((_, mask))) => describe(mask),
      (None, None) => return None,
    };
    Some(found)
  }

  /// `bytes` with each value and token masked, or `None` when they hold none.
  pub fn mask_bytes(&self, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut pending = bytes.to_vec();
    let mut output = Vec::with_capacity(bytes.len());
    let mut left = Vec::new();
    let masked = self.drain(&mut pending, true, &mut left, &mut output);
    masked.then_some(output)
  }

  /// `text` with each value and token masked, or `None` when it holds none.
  pub fn mask_str(&self, text: &str) -> Option<String> {
    self.mask_bytes(text.as_bytes()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
  }

  /// Move the masked form of a stream's `pending` bytes into `output` and say whether a value was
  /// masked. Until `end`, a tail that could be the start of a value or a token stays in `pending`,
  /// so one split between two reads is still masked. `left` carries the stream bytes before
  /// `pending[0]` that the boundary rule reads, at most `shapes::LEFT_BYTES` of them.
  pub fn drain(
    &self,
    pending: &mut Vec<u8>,
    end: bool,
    left: &mut Vec<u8>,
    output: &mut Vec<u8>,
  ) -> bool {
    let (shape_matches, shape_hold) = shapes::scan(pending, left, end);
    let stored_hold = if end { pending.len() } else { self.unfinished_at(pending) };
    let mut hold = stored_hold.min(shape_hold);
    // A closed shape match that reaches into the held tail holds the window back to its start:
    // emitting it would spend bytes a split stored value still needs, and clipping it would free
    // part of a token. Shape matches never overlap, so at most one crosses `hold`, and lowering
    // the hold to its start cannot create another.
    if let Some(crosser) = shape_matches.iter().find(|found| found.start < hold && found.end > hold)
    {
      hold = crosser.start;
    }
    let mut stored = Vec::new();
    if let Some(matcher) = &self.matcher {
      for found in matcher.find_iter(pending.as_slice()) {
        stored.push((found.start(), found.end(), found.pattern().as_usize()));
      }
    }
    // A stored value that starts before the hold emits whole, as it always has; one inside an
    // active shape match also starts before the hold, so it keeps its own mask text there.
    let active_stored: Vec<(usize, usize, usize)> =
      stored.iter().copied().filter(|&(start, _, _)| start < hold).collect();
    let active_shapes: Vec<&shapes::ShapeMatch> =
      shape_matches.iter().filter(|found| found.start < hold).collect();
    let mut events: Vec<(usize, usize, &[u8])> = Vec::new();
    for &(start, end_at, index) in &active_stored {
      events.push((start, end_at, self.secrets[index].mask.as_bytes()));
    }
    for found in &active_shapes {
      let (start, end_at) = (found.start, found.end);
      let mut cursor = start;
      for &(secret_start, secret_end, _) in &active_stored {
        if secret_end <= cursor || secret_start >= end_at {
          continue;
        }
        if secret_start > cursor {
          events.push((cursor, secret_start.min(end_at), found.mask.as_bytes()));
        }
        cursor = cursor.max(secret_end.min(end_at));
        if cursor >= end_at {
          break;
        }
      }
      if cursor < end_at {
        events.push((cursor, end_at, found.mask.as_bytes()));
      }
    }
    events.sort_by_key(|&(start, end_at, _)| (start, end_at));
    let mut at = 0;
    let mut masked = false;
    for (start, end_at, mask) in events {
      debug_assert!(start >= at);
      output.extend_from_slice(&pending[at..start]);
      output.extend_from_slice(mask);
      at = end_at;
      masked = true;
    }
    let released = hold.max(at);
    output.extend_from_slice(&pending[at..released]);
    if released > 0 {
      *left = shapes::context(left, &pending[..released]);
    }
    pending.drain(..released);
    masked
  }

  /// Where the tail of `bytes` that could be the start of a value begins; their length when no tail could.
  fn unfinished_at(&self, bytes: &[u8]) -> usize {
    let longest = self.secrets.iter().map(|secret| secret.value.len()).max().unwrap_or(0);
    (bytes.len().saturating_sub(longest.saturating_sub(1))..bytes.len())
      .find(|&at| {
        let tail = &bytes[at..];
        self
          .secrets
          .iter()
          .any(|secret| secret.value.len() > tail.len() && secret.value.starts_with(tail))
      })
      .unwrap_or(bytes.len())
  }
}

/// `text` as a value to mask, or `None` when it is too short.
fn secret(text: &str, mask: String) -> Option<Secret> {
  // A YAML block scalar ends in a line end that the printed value need not carry.
  let value = text.trim_end_matches('\n');
  (value.chars().count() >= MIN_SECRET_CHARS)
    .then(|| Secret { value: value.as_bytes().to_vec(), mask })
}

/// The run's own token from the environment, masked like a stored value: a command that prints it
/// must not show it either. Masked by value, not by the two-part shape its fixtures share.
fn env_secret() -> Option<Secret> {
  let token = std::env::var(RUN_TOKEN_ENV).ok()?;
  secret(&token, RUN_TOKEN_MASK.to_string())
}

/// What a mask text stands for: `credentials.yaml entry section.key` or `secret PATH#ENTRY`.
pub fn describe(mask: &str) -> String {
  let inner = |prefix| mask.strip_prefix(prefix).and_then(|rest: &str| rest.strip_suffix('>'));
  match inner(CREDENTIALS_PREFIX) {
    Some(entry) => format!("{CREDENTIALS_FILENAME} entry {entry}"),
    None => format!("secret {}", inner(MASK_PREFIX).unwrap_or(mask)),
  }
}

/// Each text in `text` that has the form of a mask text, whether or not a stored value has that name now.
pub fn mask_form_texts(text: &str) -> impl Iterator<Item = &str> {
  text.match_indices(MASK_PREFIX).filter_map(move |(start, _)| {
    let rest = &text[start..];
    let end = rest.find(['>', '\n'])?;
    let found = rest.get(..=end).filter(|found| found.ends_with('>'))?;
    let named = match found.strip_prefix(CREDENTIALS_PREFIX) {
      Some(entry) => entry.contains('.'),
      None => found.contains('#') || found == RUN_TOKEN_MASK || shapes::MASK_TEXTS.contains(&found),
    };
    named.then_some(found)
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  const ALPHA: &str = "synthetic-alpha-0123456789";
  const BETA: &str = "synthetic-beta-9876543210";

  fn mask_of(text: &str) -> Result<SecretMask, ConfigError> {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), text).unwrap();
    SecretMask::load(home.path())
  }

  fn mask() -> SecretMask {
    mask_of(&format!(
      "linear:\n  api_key: {ALPHA}\n  folder_id: synthetic-folder-0123456789\n  short_token: tiny\nchat:\n  \
       bot_token: {BETA}\n"
    ))
    .unwrap()
  }

  #[test]
  fn each_value_is_masked_inside_a_line_and_other_entries_stay_readable() {
    let text = format!("a={ALPHA};b={BETA}\nsynthetic-folder-0123456789 tiny\n");
    assert_eq!(
      mask().mask_str(&text).unwrap(),
      "a=<masked: credentials.yaml linear.api_key>;b=<masked: credentials.yaml chat.bot_token>\n\
       synthetic-folder-0123456789 tiny\n"
    );
    assert_eq!(mask().mask_str("no value here"), None);
  }

  #[test]
  fn a_value_split_across_stream_reads_is_masked_and_other_bytes_pass_unchanged() {
    let mask = mask();
    let input = format!("\u{1}x {ALPHA} synthetic-al");
    for split in 0..input.len() {
      let (mut pending, mut output, mut left) = (Vec::new(), Vec::new(), Vec::new());
      for (chunk, end) in [(&input.as_bytes()[..split], false), (&input.as_bytes()[split..], true)]
      {
        pending.extend_from_slice(chunk);
        mask.drain(&mut pending, end, &mut left, &mut output);
      }
      assert_eq!(
        String::from_utf8(output).unwrap(),
        "\u{1}x <masked: credentials.yaml linear.api_key> synthetic-al",
        "split at {split}"
      );
    }
  }

  #[test]
  fn a_missing_file_masks_no_stored_value_and_a_malformed_one_is_an_error_without_its_content() {
    let home = tempfile::tempdir().unwrap();
    assert!(SecretMask::load(home.path()).unwrap().mask_str(ALPHA).is_none());
    for text in [format!("linear: {ALPHA}\n"), format!("linear:\n  api_key: [{ALPHA}\n")] {
      let error = mask_of(&text).err().unwrap();
      assert!(!error.to_string().contains("synthetic-alpha"));
    }
  }

  /// A mask with no stored values: an empty profile home. The token shapes still apply.
  fn shape_mask() -> SecretMask {
    let home = tempfile::tempdir().unwrap();
    SecretMask::load(home.path()).unwrap()
  }

  /// The mask text each form of `shapes::forms` becomes.
  fn shape_texts() -> Vec<&'static str> {
    vec![
      "<masked: JWT>",
      "<masked: JWE>",
      "<masked: Databricks token>",
      "<masked: GitHub token>",
      "<masked: GitHub token>",
      "<masked: GitHub token>",
      "<masked: GitHub token>",
      "<masked: GitHub token>",
      "<masked: GitHub token>",
      "<masked: Google OAuth token>",
      "<masked: AWS session token>",
    ]
  }

  /// `input` through `drain` in two reads split at `split`, the second ending the stream.
  fn streamed(mask: &SecretMask, input: &str, split: usize) -> String {
    let (mut pending, mut output, mut left) = (Vec::new(), Vec::new(), Vec::new());
    for (chunk, end) in [(&input.as_bytes()[..split], false), (&input.as_bytes()[split..], true)] {
      pending.extend_from_slice(chunk);
      mask.drain(&mut pending, end, &mut left, &mut output);
    }
    String::from_utf8(output).unwrap()
  }

  #[test]
  fn each_token_shape_is_masked_with_no_stored_value() {
    let mask = shape_mask();
    for ((_, token), text) in shapes::forms().into_iter().zip(shape_texts()) {
      let input = format!("pre {token} post");
      assert_eq!(mask.mask_str(&input).unwrap(), format!("pre {text} post"));
    }
  }

  #[test]
  fn a_shape_split_at_every_byte_is_masked_like_the_unsplit_input() {
    let mask = shape_mask();
    for (_, token) in shapes::forms() {
      // The work grows with the square of the length, so the two long runs, which hold no part
      // boundary, are cut short. The full lengths are masked unsplit in the test above.
      let token = token
        .replace(&shapes::run('b', 811), &shapes::run('b', 64))
        .replace(&shapes::run('f', 1914), &shapes::run('f', 64));
      let input = format!("pre {token} post");
      let expected = mask.mask_bytes(input.as_bytes()).unwrap();
      assert!(expected.windows(token.len()).all(|window| window != token.as_bytes()));
      for split in 0..=input.len() {
        assert_eq!(streamed(&mask, &input, split).as_bytes(), expected, "split at {split}");
      }
    }
  }

  #[test]
  // Every escape form times every shape times every split passes the unit time limit.
  #[ignore = "integration"]
  fn a_shape_after_an_escape_is_masked_like_the_unsplit_input_at_every_split() {
    let mask = shape_mask();
    for (escape_name, escape) in shapes::escape_forms() {
      for (shape_name, token) in shapes::forms() {
        // The work grows with the square of the length, so the two long runs are cut short,
        // as in the every-byte split test above.
        let token = token
          .replace(&shapes::run('b', 811), &shapes::run('b', 64))
          .replace(&shapes::run('f', 1914), &shapes::run('f', 64));
        let input = format!("pre {escape}{token} post");
        let expected =
          mask.mask_bytes(input.as_bytes()).unwrap_or_else(|| panic!("{escape_name} {shape_name}"));
        assert!(
          expected.windows(token.len()).all(|window| window != token.as_bytes()),
          "{escape_name} {shape_name}"
        );
        for split in 0..=input.len() {
          assert_eq!(
            streamed(&mask, &input, split).as_bytes(),
            expected,
            "{escape_name} {shape_name} split at {split}"
          );
        }
      }
    }
  }

  #[test]
  fn a_token_of_exactly_8kib_at_a_read_boundary_is_masked() {
    let mask = shape_mask();
    // `gho_` plus 8188 alphanumerics is exactly 8 KiB.
    let token = format!("gho_{}", shapes::run('a', 8 * 1024 - 4));
    for tail in ["", " after"] {
      let input = format!("pre {token}{tail}");
      // The first read ends on the token's last byte.
      let split = "pre ".len() + token.len();
      assert_eq!(
        streamed(&mask, &input, split),
        format!("pre <masked: GitHub token>{tail}"),
        "tail {tail:?}"
      );
    }
  }

  #[test]
  fn near_miss_tokens_stay_byte_identical() {
    let mask = shape_mask();
    let run = shapes::run;
    let jwt = shapes::forms()[0].1.clone();
    let short_sig = jwt.replacen(&run('c', 342), &run('c', 20), 1);
    for text in [
      short_sig,
      format!("dapi{}", run('0', 31)),
      format!("ghp_{}", run('a', 10)),
      run('a', 40),
      "ya29.".to_string(),
      format!("monkey{}", run('J', 3)),
      // A run-token fixture's shape is not a covered token: two parts, no signature part.
      "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0".to_string(),
      // An AWS body under 200 characters, and a percent-encoded one whose run breaks early.
      format!("IQoJb3JpZ2lu{}", run('a', 199)),
      format!(
        "https://example.test/?X-Amz-Security-Token=IQoJb3JpZ2lu{}%2B{}",
        run('a', 50),
        run('b', 300),
      ),
      // Escape lookalikes before a whole token: `\n` without its backslash, bad percent
      // hex, CSI parameters with no ESC, and an incomplete `\u` escape all leave the token
      // inside a plain word.
      format!("xn{jwt}"),
      format!("%2G{jwt}"),
      format!("x[32m{jwt}"),
      format!("x\\u001{jwt}"),
    ] {
      assert_eq!(mask.mask_str(&text), None, "{text}");
    }
  }

  #[test]
  fn a_possible_token_start_is_held_until_the_stream_ends() {
    let mask = shape_mask();
    let (mut pending, mut output, mut left) = (Vec::new(), Vec::new(), Vec::new());
    pending.extend_from_slice(b"got dapi");
    mask.drain(&mut pending, false, &mut left, &mut output);
    assert_eq!(output, b"got ");
    assert_eq!(pending, b"dapi");
    mask.drain(&mut pending, true, &mut left, &mut output);
    assert_eq!(output, b"got dapi");
    assert!(pending.is_empty());
    // A line with no token start is not delayed.
    let (mut pending, mut output, mut left) = (Vec::new(), Vec::new(), Vec::new());
    pending.extend_from_slice(b"a prompt line\n");
    mask.drain(&mut pending, false, &mut left, &mut output);
    assert_eq!(output, b"a prompt line\n");
    assert!(pending.is_empty());
  }

  #[test]
  #[ignore = "integration"]
  fn drain_time_of_50mb_log_text() {
    use std::time::Instant;
    let mask = shape_mask();
    let line = b"2027-01-01T00:00:00Z info worker done in 12ms\n";
    let chunk = line.repeat(1024); // 36 KiB of ordinary log text
    let mut pending = Vec::new();
    let mut output = Vec::new();
    let mut left = Vec::new();
    let start = Instant::now();
    let mut sent = 0usize;
    while sent < 50 * 1024 * 1024 {
      let take = (50 * 1024 * 1024 - sent).min(chunk.len());
      pending.extend_from_slice(&chunk[..take]);
      sent += take;
      mask.drain(&mut pending, false, &mut left, &mut output);
      output.clear();
    }
    mask.drain(&mut pending, true, &mut left, &mut output);
    eprintln!("50 MiB drain\t{:?}", start.elapsed());
  }

  #[test]
  fn the_run_token_is_masked_by_value_and_the_session_id_stays_readable() {
    let token = "synthetic-run-token-0123456789abcdef";
    let saved = std::env::var_os(RUN_TOKEN_ENV);
    unsafe { std::env::set_var(RUN_TOKEN_ENV, token) };
    let mask = SecretMask::default();
    match saved {
      Some(value) => unsafe { std::env::set_var(RUN_TOKEN_ENV, value) },
      None => unsafe { std::env::remove_var(RUN_TOKEN_ENV) },
    }
    let text = format!("CHARLIEBOT_RUN_TOKEN={token} CHARLIEBOT_SESSION_ID=6f1c2d3e-0000");
    assert_eq!(
      mask.mask_str(&text).unwrap(),
      "CHARLIEBOT_RUN_TOKEN=<masked: run token> CHARLIEBOT_SESSION_ID=6f1c2d3e-0000"
    );
  }

  #[test]
  fn a_stored_value_keeps_its_own_mask_text_inside_a_shape() {
    let (_, jwt) = shapes::forms()[0].clone();
    // The whole token is the stored value: its own mask text wins over the shape's.
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), format!("s:\n  api_key: {jwt}\n"))
      .unwrap();
    let mask = SecretMask::load(home.path()).unwrap();
    assert_eq!(mask.mask_str(&jwt).unwrap(), "<masked: credentials.yaml s.api_key>");
    // A stored value inside the token keeps its text while the shape masks around it.
    let payload = jwt.split('.').nth(1).unwrap().to_string();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), format!("s:\n  api_key: {payload}\n"))
      .unwrap();
    let mask = SecretMask::load(home.path()).unwrap();
    let masked = mask.mask_str(&jwt).unwrap();
    assert_eq!(masked, "<masked: JWT><masked: credentials.yaml s.api_key><masked: JWT>");
  }

  #[test]
  fn the_shapes_mask_with_a_broken_secret_source_and_mask_texts_cover_them() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(CREDENTIALS_FILENAME), "s:\n  api_key: [broken\n").unwrap();
    let (mask, fault) = SecretMask::load_partial(home.path());
    assert!(fault.is_some());
    let (_, jwt) = shapes::forms()[0].clone();
    assert_eq!(mask.mask_str(&jwt).unwrap(), "<masked: JWT>");
    // The mask texts a scan-guard write must not add include the shape texts and the run token's.
    for text in [
      "<masked: JWT>",
      "<masked: JWE>",
      "<masked: Databricks token>",
      "<masked: GitHub token>",
      "<masked: Google OAuth token>",
      "<masked: AWS session token>",
      "<masked: run token>",
    ] {
      assert!(mask_form_texts(text).count() == 1, "{text}");
    }
    assert_eq!(mask.entry_in(jwt.as_bytes()).as_deref(), Some("secret JWT"));
  }
}
