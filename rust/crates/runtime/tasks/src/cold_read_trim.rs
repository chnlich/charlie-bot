//! The page source that a cold read reads. `sanitize_page_source` is the one owner of the rewriting that the cold-read
//! input applies to a page's HTML: each `data:` URI, and the body of each `style`, `script` and `svg` element, becomes a
//! size placeholder. The tags and their attributes stay byte for byte.

use std::borrow::Cow;

/// Replaces each `data:` URI and each stripped element body in a page source. The result borrows the page when nothing
/// changes. The visible text of the result equals the visible text of the page: a `style` or `script` body is not
/// visible text, and the svg placeholder sits in a comment.
pub fn sanitize_page_source(page_text: &str) -> Cow<'_, str> {
  let uris = omit_data_uris(page_text);
  match strip_element_bodies(&uris) {
    Some(stripped) => Cow::Owned(stripped),
    None => uris,
  }
}

/// The elements whose bodies the cold read does not need: `style` and `script` hold code, and `svg` holds drawing.
const STRIPPED_ELEMENTS: [&str; 3] = ["style", "script", "svg"];
/// The svg children that stay verbatim, because their text is the diagram's labels. A `foreignobject` holds HTML text,
/// which the page's visible text carries. The names are lowercase, as the search runs on a lowercased copy.
const SVG_KEPT_ELEMENTS: [&str; 3] = ["text", "title", "foreignobject"];

/// The source with each stripped element's body replaced, or `None` when no body changes. The search runs on a
/// lowercased copy of the source: ASCII lowercasing keeps every byte offset, so an offset in the copy indexes the source.
fn strip_element_bodies(source: &str) -> Option<String> {
  let lower = source.to_ascii_lowercase();
  let mut out: Option<String> = None;
  let mut copied = 0;
  let mut cursor = 0;
  while let Some((tag_start, name)) = next_open_tag(&lower, cursor, &STRIPPED_ELEMENTS) {
    let Some(open_end) = tag_end(&lower, tag_start) else { break };
    cursor = open_end;
    if lower[tag_start..open_end].ends_with("/>") {
      continue;
    }
    let body_end = if name == "svg" {
      find_tag(&lower, open_end, &format!("</{name}")).unwrap_or(lower.len())
    } else {
      find_raw_closing_tag(&lower, open_end, &format!("</{name}")).unwrap_or(lower.len())
    };
    let body = &source[open_end..body_end];
    let replacement = match name {
      "svg" => trim_svg_body(body, &lower[open_end..body_end]),
      _ if body.is_empty() => String::new(),
      _ => format!("[{} B omitted]", body.len()),
    };
    if replacement != body {
      let buffer = out.get_or_insert_with(|| String::with_capacity(source.len()));
      buffer.push_str(&source[copied..open_end]);
      buffer.push_str(&replacement);
      copied = body_end;
    }
    cursor = body_end;
  }
  out.map(|mut stripped| {
    stripped.push_str(&source[copied..]);
    stripped
  })
}

/// The svg body with each child that is not kept replaced by a placeholder. The kept children stay verbatim.
fn trim_svg_body(body: &str, lower: &str) -> String {
  let mut out = String::with_capacity(body.len());
  let mut gap_start = 0;
  let mut cursor = 0;
  while let Some((start, name)) = next_open_tag(lower, cursor, &SVG_KEPT_ELEMENTS) {
    let end = kept_element_end(lower, start, name);
    push_svg_gap(&mut out, &body[gap_start..start]);
    out.push_str(&body[start..end]);
    gap_start = end;
    cursor = end;
  }
  push_svg_gap(&mut out, &body[gap_start..]);
  out
}

/// Writes the text between kept svg children: whitespace stays, and any other text becomes a placeholder. The
/// placeholder is a comment, so the visible text of the page does not gain it.
fn push_svg_gap(out: &mut String, gap: &str) {
  if gap.trim().is_empty() {
    out.push_str(gap);
  } else {
    out.push_str(&format!("<!--[{} B svg omitted]-->", gap.len()));
  }
}

/// The byte offset just past a kept svg child that starts at `start`: its closing tag, or its own tag when it is
/// self-closing. A child with no closing tag runs to the end of the body.
fn kept_element_end(lower: &str, start: usize, name: &str) -> usize {
  let Some(open_end) = tag_end(lower, start) else { return lower.len() };
  if lower[start..open_end].ends_with("/>") {
    return open_end;
  }
  find_tag(lower, open_end, &format!("</{name}"))
    .and_then(|close| tag_end(lower, close))
    .unwrap_or(lower.len())
}

/// The first opening tag at or after `from` whose name is one of `names`, with that name. Comments and quoted
/// attributes are skipped, so markup-looking text inside either does not become a tag.
fn next_open_tag<'a>(lower: &str, from: usize, names: &[&'a str]) -> Option<(usize, &'a str)> {
  names
    .iter()
    .filter_map(|&name| find_tag(lower, from, &format!("<{name}")).map(|start| (start, name)))
    .min_by_key(|&(start, _)| start)
}

/// The byte offset of the first tag at or after `from` with this prefix. It skips comments and complete tags, so a
/// closing-tag string inside an attribute cannot close its containing element. The prefix ends at a tag-name
/// boundary: whitespace, `>` or `/`, so `<textPath` does not match `<text`.
fn find_tag(lower: &str, from: usize, prefix: &str) -> Option<usize> {
  let bytes = lower.as_bytes();
  let mut index = from;
  while index < bytes.len() {
    if bytes[index..].starts_with(b"<!--") {
      index = bytes[index + 4..]
        .windows(3)
        .position(|window| window == b"-->")
        .map_or(bytes.len(), |offset| index + 4 + offset + 3);
      continue;
    }
    if bytes[index..].starts_with(b"<![cdata[") {
      index = bytes[index + 9..]
        .windows(3)
        .position(|window| window == b"]]>")
        .map_or(bytes.len(), |offset| index + 9 + offset + 3);
      continue;
    }
    if bytes[index..].starts_with(prefix.as_bytes()) {
      let after = index + prefix.len();
      if bytes
        .get(after)
        .is_none_or(|&byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
      {
        return Some(index);
      }
    }
    if bytes[index] == b'<'
      && bytes
        .get(index + 1)
        .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'/' | b'!' | b'?'))
    {
      index = tag_end(lower, index).unwrap_or(bytes.len());
    } else {
      index += 1;
    }
  }
  None
}

/// The first raw-text closing tag at or after `from`, with a tag-name boundary. In `style` and `script`, the HTML
/// parser recognizes this sequence even when it appears in a code string.
fn find_raw_closing_tag(lower: &str, from: usize, prefix: &str) -> Option<usize> {
  let mut at = from;
  while let Some(offset) = lower[at..].find(prefix) {
    let start = at + offset;
    let after = start + prefix.len();
    if lower
      .as_bytes()
      .get(after)
      .is_none_or(|&byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
    {
      return Some(start);
    }
    at = after;
  }
  None
}

/// The byte offset just past the `>` that closes the tag starting at `start`.
fn tag_end(lower: &str, start: usize) -> Option<usize> {
  let mut quote = None;
  for (offset, byte) in lower.as_bytes()[start..].iter().copied().enumerate() {
    match (quote, byte) {
      (Some(active), current) if active == current => quote = None,
      (None, b'"' | b'\'') => quote = Some(byte),
      (None, b'>') => return Some(start + offset + 1),
      _ => {}
    }
  }
  None
}

/// The scheme a data URI starts with.
const DATA_SCHEME: &[u8] = b"data:";

/// The bytes that end a data URI's payload: the quote of its attribute or `url("...")`, the `)` of `url(...)`, the
/// `>` of an unquoted attribute or tag, and the whitespace before a `srcset` descriptor. A base64 payload holds none
/// of them, and a percent-encoded payload writes them as `%XX`.
const DATA_PAYLOAD_END: &[u8] = b"\"')<> \t\r\n\x0c";

/// Whether `byte` can continue the name a scheme follows, so that `metadata:` is not read as `data:`.
fn continues_name(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+')
}

/// The byte offset of the comma that ends a data URI's header, when `bytes` at `start` holds a header. A header is an
/// empty media type or a `type/subtype`, followed by `;name=value` parameters (RFC 2397).
fn data_header_end(bytes: &[u8], start: usize) -> Option<usize> {
  let mut index = start;
  while index < bytes.len() {
    match bytes[index] {
      b',' => {
        let header = &bytes[start..index];
        let media = header.split(|&byte| byte == b';').next().unwrap_or(header);
        let plausible = media.is_empty() || media.contains(&b'/');
        return plausible.then_some(index);
      }
      b if DATA_PAYLOAD_END.contains(&b) => return None,
      _ => index += 1,
    }
  }
  None
}

/// Whether a data URI header (the bytes between `data:` and the comma) carries the `;base64` parameter, whose
/// alphabet excludes the comma a `srcset` uses between candidates.
fn is_base64_header(header: &[u8]) -> bool {
  header
    .rsplit(|&byte| byte == b';')
    .next()
    .is_some_and(|part| part.eq_ignore_ascii_case(b"base64"))
}

/// Whether a byte belongs to the base64 alphabet, padding included.
fn is_base64_byte(byte: u8) -> bool {
  byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

/// Whether a token is a srcset descriptor: a number and its unit, as in `2x`, `480w`, or `1.5x`.
fn is_srcset_descriptor(token: &[u8]) -> bool {
  token.split_last().is_some_and(|(unit, number)| {
    matches!(unit, b'w' | b'x' | b'h')
      && !number.is_empty()
      && number.iter().all(|&byte| byte.is_ascii_digit() || byte == b'.')
  })
}

/// The byte offset where the payload starting at `start` ends. A base64 payload inside quotes (`wraps`) may wrap onto
/// further lines, which a URL parser strips, so whitespace followed by a base64 token continues it; a srcset
/// descriptor after whitespace does not.
fn data_payload_end(bytes: &[u8], start: usize, base64: bool, wraps: bool) -> usize {
  let mut end = start;
  loop {
    while end < bytes.len()
      && !DATA_PAYLOAD_END.contains(&bytes[end])
      && !(base64 && bytes[end] == b',')
    {
      end += 1;
    }
    if !wraps {
      return end;
    }
    let token_start =
      end + bytes[end..].iter().take_while(|byte| byte.is_ascii_whitespace()).count();
    let token_end =
      token_start + bytes[token_start..].iter().take_while(|&&byte| is_base64_byte(byte)).count();
    if token_start == end
      || token_end == token_start
      || is_srcset_descriptor(&bytes[token_start..token_end])
    {
      return end;
    }
    end = token_end;
  }
}

/// The omitted payload's size as the placeholder states it: `512 B`, `1.4 KB`, `2.0 MB`.
fn omitted_size(bytes: usize) -> String {
  const KB: f64 = 1024.0;
  const MB: f64 = 1024.0 * 1024.0;
  let size = bytes as f64;
  if size >= MB {
    format!("{:.1} MB", size / MB)
  } else if size >= KB {
    format!("{:.1} KB", size / KB)
  } else {
    format!("{bytes} B")
  }
}

/// The page source a cold read sends: every `data:` URI replaced by `data:<header>,[<size> omitted]`. The header and
/// everything else in the source stay byte for byte. Inline screenshots make a self-contained page megabytes wide,
/// while a linked file keeps it at text size; the placeholder keeps the prompt at text size without touching the file.
fn omit_data_uris(page_text: &str) -> Cow<'_, str> {
  let bytes = page_text.as_bytes();
  let mut replaced: Option<String> = None;
  let mut copied = 0;
  let mut index = 0;
  while index + DATA_SCHEME.len() <= bytes.len() {
    let scheme = &bytes[index..index + DATA_SCHEME.len()];
    if !scheme.eq_ignore_ascii_case(DATA_SCHEME) || (index > 0 && continues_name(bytes[index - 1]))
    {
      index += 1;
      continue;
    }
    let header_start = index + DATA_SCHEME.len();
    let Some(comma) = data_header_end(bytes, header_start) else {
      index += 1;
      continue;
    };
    let payload_start = comma + 1;
    let base64 = is_base64_header(&bytes[header_start..comma]);
    let quoted = index > 0 && matches!(bytes[index - 1], b'"' | b'\'');
    let payload_end = data_payload_end(bytes, payload_start, base64, base64 && quoted);
    let out = replaced.get_or_insert_with(|| String::with_capacity(page_text.len()));
    out.push_str(&page_text[copied..payload_start]);
    out.push_str(&format!("[{} omitted]", omitted_size(payload_end - payload_start)));
    copied = payload_end;
    index = payload_end;
  }
  match replaced {
    None => Cow::Borrowed(page_text),
    Some(mut out) => {
      out.push_str(&page_text[copied..]);
      Cow::Owned(out)
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_data_word_in_the_page_text_is_not_replaced() {
    let page = "<p>metadata: a/b, and the data: schema, and data:foo, stay as prose.</p>";
    assert_eq!(omit_data_uris(page).as_ref(), page);
  }

  #[test]
  fn a_base64_payload_wrapped_inside_quotes_is_replaced_whole() {
    let page = r#"<img src="data:image/png;base64,AAAA
BBBB
  CCCC" alt="wrapped"><p>after</p>"#;
    assert_eq!(
      omit_data_uris(page).as_ref(),
      r#"<img src="data:image/png;base64,[16 B omitted]" alt="wrapped"><p>after</p>"#
    );
  }

  #[test]
  fn an_unquoted_base64_payload_ends_at_its_whitespace() {
    let page = "<img src=data:image/png;base64,AAAA alt=Chart>";
    assert_eq!(
      omit_data_uris(page).as_ref(),
      "<img src=data:image/png;base64,[4 B omitted] alt=Chart>"
    );
  }

  #[test]
  fn style_and_script_bodies_are_replaced_and_their_tags_stay() {
    let css = "p{color:red}";
    let js = "var x=1;";
    let page = format!(
      "<head><style>{css}</style></head><body><script>{js}</script><script src=\"app.js\"></script><p>Hi</p></body>"
    );
    assert_eq!(
      sanitize_page_source(&page),
      format!(
        "<head><style>[{} B omitted]</style></head><body><script>[{} B omitted]</script>\
         <script src=\"app.js\"></script><p>Hi</p></body>",
        css.len(),
        js.len()
      )
    );
  }

  #[test]
  fn svg_geometry_is_replaced_and_its_title_and_text_stay() {
    let rect = r#"<rect x="0" y="0" width="5" height="5"/>"#;
    let page = format!(
      r#"<svg viewBox="0 0 10 10"><title>Flow</title>{rect}<text x="1" y="9">Start</text></svg>"#
    );
    assert_eq!(
      sanitize_page_source(&page),
      format!(
        r#"<svg viewBox="0 0 10 10"><title>Flow</title><!--[{} B svg omitted]--><text x="1" y="9">Start</text></svg>"#,
        rect.len()
      )
    );
  }

  #[test]
  fn svg_foreign_object_text_stays_and_a_self_closing_child_is_replaced() {
    let circle = r#"<circle r="3"/>"#;
    let page = format!(r#"<svg><foreignObject><div>Label</div></foreignObject>{circle}</svg>"#);
    assert_eq!(
      sanitize_page_source(&page),
      format!(
        r#"<svg><foreignObject><div>Label</div></foreignObject><!--[{} B svg omitted]--></svg>"#,
        circle.len()
      )
    );
  }

  #[test]
  fn a_text_path_child_is_not_taken_for_a_kept_text_element() {
    let path = r##"<textPath href="#p">Curved</textPath>"##;
    let page = format!("<svg>{path}</svg>");
    assert_eq!(
      sanitize_page_source(&page),
      format!("<svg><!--[{} B svg omitted]--></svg>", path.len())
    );
  }

  #[test]
  fn tags_and_attributes_stay_byte_for_byte_around_stripped_bodies() {
    let page = r#"<details open class="x"><summary>S</summary></details><div class="fork"><style>.a{}</style></div>"#;
    assert_eq!(
      sanitize_page_source(page),
      r#"<details open class="x"><summary>S</summary></details><div class="fork"><style>[4 B omitted]</style></div>"#
    );
  }

  #[test]
  fn quoted_delimiters_and_closing_tag_text_do_not_change_svg_attributes() {
    let page = r#"<svg data-note="a > b"><text data-note="</svg>">图表</text><rect x="1"/></svg>"#;
    let geometry = r#"<rect x="1"/>"#;
    assert_eq!(
      sanitize_page_source(page),
      format!(
        r#"<svg data-note="a > b"><text data-note="</svg>">图表</text><!--[{} B svg omitted]--></svg>"#,
        geometry.len()
      )
    );
  }

  #[test]
  fn markup_in_comments_is_not_treated_as_page_content() {
    let page = "<!-- <style>example</style> --><p>可见</p><style>x</style>";
    assert_eq!(
      sanitize_page_source(page),
      "<!-- <style>example</style> --><p>可见</p><style>[1 B omitted]</style>"
    );
  }
}
