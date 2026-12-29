//! The mask over the secret values of `credentials.yaml` in agent tool output.
//!
//! A masked value is a text whose key name ends in `key`, `token`, `secret` or `password` and which has
//! `MIN_SECRET_CHARS` characters or more. Each occurrence becomes `<masked: credentials.yaml section.key>`, the value's
//! mask text. The file is read at each load, so a new or changed value counts at once.

use std::path::Path;

use aho_corasick::{AhoCorasick, MatchKind};

use crate::config::{CREDENTIALS_FILENAME, ConfigError};
use crate::credentials::{Unreadable, load_credentials};

/// A shorter value is left readable: it is a setting or a placeholder, and masking it would hit ordinary text.
const MIN_SECRET_CHARS: usize = 16;

/// The fixed text that every mask text starts with.
pub const MASK_PREFIX: &str = "<masked: credentials.yaml ";

/// The key-name endings that mark a secret. Descriptions, model names, client ids and folder ids end in none of them.
const SECRET_KEY_ENDINGS: [&str; 4] = ["key", "token", "secret", "password"];

struct Secret {
  value: Vec<u8>,
  mask: String,
}

/// The secret values of one profile and the matcher over them, in one order.
#[derive(Default)]
pub struct SecretMask {
  secrets: Vec<Secret>,
  /// `None` when there is no value to match.
  matcher: Option<AhoCorasick>,
  /// The secret entries that are references without a value, so their values are not covered.
  uncovered: Vec<Unreadable>,
}

impl SecretMask {
  /// The mask of `<home>/credentials.yaml`. A missing file masks nothing. The error of an unreadable or malformed file
  /// names the file alone: a parser's message can quote the file's content.
  pub fn load(home: &Path) -> Result<Self, ConfigError> {
    let credentials = load_credentials(home).map_err(|_| {
      ConfigError(format!(
        "secret mask: cannot read {}, so no value is masked",
        home.join(CREDENTIALS_FILENAME).display()
      ))
    })?;
    let is_secret_name = |key: &str| {
      let name = key.to_ascii_lowercase();
      SECRET_KEY_ENDINGS.iter().any(|ending| name.ends_with(ending))
    };
    let uncovered =
      credentials.unreadable().filter(|entry| is_secret_name(&entry.key)).cloned().collect();
    let secrets: Vec<Secret> = credentials
      .text_entries()
      .filter_map(|(section, key, text)| {
        // A YAML block scalar ends in a line end that the printed value need not carry.
        let value = text.trim_end_matches('\n');
        (is_secret_name(key) && value.chars().count() >= MIN_SECRET_CHARS).then(|| Secret {
          value: value.as_bytes().to_vec(),
          mask: format!("{MASK_PREFIX}{section}.{key}>"),
        })
      })
      .collect();
    // Leftmost-longest, so a value that holds another one wins.
    let matcher = (!secrets.is_empty())
      .then(|| {
        AhoCorasick::builder()
          .match_kind(MatchKind::LeftmostLongest)
          .build(secrets.iter().map(|secret| &secret.value))
      })
      .transpose()
      .map_err(|_| ConfigError("secret mask: cannot build the matcher".to_string()))?;
    Ok(Self { secrets, matcher, uncovered })
  }

  /// The secret entries this mask cannot cover, each with its reason.
  pub fn uncovered(&self) -> &[Unreadable] {
    &self.uncovered
  }

  /// Whether no value can be masked.
  pub fn is_empty(&self) -> bool {
    self.secrets.is_empty()
  }

  /// The mask text of each value that this mask covers.
  pub fn mask_texts(&self) -> impl Iterator<Item = &str> {
    self.secrets.iter().map(|secret| secret.mask.as_str())
  }

  /// The `section.key` of a value that `bytes` hold, or `None` when they hold none.
  pub fn entry_in(&self, bytes: &[u8]) -> Option<&str> {
    let found = self.matcher.as_ref()?.find(bytes)?;
    let mask = &self.secrets[found.pattern().as_usize()].mask;
    mask.strip_prefix(MASK_PREFIX)?.strip_suffix('>')
  }

  /// `bytes` with each value masked, or `None` when they hold none.
  pub fn mask_bytes(&self, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut pending = bytes.to_vec();
    let mut output = Vec::with_capacity(bytes.len());
    let masked = self.drain(&mut pending, true, &mut output);
    masked.then_some(output)
  }

  /// `text` with each value masked, or `None` when it holds none.
  pub fn mask_str(&self, text: &str) -> Option<String> {
    self.mask_bytes(text.as_bytes()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
  }

  /// Move the masked form of a stream's `pending` bytes into `output` and say whether a value was masked. Until `end`,
  /// a tail that could be the start of a value stays in `pending`, so a value split between two reads is still masked.
  pub fn drain(&self, pending: &mut Vec<u8>, end: bool, output: &mut Vec<u8>) -> bool {
    let hold = if end { pending.len() } else { self.unfinished_at(pending) };
    let mut at = 0;
    let mut masked = false;
    for found in self.matcher.iter().flat_map(|matcher| matcher.find_iter(pending.as_slice())) {
      if found.start() >= hold {
        break;
      }
      output.extend_from_slice(&pending[at..found.start()]);
      output.extend_from_slice(self.secrets[found.pattern().as_usize()].mask.as_bytes());
      at = found.end();
      masked = true;
    }
    let released = hold.max(at);
    output.extend_from_slice(&pending[at..released]);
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

/// Each text in `text` that has the form of a mask text, whether or not a stored value has that name now.
pub fn mask_form_texts(text: &str) -> impl Iterator<Item = &str> {
  text.match_indices(MASK_PREFIX).filter_map(move |(start, _)| {
    let rest = &text[start + MASK_PREFIX.len()..];
    let end = rest.find(['>', '\n'])?;
    (rest[end..].starts_with('>') && rest[..end].contains('.'))
      .then(|| &text[start..=start + MASK_PREFIX.len() + end])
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
      let (mut pending, mut output) = (Vec::new(), Vec::new());
      for (chunk, end) in [(&input.as_bytes()[..split], false), (&input.as_bytes()[split..], true)]
      {
        pending.extend_from_slice(chunk);
        mask.drain(&mut pending, end, &mut output);
      }
      assert_eq!(
        String::from_utf8(output).unwrap(),
        "\u{1}x <masked: credentials.yaml linear.api_key> synthetic-al",
        "split at {split}"
      );
    }
  }

  #[test]
  fn a_missing_file_masks_nothing_and_a_malformed_one_is_an_error_without_its_content() {
    let home = tempfile::tempdir().unwrap();
    assert!(SecretMask::load(home.path()).unwrap().is_empty());
    for text in [format!("linear: {ALPHA}\n"), format!("linear:\n  api_key: [{ALPHA}\n")] {
      let error = mask_of(&text).err().unwrap();
      assert!(!error.to_string().contains("synthetic-alpha"));
    }
  }
}
