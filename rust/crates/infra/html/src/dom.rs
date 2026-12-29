//! The page's element tree: the HTML that an artifact check walks, parsed once into `Element` nodes that name
//! their tag, classes, attributes, parent and children. The checks read it through `find` and `descendants`.

use std::collections::{HashMap, HashSet};

use anyhow::anyhow;
use charliebot_core::str_methods;

use crate::{EventKind, VOID_TAGS, folds_at_open, parse_with};

#[derive(Clone, Debug)]
pub struct Element {
  pub tag: String,
  pub classes: HashSet<String>,
  /// Every attribute's raw value. A bare attribute is `None`.
  pub attrs: HashMap<String, Option<String>>,
  pub parent: Option<usize>,
  pub children: Vec<Child>,
  /// The byte offset just past the `>` that closes the element's start tag. The root holds 0.
  pub open_end: usize,
}

#[derive(Clone, Debug)]
pub enum Child {
  Element(usize),
  Text(String),
}

pub fn parse_dom(source: &str) -> anyhow::Result<Vec<Element>> {
  let mut nodes = vec![Element {
    tag: "#root".to_owned(),
    classes: HashSet::new(),
    attrs: HashMap::new(),
    parent: None,
    children: Vec::new(),
    open_end: 0,
  }];
  let mut stack = vec![0];
  parse_with(source, true, |event| match event.kind {
    EventKind::StartTag | EventKind::StartEndTag => {
      let tag = event.tag().to_owned();
      let attributes = event
        .attributes()
        .map(|(name, value)| (name.to_owned(), value.map(str::to_owned)))
        .collect::<HashMap<_, _>>();
      let class_value = attributes.get("class").and_then(Option::as_deref).unwrap_or("");
      let classes =
        str_methods::split_whitespace(class_value).into_iter().map(str::to_owned).collect();
      let open_end = event.byte_offset
        + event.starttag_text.as_ref().expect("a start-tag event has its raw text").len();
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
      if event.kind == EventKind::StartTag && !VOID_TAGS.contains(&tag.as_str()) {
        stack.push(index);
      }
    }
    EventKind::EndTag => {
      let tag = event.tag();
      if let Some(position) =
        (1..stack.len()).rev().find(|&position| nodes[stack[position]].tag == tag)
      {
        stack.truncate(position);
      }
    }
    EventKind::Data => {
      let text = event.into_data();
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

pub fn descendants(nodes: &[Element], element: usize) -> Vec<usize> {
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

/// Whether an element that `matches` accepts lies between `element` and its ancestor `up_to`, or among all of its
/// ancestors when `up_to` is `None`.
pub fn has_ancestor(
  nodes: &[Element],
  element: usize,
  up_to: Option<usize>,
  matches: impl Fn(&Element) -> bool,
) -> bool {
  let mut ancestor = nodes[element].parent;
  while let Some(index) = ancestor {
    if Some(index) == up_to {
      return false;
    }
    if matches(&nodes[index]) {
      return true;
    }
    ancestor = nodes[index].parent;
  }
  false
}

/// Whether a `details` that folds at open is such an ancestor of `element`.
pub fn folded_ancestor(nodes: &[Element], element: usize, up_to: Option<usize>) -> bool {
  has_ancestor(nodes, element, up_to, |node| {
    folds_at_open(&node.tag, node.attrs.keys().map(String::as_str))
  })
}

pub fn find(nodes: &[Element], element: usize, tag: &str, classes: &[&str]) -> Vec<usize> {
  descendants(nodes, element)
    .into_iter()
    .filter(|&candidate| {
      nodes[candidate].tag == tag
        && classes.iter().all(|class| nodes[candidate].classes.contains(*class))
    })
    .collect()
}

pub fn element_text(nodes: &[Element], element: usize) -> String {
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
