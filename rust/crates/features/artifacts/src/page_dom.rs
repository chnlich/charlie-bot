//! The page's element tree: the HTML that an artifact check walks, parsed once into `Element` nodes that name
//! their tag, classes, attributes, parent and children. The checks read it through `find` and `descendants`.

use std::collections::{HashMap, HashSet};

use anyhow::anyhow;
use charliebot_core::str_methods;
use charliebot_html::{EventKind, folds_at_open, parse_with};
use serde_json::Value;

#[derive(Clone, Debug)]
pub(crate) struct Element {
  pub(crate) tag: String,
  pub(crate) classes: HashSet<String>,
  /// Every attribute's raw value. A bare attribute is `None`.
  pub(crate) attrs: HashMap<String, Option<String>>,
  pub(crate) parent: Option<usize>,
  pub(crate) children: Vec<Child>,
  /// The byte offset just past the `>` that closes the element's start tag. The root holds 0.
  pub(crate) open_end: usize,
}

#[derive(Clone, Debug)]
pub(crate) enum Child {
  Element(usize),
  Text(String),
}

pub(crate) fn parse_dom(source: &str) -> anyhow::Result<Vec<Element>> {
  let mut nodes = vec![Element {
    tag: "#root".to_owned(),
    classes: HashSet::new(),
    attrs: HashMap::new(),
    parent: None,
    children: Vec::new(),
    open_end: 0,
  }];
  let mut stack = vec![0];
  parse_with(source, true, |mut event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let arguments = event.args.as_array().expect("a start-tag event has arguments");
      let tag = arguments[0].as_str().expect("a start-tag event has a tag").to_owned();
      let attributes = arguments[1]
        .as_array()
        .expect("a start-tag event has attributes")
        .iter()
        .map(|attribute| {
          let pair = attribute.as_array().expect("an attribute has a pair");
          let name = pair[0].as_str().expect("an attribute name is text").to_owned();
          let value = pair[1].as_str().map(str::to_owned);
          (name, value)
        })
        .collect::<HashMap<_, _>>();
      let class_value = attributes.get("class").and_then(Option::as_deref).unwrap_or("");
      let classes = str_methods::split_whitespace(class_value).into_iter().map(str::to_owned).collect();
      let open_end =
        event.byte_offset + event.starttag_text.as_ref().expect("a start-tag event has its raw text").len();
      let parent = *stack.last().expect("the root remains on the parser stack");
      let index = nodes.len();
      nodes.push(Element {
        tag: tag.clone(),
        classes,
        attrs: attributes,
        parent: Some(parent),
        children: Vec::new(),
        open_end,
      });
      nodes[parent].children.push(Child::Element(index));
      if event.kind == EventKind::StartTag && !crate::plan_diff::VOID_TAGS.contains(&tag.as_str()) {
        stack.push(index);
      }
    }
    EventKind::EndTag => {
      let tag = event.args[0].as_str().expect("an end-tag event has a tag");
      if let Some(position) = (1..stack.len()).rev().find(|&position| nodes[stack[position]].tag == tag) {
        stack.truncate(position);
      }
    }
    EventKind::Data => {
      let text = match std::mem::take(&mut event.args[0]) {
        Value::String(text) => text,
        other => unreachable!("a data event has text, got {other:?}"),
      };
      let parent = *stack.last().expect("the root remains on the parser stack");
      nodes[parent].children.push(Child::Text(text));
    }
    EventKind::EntityReference
    | EventKind::CharacterReference
    | EventKind::Comment
    | EventKind::Declaration
    | EventKind::ProcessingInstruction
    | EventKind::UnknownDeclaration => {}
  })
  .map_err(|error| anyhow!("{}: {}", error.exception, error.message))?;
  Ok(nodes)
}

pub(crate) fn descendants(nodes: &[Element], element: usize) -> Vec<usize> {
  fn walk(nodes: &[Element], element: usize, result: &mut Vec<usize>) {
    for child in &nodes[element].children {
      if let Child::Element(child) = child {
        result.push(*child);
        walk(nodes, *child, result);
      }
    }
  }
  let mut result = Vec::new();
  walk(nodes, element, &mut result);
  result
}

/// Whether a `details` that folds at open lies between `element` and its ancestor `up_to`, or among all of its
/// ancestors when `up_to` is `None`.
pub(crate) fn folded_ancestor(nodes: &[Element], element: usize, up_to: Option<usize>) -> bool {
  let mut ancestor = nodes[element].parent;
  while let Some(index) = ancestor {
    if Some(index) == up_to {
      return false;
    }
    let node = &nodes[index];
    if folds_at_open(&node.tag, node.attrs.keys().map(String::as_str)) {
      return true;
    }
    ancestor = node.parent;
  }
  false
}

pub(crate) fn find(nodes: &[Element], element: usize, tag: &str, classes: &[&str]) -> Vec<usize> {
  descendants(nodes, element)
    .into_iter()
    .filter(|&candidate| {
      nodes[candidate].tag == tag && classes.iter().all(|class| nodes[candidate].classes.contains(*class))
    })
    .collect()
}

pub(crate) fn element_text(nodes: &[Element], element: usize) -> String {
  fn append(nodes: &[Element], element: usize, output: &mut String) {
    for child in &nodes[element].children {
      match child {
        Child::Element(child) => append(nodes, *child, output),
        Child::Text(text) => output.push_str(text),
      }
    }
  }
  let mut text = String::new();
  append(nodes, element, &mut text);
  text
}
