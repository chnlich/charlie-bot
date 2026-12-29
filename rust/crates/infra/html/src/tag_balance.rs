//! The tag structure of a page's source: the first end tag that matches no open element, or the first element whose
//! required end tag is missing. `parse_dom` accepts both without a word, so a page with one stray `</div>` still
//! builds a tree while a browser moves every later block out of its container.

use crate::{EventKind, VOID_TAGS, parse_with};

/// The elements whose end tag HTML lets a page leave out.
const OPTIONAL_END_TAGS: &[&str] = &[
  "body", "caption", "colgroup", "dd", "dt", "head", "html", "li", "optgroup", "option", "p", "rp",
  "rt", "tbody", "td", "tfoot", "th", "thead", "tr",
];

struct Open {
  tag: String,
  class: Option<String>,
  byte_offset: usize,
}

/// The first tag fault of `source`, naming the tags and their lines, or `None` when every tag pairs up. The content
/// of a `template` is not read.
pub fn tag_fault(source: &str) -> anyhow::Result<Option<String>> {
  let line = |offset: usize| source[..offset].matches('\n').count() + 1;
  let name = |open: &Open| match &open.class {
    Some(class) => format!("<{} class=\"{class}\"> (line {})", open.tag, line(open.byte_offset)),
    None => format!("<{}> (line {})", open.tag, line(open.byte_offset)),
  };
  let required = |open: &&Open| !OPTIONAL_END_TAGS.contains(&open.tag.as_str());
  let mut stack: Vec<Open> = Vec::new();
  let mut template_depth = 0usize;
  let mut fault = None;
  parse_with(source, true, |event| {
    if fault.is_some() || !matches!(event.kind, EventKind::StartTag | EventKind::StartEndTag | EventKind::EndTag) {
      return;
    }
    let tag = event.tag();
    if template_depth > 0 {
      match event.kind {
        EventKind::StartTag if tag == "template" => template_depth += 1,
        EventKind::EndTag if tag == "template" => template_depth -= 1,
        _ => {}
      }
      if template_depth == 0 {
        stack.pop();
      }
      return;
    }
    if event.kind != EventKind::EndTag {
      // HTML ignores the slash of `<div/>`; only an SVG or MathML element closes itself.
      let self_closed =
        event.kind == EventKind::StartEndTag && (tag == "svg" || tag == "math" || in_foreign_content(&stack));
      if !self_closed && !VOID_TAGS.contains(&tag) {
        template_depth += usize::from(tag == "template");
        let class = event.attributes().find(|(key, _)| *key == "class").and_then(|(_, value)| value.map(str::to_owned));
        stack.push(Open { tag: tag.to_owned(), class, byte_offset: event.byte_offset });
      }
      return;
    }
    let at = line(event.byte_offset);
    let Some(position) = stack.iter().rposition(|open| open.tag == tag) else {
      let open = stack.last().map_or_else(|| "no element is open".to_owned(), |open| {
        format!("the open element is {}", name(open))
      });
      fault = Some(format!("end tag </{tag}> at line {at} matches no open element; {open}"));
      return;
    };
    if let Some(unclosed) = stack[position + 1..].iter().rev().find(required) {
      fault = Some(format!(
        "end tag </{tag}> at line {at} closes {} while {} inside it is still open: that </{tag}> is extra, or </{}> \
         is missing before it",
        name(&stack[position]),
        name(unclosed),
        unclosed.tag
      ));
      return;
    }
    stack.truncate(position);
  })
  .map_err(|error| anyhow::anyhow!("{}: {}", error.exception, error.message))?;
  Ok(fault.or_else(|| {
    stack
      .iter()
      .rev()
      .find(required)
      .map(|open| format!("{} is never closed: </{}> is missing", name(open), open.tag))
  }))
}

/// Whether the open elements put the next one in SVG or MathML, where a self-closing tag closes its element.
fn in_foreign_content(stack: &[Open]) -> bool {
  stack
    .iter()
    .rev()
    .find_map(|open| match open.tag.as_str() {
      "svg" | "math" => Some(true),
      "foreignobject" => Some(false),
      _ => None,
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fault(source: &str) -> Option<String> {
    tag_fault(source).expect("the page tokenizes")
  }

  #[test]
  fn an_extra_end_div_names_its_line_and_the_elements_it_cuts() {
    let page = "<div class=\"wrap\">\n<main>\n<section><div class=\"triad\">\n<div>a</div></div>\n</div></section>\n\
                </main>\n</div>";
    let message = fault(page).expect("the extra </div> fails");
    assert!(message.contains("</div> at line 5"), "{message}");
    assert!(message.contains("<div class=\"wrap\"> (line 1)"), "{message}");
    assert!(message.contains("<section> (line 3)"), "{message}");
  }

  #[test]
  fn a_missing_end_div_a_crossed_section_and_a_stray_end_tag_fail_with_their_lines() {
    let missing = fault("<main>\n<div>\n<p>a</p>\n</main>").expect("a missing </div> fails");
    assert!(missing.contains("line 4") && missing.contains("<div> (line 2)"), "{missing}");
    let crossed =
      fault("<section>\n<div>\n</section>\n</div>").expect("</section> inside a div fails");
    assert!(
      crossed.contains("</section> at line 3") && crossed.contains("<div> (line 2)"),
      "{crossed}"
    );
    let stray = fault("<main>\n</div>\n</main>").expect("a stray end tag fails");
    assert!(stray.contains("</div> at line 2") && stray.contains("<main> (line 1)"), "{stray}");
    let unclosed = fault("<div>\n<span>a</span>").expect("an unclosed div fails");
    assert!(unclosed.contains("<div> (line 1) is never closed"), "{unclosed}");
    assert!(fault("<div />").is_some(), "HTML ignores the slash of a self-closed div");
  }

  #[test]
  fn end_tags_that_html_lets_a_page_leave_out_pass() {
    assert_eq!(fault("<html><head><body><ul><li>a<li>b</ul><p>c<dl><dt>d<dd>e</dl>"), None);
    assert_eq!(
      fault("<table><thead><tr><th>a<tbody><tr><td>b<td>c</table><select><option>d</select>"),
      None
    );
  }

  #[test]
  fn void_elements_pass() {
    assert_eq!(fault("<meta charset=\"utf-8\"><p>a<br><br/><img src=\"x\"><hr><input></p>"), None);
  }

  #[test]
  fn self_closed_svg_and_mathml_elements_pass() {
    assert_eq!(fault("<svg><rect x=\"1\"/><g><path/></g></svg><svg/><math><mspace/></math>"), None);
  }

  #[test]
  fn tags_inside_text_that_no_browser_reads_as_tags_pass() {
    let page = concat!(
      "<div title=\"</div>\"><script>let a = '</div><section>';</script><style>/* </div> */</style>",
      "<template><div></section></template><!-- </div> --><svg><![CDATA[</div>]]></svg>",
      "<textarea></div></textarea></div>",
    );
    assert_eq!(fault(page), None);
  }
}
