//! Which script an HTML page the file server answers may run: the policies it sends, and the detection of the scripts a
//! document carries.
//!
//! The detection picks the view or the line a file gets. It never decides whether a file is safe: every policy here and
//! in the artifact view keeps a page's script off the CharlieBot origin, so a wrong guess costs a function only.

use serde_json::Value;

use crate::{EventKind, ParseError, parse_with};

/// The policy of a document whose scripts run with no origin, so with no key and no login.
pub const ISOLATED_POLICY: &str = "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox allow-forms allow-downloads allow-modals";

/// The policy of a document with no script of its own. It keeps the origin, so local images and styles load, and its
/// forms cannot post: a form on it would carry the operator's cookie.
pub const NO_SCRIPT_POLICY: &str = "script-src 'none'; form-action 'none'";

/// The scripts a page may hold without counting as its own: files by exact address, inline scripts by exact text.
#[derive(Debug, Default)]
pub struct AllowedScripts {
  pub srcs: Vec<String>,
  pub inline: Vec<String>,
}

impl AllowedScripts {
  /// The script files and inline scripts of a template.
  pub fn of(template: &str) -> Result<Self, ParseError> {
    let mut allowed = Self::default();
    for script in scripts_in(template)? {
      match script {
        Script::Src(src) => allowed.srcs.push(src),
        Script::Inline(text) => allowed.inline.push(text),
        Script::Other(_) => {}
      }
    }
    Ok(allowed)
  }
}

/// The names of the scripts `html` carries besides the `allowed` ones, each name once, in page order.
pub fn own_scripts(html: &str, allowed: &AllowedScripts) -> Result<Vec<String>, ParseError> {
  let mut names: Vec<String> = Vec::new();
  for script in scripts_in(html)? {
    let name = match script {
      Script::Src(src) if allowed.srcs.contains(&src) => continue,
      Script::Inline(text) if allowed.inline.contains(&text) => continue,
      Script::Src(src) => format!("<script src=\"{src}\">"),
      Script::Inline(_) => "inline <script>".to_string(),
      Script::Other(name) => name,
    };
    if !names.contains(&name) {
      names.push(name);
    }
  }
  Ok(names)
}

enum Script {
  Src(String),
  Inline(String),
  /// An event handler, a `javascript:` address or a framed document with script, by name.
  Other(String),
}

fn scripts_in(html: &str) -> Result<Vec<Script>, ParseError> {
  let mut scripts = Vec::new();
  // The text of the inline script that is open.
  let mut inline: Option<String> = None;
  parse_with(html, true, |event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let tag = event.args[0].as_str().unwrap_or_default().to_string();
      let attributes: Vec<(&str, &str)> = event.args[1]
        .as_array()
        .map(|list| {
          list
            .iter()
            .map(|pair| {
              (pair[0].as_str().unwrap_or_default(), pair[1].as_str().unwrap_or_default())
            })
            .collect()
        })
        .unwrap_or_default();
      for &(name, value) in &attributes {
        if name.len() > 2
          && name.starts_with("on")
          && name[2..].bytes().all(|b| b.is_ascii_alphabetic())
        {
          scripts.push(Script::Other(format!("{name} handler")));
        }
        if matches!(name, "href" | "src" | "action" | "formaction" | "xlink:href" | "data")
          && is_javascript_url(value)
        {
          scripts.push(Script::Other("javascript: link".to_string()));
        }
        if name == "srcdoc" && scripts_in(value).is_ok_and(|inner| !inner.is_empty()) {
          scripts.push(Script::Other("<iframe srcdoc> with script".to_string()));
        }
      }
      // A namespaced `h:script` in XML runs too.
      if tag.rsplit(':').next() == Some("script") && is_script_type(&attributes) {
        match attributes.iter().find(|(name, _)| matches!(*name, "src" | "href" | "xlink:href")) {
          Some((_, src)) => scripts.push(Script::Src((*src).to_string())),
          None if event.kind == EventKind::StartTag => inline = Some(String::new()),
          None => {}
        }
      }
    }
    EventKind::Data => {
      if let (Some(text), Value::String(data)) = (inline.as_mut(), &event.args[0]) {
        text.push_str(data);
      }
    }
    EventKind::EndTag => {
      if event.args[0].as_str().and_then(|tag| tag.rsplit(':').next()) == Some("script")
        && let Some(text) = inline.take()
      {
        scripts.push(Script::Inline(text.replace("\r\n", "\n").replace('\r', "\n")));
      }
    }
    _ => {}
  })?;
  // A script that the document never closes.
  if let Some(text) = inline {
    scripts.push(Script::Inline(text));
  }
  Ok(scripts)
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
