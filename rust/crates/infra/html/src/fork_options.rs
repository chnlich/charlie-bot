//! The fork option grammar of the waiting genre: the option lines of a fork that shows at open, and the name each line
//! opens with, in 「」. The artifact checks read a fork's options through these functions, and the opening check reads
//! the labels that the same lines define.

use charliebot_core::str_methods;

use crate::dom::{Child, Element, find, folded_ancestor, parse_dom};

/// The class of the block that draws an example on a page, such as what an option changes.
pub const DEMO_CLASS: &str = "demo";
/// The class of the line that says why an option carries no demo.
pub const NO_DEMO_CLASS: &str = "no-demo";

/// Whether an element carrying `class` lies between `element` and its ancestor `up_to`, or among all of its ancestors
/// when `up_to` is `None`.
fn ancestor_with_class(
  nodes: &[Element],
  element: usize,
  up_to: Option<usize>,
  class: &str,
) -> bool {
  let mut ancestor = nodes[element].parent;
  while let Some(index) = ancestor {
    if Some(index) == up_to {
      return false;
    }
    if nodes[index].classes.contains(class) {
      return true;
    }
    ancestor = nodes[index].parent;
  }
  false
}

/// The `li` lines of one fork that no folded `details` holds and no `div.demo` holds. These are the options the page
/// shows at open, with the lists and menus a demo draws left out of the option count.
pub fn visible_option_lines(nodes: &[Element], fork: usize) -> Vec<usize> {
  find(nodes, fork, "li", &[])
    .into_iter()
    .filter(|&line| {
      !folded_ancestor(nodes, line, Some(fork))
        && !ancestor_with_class(nodes, line, Some(fork), DEMO_CLASS)
    })
    .collect()
}

/// The name an option line opens with, in 「」, when a non-empty line follows the closing bracket.
pub fn option_name(line: &str) -> Option<&str> {
  let rest = line.trim_start().strip_prefix('「')?;
  let (name, after) = rest.split_once('」')?;
  let name = name.trim();
  (!name.is_empty() && !after.trim().is_empty()).then_some(name)
}

/// The text of an option line without its `div.demo` and `p.no-demo`, which draw or explain the option and name none.
pub fn option_line_text(nodes: &[Element], line: usize) -> String {
  fn append(nodes: &[Element], element: usize, output: &mut String) {
    for child in &nodes[element].children {
      match child {
        Child::Element(child)
          if nodes[*child].classes.contains(DEMO_CLASS)
            || nodes[*child].classes.contains(NO_DEMO_CLASS) => {}
        Child::Element(child) => append(nodes, *child, output),
        Child::Text(text) => output.push_str(text),
      }
    }
  }
  let mut text = String::new();
  append(nodes, line, &mut text);
  text
}

/// The option names that the forks of `html` define, in page order: each fork outside every closed fold, read through
/// its visible option lines. A quote that repeats an option, as a recommendation or an undo reply does, refers to one
/// of these names.
pub fn option_labels(html: &str) -> anyhow::Result<Vec<String>> {
  let nodes = parse_dom(html)?;
  let mut labels = Vec::new();
  for fork in find(&nodes, 0, "div", &["fork"]) {
    if folded_ancestor(&nodes, fork, None) {
      continue;
    }
    for line in visible_option_lines(&nodes, fork) {
      let text = str_methods::collapse_whitespace(&option_line_text(&nodes, line));
      if let Some(name) = option_name(&text) {
        labels.push(name.to_owned());
      }
    }
  }
  Ok(labels)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_labels_are_the_names_of_the_option_lines_that_show_at_open() {
    let html = r#"<div class="fork"><ul>
<li>「管理会话保持不限上限」（这 12 个会话继续不限）：保持</li>
<li>「管理会话也用 200K」<div class="demo">示意</div>：改回普通</li>
<div class="demo"><li>「演示里的」：演示</li></div>
<details><li>「折叠里的」：不算</li></details>
</ul></div>
<details><div class="fork"><ul><li>「关着的分叉」：不算</li></ul></div></details>"#;
    assert_eq!(option_labels(html).unwrap(), ["管理会话保持不限上限", "管理会话也用 200K"]);
  }
}
