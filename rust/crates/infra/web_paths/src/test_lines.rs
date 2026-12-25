//! The test-gated lines of a Rust file: the line ranges that `rust_scan` leaves out as test code. A build without tests
//! compiles none of their lines, so a change inside these ranges alters no production build.
//!
//! The gates are those of the backend check's `rust_scan`: an item, an impl or trait item, a `let` statement or a statement macro whose attributes
//! mark it test code (`is_test_gated`). A gated node's range runs from its first token, its outer attributes included,
//! to its last token. A node inside a gated node adds no range of its own. A macro body is not parsed as items, so a
//! test item written inside one adds no range: its lines count as production code.

use std::ops::RangeInclusive;

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use syn::visit::{self, Visit};
use syn::{Attribute, ImplItem, Item, Local, Meta, StmtMacro, TraitItem};

/// The test-gated line ranges of `source`, in source order. A source that does not parse is an error: its test code
/// cannot be read.
pub fn test_gated_lines(source: &str) -> syn::Result<Vec<RangeInclusive<usize>>> {
  let file = syn::parse_file(source)?;
  let mut collector = Collector { lines: Vec::new() };
  collector.visit_file(&file);
  Ok(collector.lines)
}

struct Collector {
  lines: Vec<RangeInclusive<usize>>,
}

impl Collector {
  fn gated(&mut self, node: &impl ToTokens) {
    self.lines.push(token_lines(node.to_token_stream()));
  }
}

impl<'ast> Visit<'ast> for Collector {
  fn visit_item(&mut self, item: &'ast Item) {
    if is_test_gated(item_attrs(item)) {
      self.gated(item);
    } else {
      visit::visit_item(self, item);
    }
  }

  fn visit_impl_item(&mut self, item: &'ast ImplItem) {
    if is_test_gated(impl_item_attrs(item)) {
      self.gated(item);
    } else {
      visit::visit_impl_item(self, item);
    }
  }

  fn visit_trait_item(&mut self, item: &'ast TraitItem) {
    if is_test_gated(trait_item_attrs(item)) {
      self.gated(item);
    } else {
      visit::visit_trait_item(self, item);
    }
  }

  fn visit_local(&mut self, local: &'ast Local) {
    if is_test_gated(&local.attrs) {
      self.gated(local);
    } else {
      visit::visit_local(self, local);
    }
  }

  fn visit_stmt_macro(&mut self, stmt: &'ast StmtMacro) {
    if is_test_gated(&stmt.attrs) {
      self.gated(stmt);
    } else {
      visit::visit_stmt_macro(self, stmt);
    }
  }
}

/// The lines from the first token of `tokens` to its last one. A group starts on its opening delimiter's line and ends
/// on its closing delimiter's line.
fn token_lines(tokens: TokenStream) -> RangeInclusive<usize> {
  let trees: Vec<TokenTree> = tokens.into_iter().collect();
  let first = trees.first().expect("a syntax node holds at least one token");
  let last = trees.last().expect("a syntax node holds at least one token");
  start_line(first)..=end_line(last)
}

fn start_line(tree: &TokenTree) -> usize {
  match tree {
    TokenTree::Group(group) => group.span_open().start().line,
    other => other.span().start().line,
  }
}

fn end_line(tree: &TokenTree) -> usize {
  match tree {
    TokenTree::Group(group) => group.span_close().end().line,
    other => other.span().end().line,
  }
}

/// Whether attributes mark an item as test code: `#[test]`, or `#[cfg(test)]` exactly. A `cfg(not(test))` is production.
pub fn is_test_gated(attrs: &[Attribute]) -> bool {
  attrs.iter().any(|attr| match &attr.meta {
    Meta::Path(path) => path.is_ident("test"),
    Meta::List(list) => list.path.is_ident("cfg") && list.tokens.to_string() == "test",
    Meta::NameValue(_) => false,
  })
}

pub fn item_attrs(item: &Item) -> &[Attribute] {
  match item {
    Item::Const(item) => &item.attrs,
    Item::Enum(item) => &item.attrs,
    Item::ExternCrate(item) => &item.attrs,
    Item::Fn(item) => &item.attrs,
    Item::ForeignMod(item) => &item.attrs,
    Item::Impl(item) => &item.attrs,
    Item::Macro(item) => &item.attrs,
    Item::Mod(item) => &item.attrs,
    Item::Static(item) => &item.attrs,
    Item::Struct(item) => &item.attrs,
    Item::Trait(item) => &item.attrs,
    Item::TraitAlias(item) => &item.attrs,
    Item::Type(item) => &item.attrs,
    Item::Union(item) => &item.attrs,
    Item::Use(item) => &item.attrs,
    // A verbatim item keeps no attributes apart from its tokens, and syn adds variants over time.
    _ => &[],
  }
}

pub fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
  match item {
    ImplItem::Const(item) => &item.attrs,
    ImplItem::Fn(item) => &item.attrs,
    ImplItem::Macro(item) => &item.attrs,
    ImplItem::Type(item) => &item.attrs,
    _ => &[],
  }
}

pub fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
  match item {
    TraitItem::Const(item) => &item.attrs,
    TraitItem::Fn(item) => &item.attrs,
    TraitItem::Macro(item) => &item.attrs,
    TraitItem::Type(item) => &item.attrs,
    _ => &[],
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_test_module_spans_from_its_attribute_to_its_closing_brace() {
    let source = "pub fn served() -> u8 {\n  1\n}\n#[cfg(test)]\nmod tests {\n  #[test]\n  fn checks() {}\n}\n";

    assert_eq!(test_gated_lines(source).unwrap(), vec![4..=8]);
  }

  #[test]
  fn a_test_fn_a_gated_impl_item_and_a_gated_let_each_have_their_own_range() {
    let source = "\
#[test]
fn checks() {}
struct Served;
impl Served {
  #[cfg(test)]
  fn helper(&self) {}
}
fn served() {
  #[cfg(test)]
  let probe = 1;
}
";

    assert_eq!(test_gated_lines(source).unwrap(), vec![1..=2, 5..=6, 9..=10]);
  }

  #[test]
  fn a_test_module_inside_a_production_module_is_found() {
    let source = "mod outer {\n  #[cfg(test)]\n  mod tests {\n    fn checks() {}\n  }\n}\n";

    assert_eq!(test_gated_lines(source).unwrap(), vec![2..=5]);
  }

  #[test]
  fn production_gates_and_a_test_item_inside_a_macro_body_add_no_range() {
    let source = "#[cfg(not(test))]\nfn built() {}\n#[cfg(feature = \"x\")]\nfn featured() {}\n\
                  macro_rules! m {\n  () => {\n    #[cfg(test)]\n    mod t {}\n  };\n}\n";

    assert!(test_gated_lines(source).unwrap().is_empty());
  }

  #[test]
  fn a_source_that_does_not_parse_is_an_error() {
    assert!(test_gated_lines("#[cfg(test)]\nmod tests {\n").is_err());
  }
}
