//! The DOM comparison of the minified-scripts check. A page's DOM keeps state that a load writes by its timing: a timed
//! notice that a load shows and then hides moves its class name to the end of the attribute, and showToast leaves an
//! empty style attribute on #messages when it restores the padding it set. This module rewrites the start tags of a
//! serialized DOM so a class attribute reads as its sorted set of names and that empty style attribute is left out.
//! Every other byte of the text stays as it is. The text is the browser's `outerHTML`, which escapes each `<` in text,
//! so every `<` that starts a letter opens a start tag.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::{Captures, Regex};

/// The id of the element whose empty style attribute the comparison leaves out. showToast restores this element's
/// padding with `style=""`; an empty style on any other element still differs.
const TOAST_SPACE_ID: &str = "messages";

/// One attribute of a start tag, with the whitespace before it. Its value is in double quotes, in single quotes or bare;
/// the serialized DOM uses double quotes, and the other two forms are read as well.
const ATTRIBUTE: &str = r#"\s+([^\s"'>/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?"#;

static START_TAG: LazyLock<Regex> = LazyLock::new(|| {
  Regex::new(&format!(r"<[A-Za-z][^\s/>]*(?:{ATTRIBUTE})*\s*/?>"))
    .expect("the start-tag pattern compiles")
});
static ATTRIBUTE_PATTERN: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(ATTRIBUTE).expect("the attribute pattern compiles"));

/// The DOM text as the check compares it: the class attribute of every start tag as its sorted set of names, and the
/// empty style attribute of #messages left out. No element is skipped.
pub fn comparable_dom(dom: &str) -> String {
  START_TAG
    .replace_all(dom, |tag: &Captures| {
      let tag = &tag[0];
      let on_messages =
        ATTRIBUTE_PATTERN.captures_iter(tag).any(|attribute| is_messages_id(&attribute));
      ATTRIBUTE_PATTERN
        .replace_all(tag, |attribute: &Captures| normalize_attribute(attribute, on_messages))
        .into_owned()
    })
    .into_owned()
}

/// Whether an attribute is the id of the #messages element.
fn is_messages_id(attribute: &Captures) -> bool {
  &attribute[1] == "id" && value(attribute) == TOAST_SPACE_ID
}

/// The value of an attribute without its quotes, or nothing when it has none.
fn value<'h>(attribute: &Captures<'h>) -> &'h str {
  attribute.get(2).or(attribute.get(3)).or(attribute.get(4)).map_or("", |value| value.as_str())
}

/// One attribute as the comparison keeps it: a class attribute as its sorted set of names, an empty class attribute as
/// nothing, an empty style attribute of #messages as nothing, and any other attribute as it is.
fn normalize_attribute(attribute: &Captures, on_messages: bool) -> String {
  let value = value(attribute);
  match &attribute[1] {
    "class" => {
      let names: BTreeSet<&str> = value.split_ascii_whitespace().collect();
      if names.is_empty() {
        String::new()
      } else {
        format!(" class=\"{}\"", names.into_iter().collect::<Vec<_>>().join(" "))
      }
    }
    "style" if on_messages && value.trim().is_empty() => String::new(),
    _ => attribute[0].to_owned(),
  }
}
