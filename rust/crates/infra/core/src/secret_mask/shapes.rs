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

/// The stream bytes a read hands to the next for the boundary rule, oldest first. The longest
/// escape the rule reads ends in a CSI final byte — a written `\u001b`, `[`, up to
/// [`CSI_PARAMS`] parameter bytes and the final — so [`LEFT_BYTES`] holds it with room, and the
/// context stays bounded.
pub(crate) const LEFT_BYTES: usize = 48;

/// The most parameter and intermediate bytes one CSI scan steps over on its way to `ESC [`.
const CSI_PARAMS: usize = 32;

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

/// Scan `bytes` for token shapes. `left` is the stream bytes before `bytes[0]`, at most
/// [`LEFT_BYTES`] of them, which the boundary rule reads; `end` says the stream is complete.
/// Returns the closed matches and the index where the still-open tail begins (`bytes.len()`
/// when nothing is held).
pub(crate) fn scan(bytes: &[u8], left: &[u8], end: bool) -> (Vec<ShapeMatch>, usize) {
  let mut ctx = Ctx { bytes, eof: end, origin: 0, table: None, runs: [None; 6] };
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
    if word_continues(left, bytes, start, PREFIX_LITERALS[found.pattern().as_usize()]) {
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
      if word_continues(left, bytes, bytes.len() - k, PREFIX_LITERALS[id]) {
        continue;
      }
      prefix_hold = bytes.len() - k;
      break;
    }
  }
  (matches, hold.min(prefix_hold))
}

/// The byte at stream position `at`: `bytes[at]` for `at >= 0`, and `left`'s tail — the stream
/// bytes before `bytes[0]`, at most [`LEFT_BYTES`] of them — for `at < 0`.
fn stream_byte(left: &[u8], bytes: &[u8], at: isize) -> Option<u8> {
  if at >= 0 {
    bytes.get(at as usize).copied()
  } else {
    let back = (-at) as usize;
    (back <= left.len()).then(|| left[left.len() - back])
  }
}

/// The boundary context after `released` stream bytes: the last [`LEFT_BYTES`] bytes before the
/// new window, oldest first. `left` is the previous context.
pub(crate) fn context(left: &[u8], released: &[u8]) -> Vec<u8> {
  if released.len() >= LEFT_BYTES {
    return released[released.len() - LEFT_BYTES..].to_vec();
  }
  let mut kept = Vec::with_capacity(LEFT_BYTES);
  let from_old = LEFT_BYTES - released.len();
  kept.extend_from_slice(&left[left.len().saturating_sub(from_old)..]);
  kept.extend_from_slice(released);
  kept
}

/// Whether a shape start at `start` continues a word of the literal's own characters: the byte
/// before it is one and does not end an escape sequence. An escape sequence is a boundary, not
/// part of a word, so a token after `\n` or an ANSI color code still masks.
fn word_continues(left: &[u8], bytes: &[u8], start: usize, literal: &str) -> bool {
  let prev = start as isize - 1;
  stream_byte(left, bytes, prev)
    .is_some_and(|b| word_byte(literal).matches(b) && !escape_ends_at(left, bytes, prev))
}

/// Whether the byte at stream position `pos` is the last byte of an escape sequence: a written
/// `\n`-style escape, `\xHH`, `\uHHHH`, a `%XX` percent escape, or a CSI sequence
/// `ESC [ <params> <letter>` whose ESC is raw or written. The backslash of a written escape
/// may itself be escaped any number of times — a log inside a log — which the one-byte lookback
/// covers without counting.
fn escape_ends_at(left: &[u8], bytes: &[u8], pos: isize) -> bool {
  let Some(b) = stream_byte(left, bytes, pos) else {
    return false;
  };
  let at = |back: isize| stream_byte(left, bytes, pos - back);
  if matches!(b, b'n' | b't' | b'r' | b'b' | b'f' | b'v' | b'0') && at(1) == Some(b'\\') {
    return true;
  }
  if b.is_ascii_hexdigit() {
    let hex = |back: isize| at(back).is_some_and(|h| h.is_ascii_hexdigit());
    // `\xHH`
    if hex(1) && at(2) == Some(b'x') && at(3) == Some(b'\\') {
      return true;
    }
    // `\uHHHH`
    if hex(1) && hex(2) && hex(3) && at(4) == Some(b'u') && at(5) == Some(b'\\') {
      return true;
    }
    // `%XX`
    if hex(1) && at(2) == Some(b'%') {
      return true;
    }
  }
  csi_ends_at(left, bytes, pos, b)
}

/// Whether `b` at `pos` is the final byte of a CSI sequence: parameter and intermediate bytes
/// back to `ESC [`, the ESC raw or in its written `\u001b`, `\x1b` or `\033` form.
fn csi_ends_at(left: &[u8], bytes: &[u8], pos: isize, b: u8) -> bool {
  if !(0x40..=0x7e).contains(&b) {
    return false;
  }
  let mut at = pos - 1;
  for _ in 0..CSI_PARAMS {
    match stream_byte(left, bytes, at) {
      Some(b'[') => return esc_before(left, bytes, at - 1),
      Some(byte) if (0x20..=0x3f).contains(&byte) => at -= 1,
      _ => return false,
    }
  }
  false
}

/// Whether an ESC byte — raw `0x1b` or the written `\u001b`, `\x1b` or `\033` — ends at `pos`,
/// the byte before a CSI `[`.
fn esc_before(left: &[u8], bytes: &[u8], pos: isize) -> bool {
  if stream_byte(left, bytes, pos) == Some(0x1b) {
    return true;
  }
  [b"\\u001b".as_slice(), b"\\x1b".as_slice(), b"\\033".as_slice()].iter().any(|written| {
    let len = written.len() as isize;
    (0..len).all(|k| {
      stream_byte(left, bytes, pos - k)
        .is_some_and(|got| got.eq_ignore_ascii_case(&written[(len - 1 - k) as usize]))
    })
  })
}

/// The byte class that makes a hit part of a longer word of the shape's own characters: the
/// token shapes use base64url, the AWS session token standard base64, which adds `+` and `/`.
fn word_byte(literal: &str) -> Class {
  if literal == AWS_PREFIX { Class::Aws } else { Class::B64Url }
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
      Verdict::Dead => gh_classic(ctx, start, 4, Class::Alnum, MIN_GH_BODY, GITHUB_MASK),
      verdict => verdict,
    },
    [b'g', b'h', b'p' | b'o' | b'u' | b'r', b'_', ..] => {
      gh_classic(ctx, start, 4, Class::Alnum, MIN_GH_BODY, GITHUB_MASK)
    }
    [b'g', b'i', b't', b'h', b'u', b'b', b'_', b'p', b'a', b't', b'_', ..] => {
      gh_classic(ctx, start, 11, Class::Pat, MIN_GITHUB_PAT_BODY, GITHUB_MASK)
    }
    [b'y', b'a', b'2', b'9', b'.', ..] => ya29(ctx, start),
    _ => Verdict::Dead,
  }
}

/// The byte classes a shape's body run scans; each verifier names its own.
#[derive(Clone, Copy)]
enum Class {
  /// `A-Za-z0-9_-`: JWT parts, and the word class of every shape but the AWS token's.
  B64Url,
  /// `A-Za-z0-9+/`: the AWS session token's body, padding aside.
  Aws,
  /// `0-9a-f`: the `dapi` hex body.
  Hex,
  /// `A-Za-z0-9`: the `gh*` bodies and the `ghs_` app id.
  Alnum,
  /// `A-Za-z0-9_`: the `github_pat_` body.
  Pat,
  /// `A-Za-z0-9_.-`: the `ya29.` tail, which may itself hold dots.
  Ya29,
}

impl Class {
  fn matches(self, b: u8) -> bool {
    match self {
      Self::B64Url => b.is_ascii_alphanumeric() || b == b'-' || b == b'_',
      Self::Aws => b.is_ascii_alphanumeric() || b == b'+' || b == b'/',
      Self::Hex => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
      Self::Alnum => b.is_ascii_alphanumeric(),
      Self::Pat => b.is_ascii_alphanumeric() || b == b'_',
      Self::Ya29 => b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'),
    }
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
  let e2 = if Class::B64Url.matches(b[p2]) { ctx.b64_end(p2) } else { p2 };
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
  if !Class::B64Url.matches(b[p3]) {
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
  if !Class::B64Url.matches(b[p4]) {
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
  if !Class::B64Url.matches(b[p5]) {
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
  let he = ctx.run_end(h0, Class::Hex);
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
  let ae = ctx.run_end(a0, Class::Alnum);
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
  class: Class,
  min: usize,
  mask: &'static str,
) -> Verdict {
  let b = ctx.bytes;
  let b0 = start + off;
  let be = ctx.run_end(b0, class);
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
  let te = ctx.run_end(t0, Class::Ya29);
  let mut end = te;
  while end > t0 && b[end - 1] == b'.' {
    end -= 1;
  }
  if te == len {
    if end - t0 < MIN_YA29_TAIL {
      return ctx.unresolved();
    }
    // Only trailing periods pass the bound: the token is within it, so it is masked now rather
    // than released, and the periods are not held.
    if end - start <= MAX_TOKEN_BYTES && te - start > MAX_TOKEN_BYTES {
      return Verdict::Match(end, GOOGLE_MASK);
    }
    return ctx.boundary(end, GOOGLE_MASK);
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
  let te = ctx.run_end(t0, Class::Aws);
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
  /// The last run answer per class: `(query position, run end)`. The candidates of one class
  /// arrive in order, so one slot each keeps every byte scanned once.
  runs: [Option<(usize, usize)>; 6],
}

impl Ctx<'_> {
  /// The shape did not resolve inside the window: hold it while a token of normal length can
  /// still complete, else let it go. A candidate of exactly [`MAX_TOKEN_BYTES`] may still be a
  /// whole token, so only a longer one is dead.
  fn unresolved(&self) -> Verdict {
    if self.eof || self.bytes.len() - self.origin > MAX_TOKEN_BYTES {
      Verdict::Dead
    } else {
      Verdict::Hold
    }
  }

  /// The shape is whole through `end == bytes.len()`; only its boundary is unconfirmed.
  fn boundary(&self, end: usize, mask: &'static str) -> Verdict {
    if self.eof { Verdict::Match(end, mask) } else { self.unresolved() }
  }

  /// The end of the `class` run starting at `i` (`i` may sit inside a run). The last answer per
  /// class answers a repeated start inside a known run in one lookup.
  fn run_end(&mut self, i: usize, class: Class) -> usize {
    if let Some((from, end)) = self.runs[class as usize]
      && from <= i
      && i <= end
    {
      return end;
    }
    let mut j = i;
    while j < self.bytes.len() && class.matches(self.bytes[j]) {
      j += 1;
    }
    self.runs[class as usize] = Some((i, j));
    j
  }

  /// The end of the base64url run starting at `i` (`i` indexes a base64url byte, or the run is
  /// empty). With a run table it is one lookup; without, a scan bounded by the token limit.
  fn b64_end(&mut self, i: usize) -> usize {
    if self.bytes.len() <= RUN_TABLE_MAX {
      if self.table.is_none() {
        let mut table = vec![0u32; self.bytes.len() + 1];
        table[self.bytes.len()] = self.bytes.len() as u32;
        for j in (0..self.bytes.len()).rev() {
          table[j] = if Class::B64Url.matches(self.bytes[j]) { table[j + 1] } else { j as u32 };
        }
        self.table = Some(table);
      }
      return self.table.as_ref().unwrap()[i] as usize;
    }
    let limit = (self.origin + MAX_TOKEN_BYTES).min(self.bytes.len());
    let mut j = i;
    while j < limit && Class::B64Url.matches(self.bytes[j]) {
      j += 1;
    }
    j
  }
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

/// The escape forms the boundary rule covers, as the text that can precede a token: the
/// written escapes (`\n` and kin, `\xHH`, `\uHHHH`, the backslash itself escaped once or
/// more), terminal color and erase sequences in their raw and written ESC forms, and
/// percent escapes.
#[cfg(test)]
pub(crate) fn escape_forms() -> Vec<(&'static str, String)> {
  vec![
    ("\\n", "\\n".to_string()),
    ("\\t", "\\t".to_string()),
    ("\\r", "\\r".to_string()),
    ("\\b", "\\b".to_string()),
    ("\\f", "\\f".to_string()),
    ("\\v", "\\v".to_string()),
    ("\\0", "\\0".to_string()),
    ("\\xHH", "\\x20".to_string()),
    ("\\uHHHH", "\\u0020".to_string()),
    ("escaped-backslash-n", "\\\\n".to_string()),
    ("escaped-backslash-x", "\\\\x20".to_string()),
    ("raw-esc-sgr", "\u{1b}[32m".to_string()),
    ("raw-esc-erase", "\u{1b}[2K".to_string()),
    ("u001b-sgr", "\\u001b[32m".to_string()),
    ("x1b-sgr", "\\x1b[32m".to_string()),
    ("033-sgr", "\\033[32m".to_string()),
    ("escaped-backslash-u001b", "\\\\u001b[32m".to_string()),
    ("percent-20", "%20".to_string()),
    ("percent-3d", "%3D".to_string()),
  ]
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_form_matches_once_with_its_mask() {
    for (name, token) in forms() {
      let text = format!("before {token} after");
      let (matches, hold) = scan(text.as_bytes(), &[], true);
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
      let (matches, _) = scan(text.as_bytes(), &[], true);
      assert!(matches.is_empty(), "{text}");
    }
  }

  #[test]
  fn the_payloads_inner_eyj_does_not_split_the_match_and_two_tokens_each_match() {
    // The JWT's second part starts with `eyJ` too; the whole token is still one match.
    let jwt = forms()[0].1.clone();
    let (matches, _) = scan(jwt.as_bytes(), &[], true);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].end - matches[0].start, jwt.len());
    // Two tokens with a delimiter between them each match.
    let pair = format!("{jwt} {}", forms()[2].1);
    let (matches, _) = scan(pair.as_bytes(), &[], true);
    assert_eq!(matches.len(), 2);
  }

  #[test]
  fn an_open_candidate_holds_the_tail_and_a_dead_one_releases() {
    let jwt = &forms()[0].1;
    // A prefix of the token holds from its start.
    let (matches, hold) = scan(&jwt.as_bytes()[..80], &[], false);
    assert!(matches.is_empty());
    assert_eq!(hold, 0);
    // Ordinary text holds nothing.
    let text = b"a prompt line without a token\n";
    let (matches, hold) = scan(text, &[], false);
    assert!(matches.is_empty());
    assert_eq!(hold, text.len());
    // At the end an unresolved candidate is dead and the tail is free.
    let (matches, hold) = scan(&jwt.as_bytes()[..80], &[], true);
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
    let (matches, hold) = scan(&window, &[], false);
    assert_eq!(matches.len(), 1);
    assert_eq!(hold, window.len());
    assert!(hold >= matches[0].end);
  }

  #[test]
  fn a_shape_start_after_an_escape_sequence_is_a_boundary() {
    for (escape_name, escape) in escape_forms() {
      for (shape, token) in forms() {
        let text = format!("pre {escape}{token} post");
        let (matches, hold) = scan(text.as_bytes(), &[], true);
        assert_eq!(matches.len(), 1, "{escape_name} {shape}");
        assert_eq!(hold, text.len(), "{escape_name} {shape}");
        let found = &matches[0];
        assert_eq!(found.start, "pre ".len() + escape.len(), "{escape_name} {shape}");
        assert_eq!(&text[found.start..found.end], token, "{escape_name} {shape}");
      }
    }
  }

  #[test]
  fn a_shape_start_inside_a_plain_word_or_an_incomplete_escape_stays_unmatched() {
    let (_, jwt) = forms()[0].clone();
    for prefix in [
      "a", "0", "_", "-",       // plain word bytes of the JWT's class
      "xn",      // `\n` without its backslash
      "%2G",     // not two hex digits
      "x[32m",   // CSI parameters with no ESC[
      "x\\u001", // an incomplete `\u` escape
      "x\\u00",  // two hex digits is still incomplete
    ] {
      let text = format!("{prefix}{jwt}");
      let (matches, _) = scan(text.as_bytes(), &[], true);
      assert!(matches.is_empty(), "{prefix}");
    }
    // `-` and `_` are not AWS word bytes, so they already bound an AWS token.
    let (_, aws) = forms()[10].clone();
    for prefix in ["-", "_"] {
      let text = format!("{prefix}{aws}");
      let (matches, _) = scan(text.as_bytes(), &[], true);
      assert_eq!(matches.len(), 1, "{prefix}");
    }
  }

  #[test]
  fn a_token_of_exactly_8kib_held_at_a_read_boundary_still_masks() {
    // `gho_` plus 8188 alphanumerics is exactly MAX_TOKEN_BYTES.
    let token = format!("gho_{}", run('a', MAX_TOKEN_BYTES - 4));
    assert_eq!(token.len(), MAX_TOKEN_BYTES);
    // The window ends on the token's last byte and the stream goes on: the candidate is held,
    // not released, because the token may still be exactly 8 KiB.
    let (matches, hold) = scan(token.as_bytes(), &[], false);
    assert!(matches.is_empty());
    assert_eq!(hold, 0);
    // The next read resolves it: the space ends the run and the whole token matches.
    let mut window = token.into_bytes();
    window.extend_from_slice(b" after");
    let (matches, hold) = scan(&window, &[], true);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].end - matches[0].start, MAX_TOKEN_BYTES);
    assert_eq!(hold, window.len());
    // One byte more passes the bound: an unclosed run is not held, and one that closes inside
    // the window is still masked.
    let mut over = format!("gho_{}", run('a', MAX_TOKEN_BYTES - 3)).into_bytes();
    let (matches, hold) = scan(&over, &[], false);
    assert!(matches.is_empty());
    assert_eq!(hold, over.len());
    over.push(b' ');
    let (matches, _) = scan(&over, &[], false);
    assert_eq!(matches.len(), 1);
  }

  #[test]
  fn an_8kib_token_before_a_period_at_a_read_boundary_is_masked() {
    let token = format!("ya29.{}", run('a', MAX_TOKEN_BYTES - 5));
    let window = format!("{token}.").into_bytes();
    let (matches, hold) = scan(&window, &[], false);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].end, MAX_TOKEN_BYTES);
    assert_eq!(hold, window.len());
  }

  #[test]
  #[ignore = "integration"]
  fn scan_time_of_repeated_shape_starts() {
    use std::time::Instant;
    for unit in ["ya29.", "github_pat_", "IQoJb3JpZ2lu", "eyJ", "dapi", "ghp_", "ghs_"] {
      let input = unit.repeat(64 * 1024 / unit.len());
      let start = Instant::now();
      let _ = scan(input.as_bytes(), &[], false);
      eprintln!("{unit}\t{:?}", start.elapsed());
    }
  }
}
