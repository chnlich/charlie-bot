//! Checks a plain value against a protobuf message: unknown fields, types, and the `buf.validate` rules of each field.
//! A null value is not checked: the Rust type that parses the value afterwards says whether None is allowed.

use prost_reflect::{
  DescriptorPool, DynamicMessage, ExtensionDescriptor, FieldDescriptor, Kind, MessageDescriptor,
  Value as Proto,
};
use serde_json::Value;

/// The rules [`Schema::check`] applies, as the path of set fields under `buf.validate.FieldRules`.
const APPLIED_RULES: &[&str] = &[
  "required",
  "string.in",
  "int64.lt",
  "int64.lte",
  "int64.gt",
  "int64.gte",
  "uint64.lt",
  "uint64.lte",
  "uint64.gt",
  "uint64.gte",
  "double.lt",
  "double.lte",
  "double.gt",
  "double.gte",
  "repeated.min_items",
  "repeated.unique",
  "repeated.items.string.in",
];

pub struct Schema {
  pool: DescriptorPool,
  rules: ExtensionDescriptor,
}

impl Schema {
  /// The schema of an encoded descriptor set, refused when a field carries a rule that [`Schema::check`] does not
  /// apply, so that no rule is silently ignored.
  pub fn decode(descriptor_set: &[u8]) -> Result<Schema, String> {
    let pool = DescriptorPool::decode(descriptor_set).map_err(|error| error.to_string())?;
    let rules = pool
      .get_extension_by_name("buf.validate.field")
      .ok_or("the schema does not import buf.validate")?;
    let schema = Schema { pool, rules };
    for message in schema.pool.all_messages().filter(|m| m.package_name() == "charliebot") {
      for field in message.fields() {
        let mut found = Vec::new();
        if let Some(rules) = schema.rules_of(&field) {
          rule_paths(&rules, "", &mut found);
        }
        if let Some(rule) = found.iter().find(|rule| !APPLIED_RULES.contains(&rule.as_str())) {
          return Err(format!("{}: rule {rule} is not supported", field.full_name()));
        }
      }
    }
    Ok(schema)
  }

  /// The message named `name`, such as `charliebot.Config`.
  pub fn message(&self, name: &str) -> Option<MessageDescriptor> {
    self.pool.get_message_by_name(name)
  }

  /// Check `value` as the message `name`. The error names the field path and the reason.
  ///
  /// Panics when the schema has no message `name`.
  pub fn check(&self, name: &str, value: &Value) -> Result<(), String> {
    let message = self.message(name).unwrap_or_else(|| panic!("the schema has no {name}"));
    self.check_message(&message, value, "")
  }

  fn check_message(&self, desc: &MessageDescriptor, value: &Value, at: &str) -> Result<(), String> {
    let Value::Object(map) = value else {
      return Err(wrong(at, "a mapping", value));
    };
    if desc.full_name() == "google.protobuf.Struct" {
      return Ok(());
    }
    for (key, item) in map {
      let here = join(at, key);
      let Some(field) = desc.get_field_by_name(key) else {
        let names: Vec<String> = desc.fields().map(|field| field.name().to_string()).collect();
        let owner = if at.is_empty() { "the config" } else { at };
        return Err(format!("{here}: unknown field; {owner} takes: {}", names.join(", ")));
      };
      self.check_field(&field, item, &here)?;
    }
    for field in desc.fields() {
      let required = self.rules_of(&field).and_then(|rules| set(&rules, "required"));
      if required == Some(Proto::Bool(true)) && map.get(field.name()).is_none_or(Value::is_null) {
        return Err(format!("{}: required field is missing", join(at, field.name())));
      }
    }
    Ok(())
  }

  fn check_field(&self, field: &FieldDescriptor, value: &Value, at: &str) -> Result<(), String> {
    if value.is_null() {
      return Ok(());
    }
    if field.is_map() {
      let Value::Object(map) = value else {
        return Err(wrong(at, "a mapping", value));
      };
      let Kind::Message(entry) = field.kind() else { unreachable!("a map entry is a message") };
      for (key, item) in map {
        self.check_single(&entry.map_entry_value_field(), item, &join(at, key), None)?;
      }
      return Ok(());
    }
    if field.is_list() {
      let Value::Array(items) = value else {
        return Err(wrong(at, "a list", value));
      };
      let rules = self.rules_of(field).and_then(|rules| nested(&rules, "repeated"));
      if let Some(min) = rules.as_ref().and_then(|r| set(r, "min_items")).and_then(|v| v.as_u64())
        && (items.len() as u64) < min
      {
        return Err(format!("{at}: needs at least {min} item(s)"));
      }
      if rules.as_ref().and_then(|r| set(r, "unique")) == Some(Proto::Bool(true))
        && let Some(twice) = (1..items.len()).find(|i| items[..*i].contains(&items[*i]))
      {
        return Err(format!("{at}[{twice}]: {} is listed twice", items[twice]));
      }
      let each = rules.and_then(|rules| nested(&rules, "items"));
      for (index, item) in items.iter().enumerate() {
        self.check_single(field, item, &format!("{at}[{index}]"), each.as_ref())?;
      }
      return Ok(());
    }
    let own = self.rules_of(field);
    self.check_single(field, value, at, own.as_ref())
  }

  fn check_single(
    &self,
    field: &FieldDescriptor,
    value: &Value,
    at: &str,
    rules: Option<&DynamicMessage>,
  ) -> Result<(), String> {
    if value.is_null() {
      return Ok(());
    }
    match field.kind() {
      Kind::String => {
        let Value::String(text) = value else {
          return Err(wrong(at, "a string", value));
        };
        let allowed = rules.and_then(|r| nested(r, "string")).and_then(|r| set(&r, "in"));
        if let Some(Proto::List(allowed)) = allowed {
          let allowed: Vec<&str> = allowed.iter().filter_map(Proto::as_str).collect();
          if !allowed.contains(&text.as_str()) {
            return Err(format!("{at}: \"{text}\" is not one of {}", allowed.join(", ")));
          }
        }
        Ok(())
      }
      Kind::Bool if value.is_boolean() => Ok(()),
      Kind::Bool => Err(wrong(at, "True or False", value)),
      Kind::Int64 => check_number(value, at, value.as_i64().is_some(), rules, "int64"),
      Kind::Uint64 => check_number(value, at, value.as_u64().is_some(), rules, "uint64"),
      Kind::Double => check_number(value, at, value.is_number(), rules, "double"),
      Kind::Message(desc) => self.check_message(&desc, value, at),
      other => unreachable!("config.proto uses {other:?}"),
    }
  }

  fn rules_of(&self, field: &FieldDescriptor) -> Option<DynamicMessage> {
    let options = field.options();
    options
      .has_extension(&self.rules)
      .then(|| options.get_extension(&self.rules).as_message().cloned())
      .flatten()
  }
}

/// A number that fits its proto type (`fits`), then the minimum and maximum rules of that type.
fn check_number(
  value: &Value,
  at: &str,
  fits: bool,
  rules: Option<&DynamicMessage>,
  kind_name: &str,
) -> Result<(), String> {
  if !fits {
    let want = match kind_name {
      "double" => "a number",
      "uint64" => "a whole number of at least 0",
      _ => "a whole number",
    };
    return Err(wrong(at, want, value));
  }
  let Some(rules) = rules.and_then(|rules| nested(rules, kind_name)) else {
    return Ok(());
  };
  // Every bound that config.proto writes is exact as a float.
  let n = value.as_f64().unwrap_or_default();
  type Holds = fn(f64, f64) -> bool;
  let bounds: [(&str, Holds, &str); 4] = [
    ("gte", |n, b| n >= b, "at least"),
    ("gt", |n, b| n > b, "above"),
    ("lte", |n, b| n <= b, "at most"),
    ("lt", |n, b| n < b, "below"),
  ];
  for (name, holds, words) in bounds {
    let bound = set(&rules, name).and_then(|bound| match bound {
      Proto::I64(b) => Some(b as f64),
      Proto::U64(b) => Some(b as f64),
      Proto::F64(b) => Some(b),
      _ => None,
    });
    if let Some(bound) = bound
      && !holds(n, bound)
    {
      return Err(format!("{at}: {value} is not {words} {bound}"));
    }
  }
  Ok(())
}

/// The path of every set scalar or list field under one field's rules, such as `repeated.items.string.in`.
fn rule_paths(rules: &DynamicMessage, at: &str, out: &mut Vec<String>) {
  for (field, value) in rules.fields() {
    let here = join(at, field.name());
    match value {
      Proto::Message(inner) => rule_paths(inner, &here, out),
      _ => out.push(here),
    }
  }
}

fn set(rules: &DynamicMessage, name: &str) -> Option<Proto> {
  rules.has_field_by_name(name).then(|| rules.get_field_by_name(name).map(|v| v.into_owned()))?
}

fn nested(rules: &DynamicMessage, name: &str) -> Option<DynamicMessage> {
  match set(rules, name)? {
    Proto::Message(message) => Some(message),
    _ => None,
  }
}

fn join(at: &str, key: &str) -> String {
  if at.is_empty() { key.to_string() } else { format!("{at}.{key}") }
}

fn wrong(at: &str, want: &str, value: &Value) -> String {
  let got = match value {
    Value::Null => "None",
    Value::Bool(_) => "True or False",
    Value::Number(_) => "a number",
    Value::String(_) => "a string",
    Value::Array(_) => "a list",
    Value::Object(_) => "a mapping",
  };
  let at = if at.is_empty() { "the config" } else { at };
  format!("{at}: expected {want}, got {got}")
}
