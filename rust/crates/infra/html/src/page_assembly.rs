//! The page assembly of a genre template: the template's head and style around a body fragment. `charliebot artifact
//! wrap` writes its pages through it, and so do the mock home's synthetic pages.

/// The byte offsets of a template's body content: the end of its `<body>` tag and the start of its `</body>` tag.
fn body_bounds(template: &str) -> Result<(usize, usize), String> {
  let body_open =
    template.find("<body").ok_or_else(|| "genre template has no <body> tag".to_string())?;
  let open_end = template[body_open..]
    .find('>')
    .map(|index| body_open + index + 1)
    .ok_or_else(|| "genre template has an incomplete <body> tag".to_string())?;
  let close =
    template.find("</body>").ok_or_else(|| "genre template has no </body> tag".to_string())?;
  Ok((open_end, close))
}

/// The content between a template's `<body>` tag and its `</body>` tag.
pub fn template_body(template: &str) -> Result<&str, String> {
  let (open_end, close) = body_bounds(template)?;
  Ok(&template[open_end..close])
}

/// The page of `template` with its body content replaced by `fragment`: the head, the style and the document's closing
/// tags stay as the template has them. `genre` names the page in a failure. Fails when the template has no body, or
/// when the assembled page holds a control byte other than a line feed, and then nothing is written.
pub fn assemble_page(genre: &str, template: &str, fragment: &str) -> Result<String, String> {
  let (open_end, close) = body_bounds(template)?;
  let assembled = format!(
    "{}\n{}\n{}",
    &template[..open_end],
    fragment.trim_end_matches('\n'),
    &template[close..]
  );
  let bad: Vec<(usize, u8)> = assembled
    .bytes()
    .enumerate()
    .filter_map(|(offset, byte)| (byte < 0x20 && byte != b'\n').then_some((offset, byte)))
    .collect();
  if !bad.is_empty() {
    let named = bad
      .iter()
      .map(|(offset, byte)| format!("0x{byte:02x} at offset {offset}"))
      .collect::<Vec<_>>()
      .join(", ");
    return Err(format!(
      "assembled {genre} page has {} non-LF control bytes; write aborted: {named}",
      bad.len()
    ));
  }
  Ok(assembled)
}
