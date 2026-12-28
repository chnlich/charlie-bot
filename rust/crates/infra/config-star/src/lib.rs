//! `config.star`: the host configuration written in Starlark. [`evaluate`] runs the file and checks its value against
//! `proto/config.proto`.
//!
//! The evaluation reaches no file, environment variable, clock or `load()`: the globals are the Starlark standard
//! ones, and `load` does not parse. Loops, calls, recursion and the growth of values are bounded by [`MAX_TICKS`],
//! [`MAX_HEAP_BYTES`] and the evaluator's own call stack limit, and a panic of the evaluator is an error. The limits are
//! checked between instructions, so one built-in operation on a huge argument, such as `"a" * 2000000000`, allocates
//! before any check sees it.

mod schema;

use std::sync::LazyLock;

pub use prost_reflect::{FieldDescriptor, Kind, MessageDescriptor};
pub use schema::Schema;
use serde_json::Value;
use starlark::environment::{Globals, Module};
use starlark::eval::Evaluator;
use starlark::syntax::{AstModule, Dialect};
use starlark::values::Value as StarValue;
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::tuple::TupleRef;

/// The most function calls and loop iterations of one evaluation.
pub const MAX_TICKS: u64 = 1_000_000;
/// The most bytes of Starlark values of one evaluation. The evaluator checks it between instructions.
pub const MAX_HEAP_BYTES: usize = 256 * 1024 * 1024;

/// The message that `config.star`'s value must match.
pub const CONFIG_MESSAGE: &str = "charliebot.Config";

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
  Schema::decode(include_bytes!(concat!(env!("OUT_DIR"), "/config.bin")))
    .expect("the embedded config.proto uses only rules that the schema applies")
});

/// The schema of `proto/config.proto`.
pub fn schema() -> &'static Schema {
  &SCHEMA
}

/// The value of the Starlark `text`, checked against `config.proto`. `file` names the text in messages, so every
/// error states the file, then the source line or the field path.
pub fn evaluate(file: &str, text: String) -> Result<Value, String> {
  // The evaluator panics on some values, such as a string over 4 GiB; a panic would poison the reload of the caller.
  let value = std::panic::catch_unwind(|| run(file, text, MAX_TICKS, MAX_HEAP_BYTES))
    .map_err(|_| format!("{file}: the Starlark evaluator failed on this file"))??;
  schema()
    .check(CONFIG_MESSAGE, &value)
    .map_err(|error| format!("{file}: {}", name_entry(error, &value)))?;
  Ok(value)
}

/// A fault inside one `backends.options` entry, with the entry's id when it writes one.
fn name_entry(error: String, value: &Value) -> String {
  let id = error.strip_prefix("backends.options[").and_then(|rest| rest.split_once(']')).and_then(
    |(index, _)| value["backends"]["options"][index.parse::<usize>().ok()?]["id"].as_str(),
  );
  match id {
    Some(id) => format!("{error} (entry id '{id}')"),
    None => error,
  }
}

/// The last expression of the Starlark `text`, as a plain value.
fn run(file: &str, text: String, max_ticks: u64, max_heap_bytes: usize) -> Result<Value, String> {
  // A Starlark error's own text carries the source line.
  let starlark_error = |error: starlark::Error| format!("{file}: {error}");
  let dialect = Dialect { enable_load: false, ..Dialect::Standard };
  let ast = AstModule::parse(file, text, &dialect).map_err(starlark_error)?;
  let globals = Globals::standard();
  Module::with_temp_heap(|module| {
    let mut eval = Evaluator::new(&module);
    eval.set_max_tick_count(max_ticks).map_err(|error| format!("{file}: {error}"))?;
    eval.set_max_heap_size(max_heap_bytes).map_err(|error| format!("{file}: {error}"))?;
    let value = eval.eval_module(ast, &globals).map_err(starlark_error)?;
    let mut remaining = max_heap_bytes;
    check_expansion(value, 64, &mut remaining).map_err(|reason| format!("{file}: {reason}"))?;
    value.to_json_value().map_err(|error| format!("{file}: {error}"))
  })
}

// JSON copies every reference to a shared list or dictionary. Charge each copy before serialization,
// including string contents, and bound recursion even for a list that contains itself.
fn check_expansion(
  value: StarValue<'_>,
  depth: usize,
  remaining: &mut usize,
) -> Result<(), &'static str> {
  if depth == 0 {
    return Err("configuration exceeds 64 levels of nesting or contains a cycle");
  }
  let bytes = size_of::<Value>() + value.unpack_str().map_or(0, str::len);
  *remaining =
    remaining.checked_sub(bytes).ok_or("expanded configuration exceeds the size limit")?;
  if let Some(dict) = DictRef::from_value(value) {
    for (key, item) in dict.iter() {
      check_expansion(key, depth - 1, remaining)?;
      check_expansion(item, depth - 1, remaining)?;
    }
  } else if let Some(items) = ListRef::from_value(value)
    .map(ListRef::content)
    .or_else(|| TupleRef::from_value(value).map(TupleRef::content))
  {
    for &item in items {
      check_expansion(item, depth - 1, remaining)?;
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn shared_values_count_each_time_the_result_copies_them() {
    let text =
      "def grow():\n  x = ['a' * 1024]\n  for i in range(12):\n    x = [x, x]\n  return x\ngrow()";
    let error = run("config.star", text.to_owned(), 10_000, 1024 * 1024).unwrap_err();
    assert!(error.contains("expanded configuration"), "{error}");
  }

  // Small limits: reaching the production ones takes longer than a unit test may.
  #[test]
  fn a_runaway_evaluation_ends_with_an_error() {
    for text in [
      "x = [i for i in range(1000000000)]\n{}",
      "def f(n):\n  return f(n + 1)\nf(0)",
      "def grow():\n  x = []\n  for i in range(100000):\n    x.append(\"a\" * 10000)\n  return x\n{\"timezone\": grow()}",
      "x = []\nx.append(x)\n{\"timezone\": x}",
    ] {
      let error = run("config.star", text.to_string(), 10_000, 1024 * 1024).expect_err(text);
      assert!(error.starts_with("config.star:"), "{error}");
    }
  }
}
