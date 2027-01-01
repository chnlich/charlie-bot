//! The token shapes `SecretMask` covers with no stored value: the well-known forms a command
//! mints at run time. Each shape has one owner here. [`scan`] walks a byte window and returns
//! the closed matches plus the index where the still-open tail begins, so the caller holds back
//! only what can still become a token.

use std::sync::LazyLock;

use aho_corasick::AhoCorasick;

/// The largest token the shapes cover: 8 KiB. A candidate that cannot resolve within this many
/// bytes of its start is dead, so the held tail and the per-window scan stay bounded; beyond the
/// bound a longer run may stream through unmasked, which the limit allows.
const MAX_TOKEN_BYTES: usize = 8 * 1024;

/// Above this input size the base64url run table is not built; run scans are then bounded by
/// `MAX_TOKEN_BYTES` past the candidate instead. The relay's window stays far below this.
const RUN_TABLE_MAX: usize = 1 << 20;

/// The shortest `ya29.` tail that counts as a token; real ones run far longer.
const MIN_YA29_TAIL: usize = 20;
/// The shortest `github_pat_` body that counts as a token; real ones run far longer.
const MIN_GITHUB_PAT_BODY: usize = 40;
/// The shortest `gh<p|o|u|s|r>_` body that counts as a token.
const MIN_GH_BODY: usize = 36;
/// The shortest AWS session-token body that counts as a token; measured ones run far longer.
const MIN_AWS_BODY: usize = 200;
/// The JWE iv part is exactly this long, its tag part exactly [`JWE_TAG`].
const JWE_IV: usize = 16;
const JWE_TAG: usize = 22;
/// The JWS signature part is at least this long.
const JWS_SIGNATURE: usize = 43;
/// The `dapi` hex body is exactly this long.
const DATABRICKS_HEX: usize = 32;

/// The mask texts of the shapes, named by kind and never by token character.
pub(crate) const JWT_MASK: &str = "<masked: JWT>";
pub(crate) const JWE_MASK: &str = "<masked: JWE>";
pub(crate) const DATABRICKS_MASK: &str = "<masked: Databricks token>";
pub(crate) const GITHUB_MASK: &str = "<masked: GitHub token>";
pub(crate) const GOOGLE_MASK: &str = "<masked: Google OAuth token>";
pub(crate) const AWS_MASK: &str = "<masked: AWS session token>";

/// Every fixed mask text a shape produces; `mask_form_texts` counts them as mask form.
pub(crate) const MASK_TEXTS: &[&str] =
  &[JWT_MASK, JWE_MASK, DATABRICKS_MASK, GITHUB_MASK, GOOGLE_MASK, AWS_MASK];

/// The literal starts every shape begins with; a match is verified from each hit.
const PREFIX_LITERALS: [&str; 10] =
  ["eyJ", "dapi", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "ya29.", AWS_PREFIX];

/// The AWS session token's fixed start.
const AWS_PREFIX: &str = "IQoJb3JpZ2lu";

/// The longest literal, which bounds the tail a split prefix can hold.
const MAX_PREFIX: usize = 12;

static PREFIXES: LazyLock<AhoCorasick> = LazyLock::new(|| {
  AhoCorasick::new(PREFIX_LITERALS).expect("the shape prefixes are valid patterns")
});

/// A closed token match: `bytes[start..end]` becomes `mask`.
pub(crate) struct ShapeMatch {
  pub start: usize,
  pub end: usize,
  pub mask: &'static str,
}

/// What a candidate at the window's start turned out to be.
enum Verdict {
  /// It cannot become a covered token.
  Dead,
  /// It may still become one; hold the window from the candidate's start.
  Hold,
  /// It is a token through `end` (exclusive) with the given mask text.
  Match(usize, &'static str),
}

/// Scan `bytes` for token shapes. `left` is the byte before `bytes[0]` in the stream, or `None`
/// at its start; `end` says the stream is complete. Returns the closed matches and the index
/// where the still-open tail begins (`bytes.len()` when nothing is held).
pub(crate) fn scan(bytes: &[u8], left: Option<u8>, end: bool) -> (Vec<ShapeMatch>, usize) {
  let mut ctx = Ctx { bytes, eof: end, origin: 0, table: None };
  let mut matches = Vec::new();
  let mut resume = 0;
  let mut hold = bytes.len();
  for found in PREFIXES.find_overlapping_iter(bytes) {
    let start = found.start();
    if start < resume {
      continue;
    }
    // A prefix inside a longer word of the shape's own characters is part of that word, not
    // a token.
    let prev = if start == 0 { left } else { Some(bytes[start - 1]) };
    if prev.is_some_and(word_byte(PREFIX_LITERALS[found.pattern().as_usize()])) {
      continue;
    }
    ctx.origin = start;
    match verify(&mut ctx, start) {
      Verdict::Dead => {}
      Verdict::Hold => {
        hold = start;
        break;
      }
      Verdict::Match(end_at, mask) => {
        matches.push(ShapeMatch { start, end: end_at, mask });
        resume = end_at;
      }
    }
  }
  // A tail that is the start of a shape prefix may complete in the next read, so it is held
  // from its first byte: `e` then `yJ…` is still a JWT. The check is longest suffix first. At
  // the end of the stream nothing more comes, so the tail is free. The same word rule as a
  // prefix hit applies: a tail inside a longer word of token characters is not a token start,
  // and holding it would pin the whole window.
  let mut prefix_hold = bytes.len();
  if !end {
    for k in (1..=bytes.len().min(MAX_PREFIX)).rev() {
      let tail = &bytes[bytes.len() - k..];
      // Literals that share a prefix share a word class, so the first match decides.
      let Some((id, _)) =
        PREFIX_LITERALS.iter().enumerate().find(|(_, l)| l.as_bytes().starts_with(tail))
      else {
        continue;
      };
      let prev = if k == bytes.len() { left } else { Some(bytes[bytes.len() - k - 1]) };
      if prev.is_some_and(word_byte(PREFIX_LITERALS[id])) {
        continue;
      }
      prefix_hold = bytes.len() - k;
      break;
    }
  }
  (matches, hold.min(prefix_hold))
}

/// The byte class that makes a hit part of a longer word of the shape's own characters: the
/// token shapes use base64url, the AWS session token standard base64, which adds `+` and `/`.
fn word_byte(literal: &str) -> fn(u8) -> bool {
  if literal == AWS_PREFIX { is_aws } else { is_b64url }
}

fn verify(ctx: &mut Ctx, start: usize) -> Verdict {
  let b = ctx.bytes;
  if b[start..].starts_with(AWS_PREFIX.as_bytes()) {
    return aws(ctx, start);
  }
  match &b[start..] {
    [b'e', b'y', b'J', ..] => compact(ctx, start, false),
    [b'd', b'a', b'p', b'i', ..] => dapi(ctx, start),
    [b'g', b'h', b's', b'_', ..] => match ghs(ctx, start) {
      // `ghs_<36+>` is the classic form; only the `_<jwt>` body is the App form.
      Verdict::Dead => gh_classic(ctx, start, 4, is_alnum, MIN_GH_BODY, GITHUB_MASK),
      verdict => verdict,
    },
    [b'g', b'h', b'p' | b'o' | b'u' | b'r', b'_', ..] => {
      gh_classic(ctx, start, 4, is_alnum, MIN_GH_BODY, GITHUB_MASK)
    }
    [b'g', b'i', b't', b'h', b'u', b'b', b'_', b'p', b'a', b't', b'_', ..] => {
      gh_classic(ctx, start, 11, is_pat, MIN_GITHUB_PAT_BODY, GITHUB_MASK)
    }
    [b'y', b'a', b'2', b'9', b'.', ..] => ya29(ctx, start),
    _ => Verdict::Dead,
  }
}

/// `eyJ…` compact serialization: a JWS (`eyJ<hdr>.<eyJ<pay>.<sig>`) whose signature runs 43 or
/// more base64url characters, or a JWE (`eyJ<hdr>.<key>.<iv16>.<cipher>.<tag22>`). `jwt_only`
/// accepts just the JWS, for the `ghs_` body.
fn compact(ctx: &mut Ctx, start: usize, jwt_only: bool) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  let e1 = ctx.b64_end(start);
  if e1 == len {
    return ctx.unresolved();
  }
  if b[e1] != b'.' {
    return Verdict::Dead;
  }
  let p2 = e1 + 1;
  if p2 >= len {
    return ctx.unresolved();
  }
  let e2 = if is_b64url(b[p2]) { ctx.b64_end(p2) } else { p2 };
  if e2 == len {
    return ctx.unresolved();
  }
  if b[e2] != b'.' {
    return Verdict::Dead;
  }
  // The JWS wants part 2 to start with `eyJ`; the JWE takes any base64url run, empty included.
  let jws = e2 - p2 >= 3 && &b[p2..p2 + 3] == b"eyJ";
  let p3 = e2 + 1;
  if p3 >= len {
    return ctx.unresolved();
  }
  if !is_b64url(b[p3]) {
    return Verdict::Dead;
  }
  let e3 = ctx.b64_end(p3);
  let run3 = e3 - p3;
  if e3 == len {
    // Part 3 reaches the window's end: a JWS signature may still reach 43 characters, a JWE iv
    // may still reach 16 and its dot.
    if jws && run3 >= JWS_SIGNATURE {
      return ctx.boundary(e3, JWT_MASK);
    }
    return if (jws && run3 < JWS_SIGNATURE) || (!jwt_only && run3 <= JWE_IV) {
      ctx.unresolved()
    } else {
      Verdict::Dead
    };
  }
  if b[e3] == b'.' {
    if run3 == JWE_IV && !jwt_only {
      return jwe_rest(ctx, e3 + 1);
    }
    if jws && run3 >= JWS_SIGNATURE {
      return Verdict::Match(e3, JWT_MASK);
    }
    return Verdict::Dead;
  }
  // Part 3 is the last segment: only the JWS signature fits.
  if jws && run3 >= JWS_SIGNATURE {
    return Verdict::Match(e3, JWT_MASK);
  }
  Verdict::Dead
}

/// The tail of a JWE once its third part proved to be the 16-character iv: a nonempty ciphertext
/// part, then the 22-character tag.
fn jwe_rest(ctx: &mut Ctx, p4: usize) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  if p4 >= len {
    return ctx.unresolved();
  }
  if !is_b64url(b[p4]) {
    return Verdict::Dead;
  }
  let e4 = ctx.b64_end(p4);
  if e4 == len {
    return ctx.unresolved();
  }
  if b[e4] != b'.' {
    return Verdict::Dead;
  }
  let p5 = e4 + 1;
  if p5 >= len {
    return ctx.unresolved();
  }
  if !is_b64url(b[p5]) {
    return Verdict::Dead;
  }
  let e5 = ctx.b64_end(p5);
  let run5 = e5 - p5;
  if run5 < JWE_TAG {
    return if e5 == len { ctx.unresolved() } else { Verdict::Dead };
  }
  if run5 > JWE_TAG {
    return Verdict::Dead;
  }
  // The tag is exactly 22 characters; its run end is the boundary.
  if e5 == len {
    return ctx.boundary(e5, JWE_MASK);
  }
  Verdict::Match(e5, JWE_MASK)
}

/// `dapi` + 32 lowercase hex digits + an optional `-<digits>` suffix.
fn dapi(ctx: &mut Ctx, start: usize) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  let h0 = start + 4;
  let he = run_end(b, h0, is_hex);
  let run = he - h0;
  if run < DATABRICKS_HEX {
    return if he == len { ctx.unresolved() } else { Verdict::Dead };
  }
  if run > DATABRICKS_HEX {
    return Verdict::Dead;
  }
  if he == len {
    return ctx.boundary(he, DATABRICKS_MASK);
  }
  let mut end = he;
  if b[he] == b'-' {
    if he + 1 >= len {
      // A `-` at the window's end may still open the digit suffix; at the stream's end the
      // token is the hex part alone.
      return if ctx.eof { Verdict::Match(he, DATABRICKS_MASK) } else { ctx.unresolved() };
    }
    if b[he + 1].is_ascii_digit() {
      end = he + 1;
      while end < len && b[end].is_ascii_digit() {
        end += 1;
      }
      if end == len {
        return ctx.boundary(end, DATABRICKS_MASK);
      }
    }
  }
  // `he` ends the hex run and `end` ends the digit run, so the next byte is already outside.
  Verdict::Match(end, DATABRICKS_MASK)
}

/// `ghs_<appid>_<jws>`: a GitHub App token whose body is an app id, an underscore and a JWS.
fn ghs(ctx: &mut Ctx, start: usize) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  let a0 = start + 4;
  let ae = run_end(b, a0, is_alnum);
  if ae == a0 {
    return Verdict::Dead;
  }
  if ae == len {
    return ctx.unresolved();
  }
  if b[ae] != b'_' {
    return Verdict::Dead;
  }
  let jp = ae + 1;
  if jp + 3 > len {
    return ctx.unresolved();
  }
  if &b[jp..jp + 3] != b"eyJ" {
    return Verdict::Dead;
  }
  match compact(ctx, jp, true) {
    Verdict::Match(end_at, _) => Verdict::Match(end_at, GITHUB_MASK),
    verdict => verdict,
  }
}

/// `gh<p|o|u|r>_<body>` and `github_pat_<body>`: `min` or more characters of `class` after the
/// prefix at `off`.
fn gh_classic(
  ctx: &mut Ctx,
  start: usize,
  off: usize,
  class: fn(u8) -> bool,
  min: usize,
  mask: &'static str,
) -> Verdict {
  let b = ctx.bytes;
  let b0 = start + off;
  let be = run_end(b, b0, class);
  let run = be - b0;
  if be == b.len() {
    return if run >= min { ctx.boundary(be, mask) } else { ctx.unresolved() };
  }
  if run >= min { Verdict::Match(be, mask) } else { Verdict::Dead }
}

/// `ya29.` + a long tail of `[A-Za-z0-9_.-]` that may itself hold dots.
fn ya29(ctx: &mut Ctx, start: usize) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  let t0 = start + 5;
  let te = run_end(b, t0, is_ya29);
  let mut end = te;
  while end > t0 && b[end - 1] == b'.' {
    end -= 1;
  }
  if te == len {
    return if end - t0 >= MIN_YA29_TAIL {
      ctx.boundary(end, GOOGLE_MASK)
    } else {
      ctx.unresolved()
    };
  }
  if end - t0 >= MIN_YA29_TAIL { Verdict::Match(end, GOOGLE_MASK) } else { Verdict::Dead }
}

/// `IQoJb3JpZ2lu` + 200 or more standard-base64 characters (`A-Za-z0-9+/`) and up to two `=`
/// padding characters at the end. AWS fixes no maximum size, so the 8 KiB candidate bound of
/// [`Ctx::unresolved`] is the only cap.
fn aws(ctx: &mut Ctx, start: usize) -> Verdict {
  let b = ctx.bytes;
  let len = b.len();
  let t0 = start + AWS_PREFIX.len();
  let te = run_end(b, t0, is_aws);
  if te - t0 < MIN_AWS_BODY {
    return if te == len { ctx.unresolved() } else { Verdict::Dead };
  }
  if te == len {
    return ctx.boundary(te, AWS_MASK);
  }
  let mut end = te;
  while end < len && end - te < 2 && b[end] == b'=' {
    end += 1;
  }
  if end == len && end - te < 2 {
    // The window ends inside the padding: a second `=` may still come.
    return ctx.boundary(end, AWS_MASK);
  }
  Verdict::Match(end, AWS_MASK)
}

/// The per-candidate state the verifiers share.
struct Ctx<'a> {
  bytes: &'a [u8],
  /// The stream is complete: an unconfirmed boundary resolves as the window's end.
  eof: bool,
  /// The candidate's start; the size bound is measured from it.
  origin: usize,
  /// `Some` once built: `table[i]` is the end of the base64url run at `i`.
  table: Option<Vec<u32>>,
}

impl Ctx<'_> {
  /// The shape did not resolve inside the window: hold it while a token of normal length can
  /// still complete, else let it go.
  fn unresolved(&self) -> Verdict {
    if self.eof || self.bytes.len() - self.origin >= MAX_TOKEN_BYTES {
      Verdict::Dead
    } else {
      Verdict::Hold
    }
  }

  /// The shape is whole through `end == bytes.len()`; only its boundary is unconfirmed.
  fn boundary(&self, end: usize, mask: &'static str) -> Verdict {
    if self.eof { Verdict::Match(end, mask) } else { self.unresolved() }
  }

  /// The end of the base64url run starting at `i` (`i` indexes a base64url byte, or the run is
  /// empty). With a run table it is one lookup; without, a scan bounded by the token limit.
  fn b64_end(&mut self, i: usize) -> usize {
    if self.bytes.len() <= RUN_TABLE_MAX {
      if self.table.is_none() {
        let mut table = vec![0u32; self.bytes.len() + 1];
        table[self.bytes.len()] = self.bytes.len() as u32;
        for j in (0..self.bytes.len()).rev() {
          table[j] = if is_b64url(self.bytes[j]) { table[j + 1] } else { j as u32 };
        }
        self.table = Some(table);
      }
      return self.table.as_ref().unwrap()[i] as usize;
    }
    let limit = (self.origin + MAX_TOKEN_BYTES).min(self.bytes.len());
    let mut j = i;
    while j < limit && is_b64url(self.bytes[j]) {
      j += 1;
    }
    j
  }
}

fn run_end(bytes: &[u8], mut i: usize, class: fn(u8) -> bool) -> usize {
  while i < bytes.len() && class(bytes[i]) {
    i += 1;
  }
  i
}

fn is_b64url(b: u8) -> bool {
  b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Standard base64 without padding: the AWS session token's body alphabet.
fn is_aws(b: u8) -> bool {
  b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

fn is_hex(b: u8) -> bool {
  b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn is_alnum(b: u8) -> bool {
  b.is_ascii_alphanumeric()
}

fn is_pat(b: u8) -> bool {
  is_alnum(b) || b == b'_'
}

fn is_ya29(b: u8) -> bool {
  is_b64url(b) || b == b'.'
}

/// `ch` repeated `n` times: the measured forms below are built from repeated characters.
#[cfg(test)]
pub(crate) fn run(ch: char, n: usize) -> String {
  std::iter::repeat_n(ch, n).collect()
}

/// The measured forms, built from repeated characters: a JWT of 60.814.342, a JWE of
/// 176.22.16.1914.22, a Databricks token, the GitHub prefixes and a Google `ya29.` token.
#[cfg(test)]
pub(crate) fn forms() -> Vec<(&'static str, String)> {
  let jwt = format!("eyJ{}.eyJ{}.{}", run('a', 57), run('b', 811), run('c', 342));
  // The payload part must start with `eyJ`: it is the second `eyJ` run of `jwt`.
  let jwe = format!(
    "eyJ{}.eyJ{}.{iv}.{ct}.{tag}",
    run('a', 173),
    run('d', 19),
    iv = run('e', JWE_IV),
    ct = run('f', 1914),
    tag = run('g', JWE_TAG),
  );
  vec![
    ("jwt", jwt.clone()),
    ("jwe", jwe),
    ("databricks", format!("dapi{}-1", run('0', 8) + run('a', 24).as_str())),
    (
      "github_pat",
      format!("github_pat_{}", run('a', 40) + run('_', 20).as_str() + run('b', 22).as_str()),
    ),
    ("ghp", format!("ghp_{}", run('a', 20) + run('B', 16).as_str())),
    ("gho", format!("gho_{}", run('c', 36))),
    ("ghu", format!("ghu_{}", run('d', 36))),
    ("ghr", format!("ghr_{}", run('e', 36))),
    ("ghs-app", format!("ghs_1234567890_{jwt}")),
    ("google", format!("ya29.{}.{}.{}", run('a', 20), run('b', 20), run('c', 20))),
    // The AWS body mixes the standard-base64 `+` and `/` into alphanumerics.
    ("aws", format!("IQoJb3JpZ2lu{}{}{}==", run('a', 80), run('+', 60), run('/', 70),)),
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_form_matches_once_with_its_mask() {
    for (name, token) in forms() {
      let text = format!("before {token} after");
      let (matches, hold) = scan(text.as_bytes(), None, true);
      assert_eq!(matches.len(), 1, "{name}");
      assert_eq!(hold, text.len(), "{name}");
      let found = &matches[0];
      assert_eq!(&text[found.start..found.end], token, "{name}");
      let mask = match name {
        "jwt" => JWT_MASK,
        "jwe" => JWE_MASK,
        "databricks" => DATABRICKS_MASK,
        "google" => GOOGLE_MASK,
        "aws" => AWS_MASK,
        _ => GITHUB_MASK,
      };
      assert_eq!(found.mask, mask, "{name}");
    }
  }

  #[test]
  fn near_misses_stay_unmatched() {
    let short_sig = format!("eyJ{}.eyJ{}.{}", run('a', 57), run('b', 811), run('c', 20));
    let dapi_31 = format!("dapi{}", run('0', 31));
    let dapi_33 = format!("dapi{}", run('0', 33));
    let gh_short = format!("ghp_{}", run('a', 10));
    let git_hash = run('a', 40);
    let ya29_alone = "ya29.".to_string();
    let eyj_in_word = format!("monkey{}", run('J', 3));
    let aws_199 = format!("IQoJb3JpZ2lu{}", run('a', 199));
    let aws_alone = AWS_PREFIX.to_string();
    // A presigned URL's percent-encoded token breaks the base64 run before 200 characters.
    let presigned = format!(
      "https://example.test/?Action=X&X-Amz-Security-Token=IQoJb3JpZ2lu{}%2B{}",
      run('a', 50),
      run('b', 300),
    );
    for text in [
      short_sig,
      dapi_31,
      dapi_33,
      gh_short,
      git_hash,
      ya29_alone,
      eyj_in_word,
      aws_199,
      aws_alone,
      presigned,
    ] {
      let (matches, _) = scan(text.as_bytes(), None, true);
      assert!(matches.is_empty(), "{text}");
    }
  }

  #[test]
  fn the_payloads_inner_eyj_does_not_split_the_match_and_two_tokens_each_match() {
    // The JWT's second part starts with `eyJ` too; the whole token is still one match.
    let jwt = forms()[0].1.clone();
    let (matches, _) = scan(jwt.as_bytes(), None, true);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].end - matches[0].start, jwt.len());
    // Two tokens with a delimiter between them each match.
    let pair = format!("{jwt} {}", forms()[2].1);
    let (matches, _) = scan(pair.as_bytes(), None, true);
    assert_eq!(matches.len(), 2);
  }

  #[test]
  fn an_open_candidate_holds_the_tail_and_a_dead_one_releases() {
    let jwt = &forms()[0].1;
    // A prefix of the token holds from its start.
    let (matches, hold) = scan(&jwt.as_bytes()[..80], None, false);
    assert!(matches.is_empty());
    assert_eq!(hold, 0);
    // Ordinary text holds nothing.
    let text = b"a prompt line without a token\n";
    let (matches, hold) = scan(text, None, false);
    assert!(matches.is_empty());
    assert_eq!(hold, text.len());
    // At the end an unresolved candidate is dead and the tail is free.
    let (matches, hold) = scan(&jwt.as_bytes()[..80], None, true);
    assert!(matches.is_empty());
    assert_eq!(hold, 80);
  }

  #[test]
  fn a_literal_prefix_tail_inside_a_word_does_not_hold_the_window() {
    // A JWT signature can end in the bytes of a shape prefix (`ya29` then `.`): the tail is
    // inside the token's word, so it is no token start and the closed match must release.
    let jwt = forms()[0].1.clone();
    let signed = jwt.replacen(&run('c', 342), &format!("{}ya29.", run('c', 338)), 1);
    let window = format!("pre {signed}").into_bytes();
    let (matches, hold) = scan(&window, None, false);
    assert_eq!(matches.len(), 1);
    assert_eq!(hold, window.len());
    assert!(hold >= matches[0].end);
  }
}
