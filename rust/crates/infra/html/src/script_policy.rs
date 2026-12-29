//! Which script an HTML page the file server answers may run: the policies it sends, and the detection of the scripts a
//! document carries.
//!
//! The detection picks the view or the line a file gets. It never decides whether a file is safe: every policy here and
//! in the artifact view keeps a page's script off the CharlieBot origin, so a wrong guess costs a function only.

use std::borrow::Cow;
use std::ops::Range;

use crate::script_spelling::Spelling;
use crate::{EventKind, ParseError, parse_with};

/// The policy of a document whose scripts run with no origin, so with no key and no login.
pub const ISOLATED_POLICY: &str = "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox allow-forms allow-downloads allow-modals";

/// The policy of a document with no script of its own. It keeps the origin, so local images and styles load, and its
/// forms cannot post: a form on it would carry the operator's cookie.
pub const NO_SCRIPT_POLICY: &str = "script-src 'none'; form-action 'none'";

/// The scripts a page may hold without counting as its own: files by exact address, inline scripts by exact text. An
/// inline script in another spelling ([`crate::script_spelling`]), or a file of the same package at another version,
/// does not count either: the server sends the template's element in its place.
#[derive(Debug, Default)]
pub struct AllowedScripts {
  pub srcs: Vec<String>,
  pub inline: Vec<String>,
  /// The template's whole element of each entry of `srcs`, then of `inline`, in the same order.
  src_elements: Vec<String>,
  inline_elements: Vec<String>,
}

impl AllowedScripts {
  /// The script files and inline scripts of a template.
  pub fn of(template: &str) -> Result<Self, ParseError> {
    let mut allowed = Self::default();
    for Found { script, element } in scripts_in(template)? {
      let element = element.map(|range| template[range].to_string());
      match (script, element) {
        (Script::Src(src), Some(element)) => {
          allowed.srcs.push(src);
          allowed.src_elements.push(element);
        }
        (Script::Inline(text), Some(element)) => {
          allowed.inline.push(text);
          allowed.inline_elements.push(element);
        }
        _ => {}
      }
    }
    Ok(allowed)
  }

  /// The template's element that stands for this page script, when the script is no exact entry but equivalent to one.
  fn stand_in(&self, script: &Script) -> Option<&str> {
    match script {
      Script::Src(src) => {
        let wanted = without_version(src)?;
        let index = self.srcs.iter().position(|ours| without_version(ours) == Some(wanted))?;
        self.src_elements.get(index).map(String::as_str)
      }
      Script::Inline(text) => {
        let wanted = Spelling::of(text)?;
        let index =
          self.inline.iter().position(|ours| Spelling::of(ours).as_ref() == Some(&wanted))?;
        self.inline_elements.get(index).map(String::as_str)
      }
      Script::Other(_) => None,
    }
  }
}

/// A package file's address around its version: `.../name@` and `/path`.
fn without_version(src: &str) -> Option<(&str, &str)> {
  let (name, rest) = src.split_once('@')?;
  let (version, path) = rest.split_once('/')?;
  let is_version =
    version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
  is_version.then_some((name, path))
}

/// What a page's scripts come to under an allowed set.
#[derive(Debug)]
pub struct PageScripts<'a> {
  /// The names of the page's own scripts, each name once, in page order.
  pub own: Vec<String>,
  /// The page to send: each equivalent script replaced by the template's element.
  pub html: Cow<'a, str>,
}

pub fn read_scripts<'a>(
  html: &'a str,
  allowed: &AllowedScripts,
) -> Result<PageScripts<'a>, ParseError> {
  let mut own: Vec<String> = Vec::new();
  let mut replaced: Vec<(Range<usize>, &str)> = Vec::new();
  for Found { script, element } in scripts_in(html)? {
    let exact = match &script {
      Script::Src(src) => allowed.srcs.contains(src),
      Script::Inline(text) => allowed.inline.contains(text),
      Script::Other(_) => false,
    };
    if exact {
      continue;
    }
    // An element that the page leaves open has no range to replace, so it stays the page's own.
    if let (Some(range), Some(ours)) = (element, allowed.stand_in(&script)) {
      replaced.push((range, ours));
      continue;
    }
    let name = match script {
      Script::Src(src) => format!("<script src=\"{src}\">"),
      Script::Inline(_) => "inline <script>".to_string(),
      Script::Other(name) => name,
    };
    if !own.contains(&name) {
      own.push(name);
    }
  }
  let mut page = Cow::Borrowed(html);
  // Back to front, so the earlier ranges stay right.
  for (range, ours) in replaced.into_iter().rev() {
    page.to_mut().replace_range(range, ours);
  }
  Ok(PageScripts { own, html: page })
}

/// The names of the scripts `html` carries that count as its own under `allowed`.
pub fn own_scripts(html: &str, allowed: &AllowedScripts) -> Result<Vec<String>, ParseError> {
  Ok(read_scripts(html, allowed)?.own)
}

/// A script of a document, with the byte range of its `<script>` element when the document closes it.
struct Found {
  script: Script,
  element: Option<Range<usize>>,
}

enum Script {
  Src(String),
  Inline(String),
  /// An event handler, a `javascript:` address or a framed document with script, by name.
  Other(String),
}

fn scripts_in(html: &str) -> Result<Vec<Found>, ParseError> {
  let mut scripts = Vec::new();
  // The start and text of the inline script that is open, and the start and place of an open script file.
  let mut inline: Option<(usize, String)> = None;
  let mut file: Option<(usize, usize)> = None;
  let other = |name: String| Found { script: Script::Other(name), element: None };
  parse_with(html, true, |event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let tag = event.tag();
      let attributes: Vec<(&str, &str)> =
        event.attributes().map(|(name, value)| (name, value.unwrap_or_default())).collect();
      for &(name, value) in &attributes {
        if name.len() > 2
          && name.starts_with("on")
          && name[2..].bytes().all(|b| b.is_ascii_alphabetic())
        {
          scripts.push(other(format!("{name} handler")));
        }
        if matches!(name, "href" | "src" | "action" | "formaction" | "xlink:href" | "data")
          && is_javascript_url(value)
        {
          scripts.push(other("javascript: link".to_string()));
        }
        if name == "srcdoc" && scripts_in(value).is_ok_and(|inner| !inner.is_empty()) {
          scripts.push(other("<iframe srcdoc> with script".to_string()));
        }
      }
      // A namespaced `h:script` in XML runs too.
      if tag.rsplit(':').next() == Some("script") && is_script_type(&attributes) {
        match attributes.iter().find(|(name, _)| matches!(*name, "src" | "href" | "xlink:href")) {
          Some((_, src)) => {
            // Only a plain HTML `<script>` can take the template's element in its place.
            if tag == "script" && event.kind == EventKind::StartTag {
              file = Some((event.byte_offset, scripts.len()));
            }
            scripts.push(Found { script: Script::Src((*src).to_string()), element: None });
          }
          None if event.kind == EventKind::StartTag => {
            inline = Some((event.byte_offset, String::new()))
          }
          None => {}
        }
      }
    }
    EventKind::Data => {
      if let Some((_, text)) = inline.as_mut() {
        text.push_str(event.data());
      }
    }
    EventKind::EndTag if event.tag().rsplit(':').next() == Some("script") => {
      let end = html[event.byte_offset..].find('>').map(|at| event.byte_offset + at + 1);
      if let Some((start, text)) = inline.take() {
        let element = end.filter(|_| event.tag() == "script").map(|end| start..end);
        scripts.push(Found { script: Script::Inline(lf(&text)), element });
      }
      if let Some((start, index)) = file.take() {
        scripts[index].element = end.map(|end| start..end);
      }
    }
    _ => {}
  })?;
  // A script that the document never closes.
  if let Some((_, text)) = inline {
    scripts.push(Found { script: Script::Inline(text), element: None });
  }
  Ok(scripts)
}

fn lf(text: &str) -> String {
  text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Whether a `<script>` with these attributes is script a browser runs, not a data block.
fn is_script_type(attributes: &[(&str, &str)]) -> bool {
  let Some((_, value)) = attributes.iter().find(|(name, _)| *name == "type") else {
    return true;
  };
  let value = value.trim().to_ascii_lowercase();
  value.is_empty()
    || value == "module"
    || value.ends_with("javascript")
    || value.ends_with("ecmascript")
}

/// Whether a browser reads this attribute value as a `javascript:` address: it drops leading spaces and controls, and
/// tabs and newlines anywhere.
fn is_javascript_url(value: &str) -> bool {
  value
    .chars()
    .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
    .skip_while(|c| *c <= ' ')
    .take("javascript:".len())
    .collect::<String>()
    .eq_ignore_ascii_case("javascript:")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn an_equivalent_set_up_is_sent_as_the_templates_and_anything_more_is_the_pages_own() {
    let ours = "<script defer src=\"https://cdn.example/npm/math@1.2.3/dist/m.js\"></script>\n\
                <script>\n  draw({a: 1, b: 2,});\n</script>";
    let allowed = AllowedScripts::of(ours).expect("the template parses");
    let page = "<p>x</p><script src=\"https://cdn.example/npm/math@1.0/dist/m.js\"></script>\n\
                <script>draw({'b': 2, a: 1})</script><p>y</p>";
    let read = read_scripts(page, &allowed).expect("parses");
    assert!(read.own.is_empty());
    assert_eq!(read.html, format!("<p>x</p>{ours}<p>y</p>"));
    for own in [
      "<script>draw({a: 1, b: 2}); steal()</script>",
      "<script src=\"https://cdn.example/npm/math@evil/dist/m.js\"></script>",
      "<script src=\"https://cdn.example/npm/math@1.0/dist/other.js\"></script>",
      "<script>draw({a: 1, b: 2})",
    ] {
      let read = read_scripts(own, &allowed).expect("parses");
      assert!(!read.own.is_empty(), "{own}");
      assert_eq!(read.html, own);
    }
  }

  #[test]
  fn a_page_holds_its_own_scripts_but_not_the_templates_ones_or_data_blocks() {
    let allowed = AllowedScripts::of(
      "<script src=\"https://cdn.example/math.js\"></script><script>\nrender();\n</script>",
    )
    .expect("the template parses");
    let plain = "<script src=\"https://cdn.example/math.js\"></script><script>\r\nrender();\r\n</script>\
                 <script type=\"application/json\">{}</script><p>on time</p><a href=\"/x\">x</a>";
    assert!(own_scripts(plain, &allowed).expect("parses").is_empty());
    let own = "<script>steal()</script><button onclick=\"a()\">b</button>\
               <a href=\" Java\tScript:alert(1)\">c</a><script src=//other.example/x.js></script>";
    assert_eq!(
      own_scripts(own, &allowed).expect("parses"),
      [
        "inline <script>",
        "onclick handler",
        "javascript: link",
        "<script src=\"//other.example/x.js\">"
      ]
    );
  }
}
