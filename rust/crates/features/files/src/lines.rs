//! The numbered-lines view of a text file, which `?view=lines` asks for: each line has the id `L<n>`, so `#L<n>` opens
//! the page at that line and highlights it.

use std::fmt::Write;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use axum::response::Response;
use bytes::Bytes;
use charliebot_compat::mimetypes::MimeTypes;
use charliebot_compat::mimetypes_table::TEXT_HTML;
use charliebot_compat::static_files::{self, HeldFile};
use charliebot_core::paths;
use charliebot_html::{EscapeContext, escape};
use http::{HeaderMap, HeaderValue, Method, header};

use crate::listing::quote_path;

/// A larger file gets its plain answer.
pub(crate) const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// The page's own style is all it may load or run.
const POLICY: &str =
  "default-src 'none'; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'";

const TEMPLATE: &str = include_str!("lines_page.html");

/// The bytes of the file at `fs_path`, or `None` when it holds more than [`MAX_BYTES`]. The read is bounded, so a file
/// whose metadata understates its length is not read whole.
pub(crate) fn read_bounded(fs_path: &Path) -> io::Result<Option<Vec<u8>>> {
  let mut bytes = Vec::new();
  File::open(fs_path)?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
  Ok((bytes.len() as u64 <= MAX_BYTES).then_some(bytes))
}

/// The view of the file at `fs_path` that holds `bytes`, or `None` when the file has no view: an HTML file, bytes that
/// are not UTF-8 text, or more than [`MAX_BYTES`] of them. `url` is the decoded request path of the plain file.
pub(crate) fn answer(
  fs_path: &Path,
  url: &str,
  bytes: &[u8],
  mime_types: &MimeTypes,
  method: &Method,
  headers: &HeaderMap,
) -> Option<Response> {
  let guessed = mime_types.guess_type(&paths::display(fs_path));
  if matches!(guessed, Some(TEXT_HTML | "application/xhtml+xml")) || bytes.len() as u64 > MAX_BYTES
  {
    return None;
  }
  // A NUL byte is valid UTF-8, and no text file holds one.
  let text = std::str::from_utf8(bytes).ok().filter(|text| !text.contains('\0'))?;
  let name = escape(&fs_path.file_name()?.to_string_lossy(), EscapeContext::QuotedAttribute);
  let href = escape(&quote_path(url), EscapeContext::QuotedAttribute);
  // The template is cut before the values go in, so no value is read as a marker.
  let (head, tail) = TEMPLATE.split_once("{{lines}}").expect("the template marks its lines");
  let mut page = head.replace("{{href}}", &href).replace("{{name}}", &name);
  for (index, line) in text.lines().enumerate() {
    write!(page, r#"<div id="L{}">{}</div>"#, index + 1, escape(line, EscapeContext::Text))
      .expect("writing to a string succeeds");
  }
  page.push_str(tail);
  let mut response = static_files::serve_held(
    Path::new("lines.html"),
    &HeldFile::new(Bytes::from(page)),
    None,
    mime_types,
    method,
    headers,
  );
  response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(POLICY));
  Some(response)
}
