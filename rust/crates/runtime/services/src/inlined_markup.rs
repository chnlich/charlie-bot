//! The served form of a page's markup: its comments leave the text.
//!
//! A page's markup carries comments that explain the layout to an editor, and the browser reads none of them. This
//! module removes each `<!-- ... -->` that stands outside a tag and outside the text of an element the browser takes
//! whole. That text keeps its bytes: a script or a stylesheet, a text area, a title, a preformatted block, and the
//! elements whose text is not markup (`xmp`, `iframe`, `noembed`, `noframes`, `plaintext`). A script and a stylesheet
//! already travel in their served form, the build's minified script text and the stylesheet file as it stands, so the
//! strip reads them as opaque text.
//!
//! The strip is textual and keeps every other byte. A tag keeps its attributes, which may spell `<!--`, and a `<!--`
//! that never closes keeps the bytes after it, because only the author knows where that text ends.

/// The HTML `markup` with its markup comments removed.
///
/// A comment's bytes leave the text where markup outside a tag holds `<!--` through its close. A tag is copied whole,
/// quotes and all. The text of a raw-text element is copied whole, and its close tag matches its open tag's spelling
/// without regard to case, as the browser's does.
pub fn without_comments(markup: &str) -> String {
  let bytes = markup.as_bytes();
  let mut out = String::with_capacity(markup.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] != b'<' {
      // The run up to the next tag or comment is text the browser reads as it stands, so it moves in one copy.
      let end = markup[i..].find('<').map_or(markup.len(), |at| i + at);
      out.push_str(&markup[i..end]);
      i = end;
      continue;
    }
    if bytes[i..].starts_with(b"<!--") {
      match comment_end(markup, i) {
        Some(end) => i = end,
        None => {
          out.push_str(&markup[i..]);
          break;
        }
      }
      continue;
    }
    let end = tag_end(markup, i);
    let raw = raw_text_name(&markup[i..end]);
    out.push_str(&markup[i..end]);
    i = end;
    if let Some(name) = raw {
      let close = close_tag_start(markup, i, name);
      let after = if close < markup.len() { tag_end(markup, close) } else { markup.len() };
      out.push_str(&markup[i..after]);
      i = after;
    }
  }
  out
}

/// The byte index after the comment that starts at `start`, or `None` when it never closes.
///
/// A comment closes where the browser's tokenizer closes it: `<!-->` closes an empty one, `<!--->` one holding a dash,
/// and every other comment at its first `-->` or `--!>`. Following only `-->` would read the text between an abrupt
/// close and the next `-->` as comment, and delete visible markup.
///
/// The `--!>` search stops where the `-->` search found its close, because a close beyond it loses the comparison
/// anyway. A comment then costs the text up to its close, not the rest of the document.
fn comment_end(markup: &str, start: usize) -> Option<usize> {
  let rest = &markup[start + 4..];
  if rest.starts_with('>') {
    return Some(start + 5);
  }
  if rest.starts_with("->") {
    return Some(start + 6);
  }
  let close = rest.find("-->");
  let bounded = close.map_or(rest, |at| &rest[..at]);
  let abrupt = bounded.find("--!>").map(|at| start + 4 + at + 4);
  match (close.map(|at| start + 4 + at + 3), abrupt) {
    (Some(found), Some(abrupt)) => Some(found.min(abrupt)),
    (Some(found), None) => Some(found),
    (None, abrupt) => abrupt,
  }
}

/// The byte index after the tag that starts at `start`, past its closing `>`. A `>` inside a quoted attribute value
/// does not end the tag.
fn tag_end(markup: &str, start: usize) -> usize {
  let bytes = markup.as_bytes();
  let mut quote = None;
  let mut i = start + 1;
  while i < bytes.len() {
    let byte = bytes[i];
    match quote {
      Some(open) => {
        if byte == open {
          quote = None;
        }
      }
      None => match byte {
        b'"' | b'\'' => quote = Some(byte),
        b'>' => return i + 1,
        _ => {}
      },
    }
    i += 1;
  }
  bytes.len()
}

/// The element a tag opens whose text the browser takes whole, if any: a raw-text element, an RCDATA one, a
/// preformatted block, or the `plaintext` element, whose text is the rest of the document. A comment-shaped run inside
/// it is text.
fn raw_text_name(tag: &str) -> Option<&'static str> {
  let rest = &tag[1..];
  [
    "script",
    "style",
    "textarea",
    "title",
    "pre",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
  ]
  .into_iter()
  .find(|name| name_follows(rest, name))
}

/// Whether `rest` starts with the element name `name` as a whole name: the bytes after it end a tag name.
fn name_follows(rest: &str, name: &str) -> bool {
  let bytes = rest.as_bytes();
  let name = name.as_bytes();
  bytes.len() >= name.len()
    && bytes[..name.len()].eq_ignore_ascii_case(name)
    && is_tag_name_end(bytes.get(name.len()).copied())
}

/// Whether `byte` ends a tag name: the end of the markup, `>`, `/`, or a whitespace character the HTML tokenizer takes.
fn is_tag_name_end(byte: Option<u8>) -> bool {
  matches!(byte, None | Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\x0c' | b'\r'))
}

/// The byte index where the close tag of raw-text element `name` starts at or after `from`, or the end of `markup`
/// when the element never closes.
fn close_tag_start(markup: &str, from: usize, name: &str) -> usize {
  let bytes = markup.as_bytes();
  let name = name.as_bytes();
  let mut i = from;
  while let Some(found) = markup[i..].find("</") {
    let at = i + found;
    let after_name = at + 2 + name.len();
    if bytes.len() >= after_name
      && bytes[at + 2..after_name].eq_ignore_ascii_case(name)
      && is_tag_name_end(bytes.get(after_name).copied())
    {
      return at;
    }
    i = at + 2;
  }
  markup.len()
}

#[cfg(test)]
mod tests {
  use super::without_comments;

  #[test]
  fn a_markup_comment_leaves_the_text_and_its_neighbours_keep_every_byte() {
    assert_eq!(without_comments("<p>a</p><!-- note --><p>b</p>"), "<p>a</p><p>b</p>");
    assert_eq!(
      without_comments("<!DOCTYPE html>\n<!-- x -->\n<html></html>"),
      "<!DOCTYPE html>\n\n<html></html>"
    );
    assert_eq!(without_comments("中文<!-- 注释 -->中文"), "中文中文");
  }

  #[test]
  fn a_tag_keeps_an_attribute_that_spells_a_comment() {
    let markup = "<div title=\"a <!-- b\" data-x='c --> d'>x</div>";
    assert_eq!(without_comments(markup), markup);
  }

  #[test]
  fn a_script_or_style_keeps_its_bytes_and_a_comment_after_it_goes() {
    let markup = "<script>const url = '<!-- keep -->'; // <!-- keep\n</script><!-- gone --><style>/* <!-- keep --> */</style>";
    assert_eq!(
      without_comments(markup),
      "<script>const url = '<!-- keep -->'; // <!-- keep\n</script><style>/* <!-- keep --> */</style>"
    );
  }

  #[test]
  fn every_element_whose_text_the_browser_takes_whole_keeps_it() {
    let raw = "<xmp><!-- keep --></xmp><iframe><!-- keep --></iframe><noembed><!-- keep --></noembed>\
      <noframes><!-- keep --></noframes><pre><!-- keep --></pre><textarea><!-- keep --></textarea>";
    assert_eq!(without_comments(&format!("{raw}<!-- gone -->")), raw);
    let title = "<title>a <!-- b</title>";
    assert_eq!(without_comments(&format!("{title}<!-- gone -->")), title);
  }

  #[test]
  fn a_preformatted_name_is_matched_whole() {
    assert_eq!(without_comments("<preview><!-- gone --></preview>"), "<preview></preview>");
  }

  #[test]
  fn an_abrupt_close_ends_the_comment_where_the_browser_ends_it() {
    assert_eq!(without_comments("<!--><p>keep</p><!-- gone -->"), "<p>keep</p>");
    assert_eq!(without_comments("<!----><p>keep</p><!-- gone -->"), "<p>keep</p>");
    assert_eq!(without_comments("<p>a</p><!-- x --!><p>b</p>"), "<p>a</p><p>b</p>");
  }

  #[test]
  fn the_earlier_of_the_two_closes_ends_the_comment() {
    assert_eq!(without_comments("<p>a</p><!-- x --!> b --><p>c</p>"), "<p>a</p> b --><p>c</p>");
    assert_eq!(without_comments("<p>a</p><!-- x --> b --!><p>c</p>"), "<p>a</p> b --!><p>c</p>");
  }

  #[test]
  fn a_close_tag_matches_its_open_tag_without_regard_to_case() {
    let script = "<SCRIPT>x='<!-- keep -->'</sCrIpT>";
    assert_eq!(without_comments(&format!("{script}<!-- gone -->")), script);
  }

  #[test]
  fn a_form_feed_ends_a_tag_name() {
    let script = "<script\x0c>x='<!-- keep -->'</script>";
    assert_eq!(without_comments(&format!("{script}<!-- gone -->")), script);
  }

  #[test]
  fn an_unclosed_comment_keeps_the_bytes_after_it() {
    let markup = "<p>a</p><!-- never closed <p>b</p>";
    assert_eq!(without_comments(markup), markup);
  }
}
