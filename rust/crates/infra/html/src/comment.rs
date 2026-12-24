//! Where an HTML comment closes, as the browser's tokenizer reads it: `<!-->` closes an empty comment, `<!--->` one
//! holding a dash, and every other comment closes at its first `-->` or `--!>`. Following only `-->` would read the
//! text between an abrupt close and the next `-->` as comment.

/// The close of the comment whose `<!--` starts at `start`, as `(body_end, end)`: the byte index where the comment's
/// text ends and the byte index after the close. `None` when the comment never closes.
///
/// The search stops at the close, so a comment costs the text up to it and not the rest of the document.
pub fn comment_close(source: &str, start: usize) -> Option<(usize, usize)> {
  let body_start = start + 4;
  let body = &source[body_start..];
  if body.starts_with('>') {
    return Some((body_start, body_start + 1));
  }
  if body.starts_with("->") {
    return Some((body_start, body_start + 2));
  }
  let mut search = body_start;
  while let Some(relative) = source[search..].find("--") {
    let dashes = search + relative;
    let after_dashes = &source[dashes + 2..];
    if after_dashes.starts_with("!>") {
      return Some((dashes, dashes + 4));
    }
    if after_dashes.starts_with('>') {
      return Some((dashes, dashes + 3));
    }
    search = dashes + 1;
  }
  None
}
