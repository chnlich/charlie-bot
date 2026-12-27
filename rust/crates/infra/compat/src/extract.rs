//! Request input: a JSON body, a query parameter and a multipart form. A value that fails answers 422 with the
//! `detail` body the CLI and the web pages read: `{"detail": [{"type", "loc", "msg"}]}`. `loc` is the request part
//! and the field's path, and `msg` the text of the first failure.
//!
//! A route whose body is checked after a dependency (auth, session lookup) reads it in two steps. [`read_json`]
//! reads and parses the bytes, so a syntax error answers before the dependency runs. [`ValidatedJson::from_json`]
//! or [`optional_json`] deserializes the parsed value after it. A route that checks the body first takes
//! [`ValidatedJson`] as an extractor, which runs both steps.
//!
//! A model is a `Deserialize` struct. A field's type states its shape, `#[serde(deny_unknown_fields)]` refuses
//! undeclared keys, and the helpers below state a field's bounds and choices in `#[serde(deserialize_with)]`.

use std::collections::HashMap;
use std::fmt::Display;
use std::io::Write;
use std::str::FromStr;

use axum::body::{Body, to_bytes};
use axum::extract::{FromRequest, Multipart, Request};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Error as _};
use serde_json::{Value, json};
use serde_path_to_error::Segment;
use tempfile::NamedTempFile;

use crate::json_bytes;
use crate::responses;

/// The largest text part of a multipart form, in bytes: the limit Starlette's form parser set.
const MAX_FORM_FIELD_BYTES: usize = 1024 * 1024;
/// The most file parts and the most text parts one form carries.
const MAX_FORM_FILES: usize = 1000;
const MAX_FORM_FIELDS: usize = 1000;

/// The pydantic message for a required field that the request lacks.
pub const FIELD_REQUIRED: &str = "Field required";
/// The pydantic message for a field that the request model forbids.
pub const EXTRA_FORBIDDEN: &str = "Extra inputs are not permitted";
const MODEL_ATTRIBUTES: &str =
  "Input should be a valid dictionary or object to extract fields from";

/// The 422 answer to one failed value: its `type`, `loc` and `msg`. It stays private, so each `type` is spelled in this
/// module and a caller picks one of the functions below.
fn unprocessable(kind: &str, loc: Vec<Value>, msg: String) -> Box<Response> {
  let body = json!({"detail": [{"type": kind, "loc": loc, "msg": msg}]});
  Box::new(responses::json(StatusCode::UNPROCESSABLE_ENTITY, &body))
}

/// The 422 answer to a required field that is absent at `loc`.
pub fn missing_field(loc: Vec<Value>) -> Box<Response> {
  unprocessable("missing", loc, FIELD_REQUIRED.to_string())
}

/// The 422 answer to a field at `loc` that the request model forbids.
pub fn extra_forbidden(loc: Vec<Value>) -> Box<Response> {
  unprocessable("extra_forbidden", loc, EXTRA_FORBIDDEN.to_string())
}

/// The 422 answer to a value that a route's own check refuses: the message is `Value error, <reason>`.
pub fn invalid_value(loc: Vec<Value>, reason: &str) -> Box<Response> {
  unprocessable("value_error", loc, format!("Value error, {reason}"))
}

/// The 422 answer to a text that is not one of the accepted choices.
pub fn literal_error(loc: Vec<Value>, msg: String) -> Box<Response> {
  unprocessable("literal_error", loc, msg)
}

/// The 400 answer to a multipart form the reader refuses, with the message as its `detail`.
fn bad_form(message: impl Into<String>) -> Box<Response> {
  Box::new(responses::json(StatusCode::BAD_REQUEST, &json!({"detail": message.into()})))
}

/// Step one: the body's bytes, parsed. `None` when the body is empty or JSON `null`: a required model reports it as
/// missing, an optional model reads it as absent. A non-empty body whose content type is not JSON is refused here.
pub async fn read_json(headers: &HeaderMap, body: Body) -> Result<Option<Value>, Box<Response>> {
  let raw = to_bytes(body, usize::MAX).await.map_err(|error| {
    tracing::debug!(error = %error, "request body read failed");
    bad_form("There was an error parsing the body")
  })?;
  if raw.is_empty() {
    return Ok(None);
  }
  let content_type = headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok());
  if !content_type.is_some_and(is_json_content_type) {
    return Err(unprocessable(
      "model_attributes_type",
      vec![json!("body")],
      MODEL_ATTRIBUTES.to_string(),
    ));
  }
  let json_error = |error: String| {
    unprocessable("json_invalid", vec![json!("body")], format!("JSON decode error: {error}"))
  };
  let text = json_bytes::utf8_body(&raw).map_err(json_error)?;
  let value: Value =
    serde_json::from_slice(&text).map_err(|error| json_error(error.to_string()))?;
  Ok(if value.is_null() { None } else { Some(value) })
}

/// True when the media type is `application/json` or `application/*+json`, compared case-insensitively.
fn is_json_content_type(value: &str) -> bool {
  let media_type = value.split(';').next().unwrap_or_default().trim();
  let mut components = media_type.split('/');
  let (Some(main_type), Some(sub_type), None) =
    (components.next(), components.next(), components.next())
  else {
    return false;
  };
  main_type.eq_ignore_ascii_case("application")
    && !sub_type.is_empty()
    && (sub_type.eq_ignore_ascii_case("json") || sub_type.to_ascii_lowercase().ends_with("+json"))
}

/// A required JSON body of model `T`, checked by serde.
pub struct ValidatedJson<T>(pub T);

impl<T: DeserializeOwned> ValidatedJson<T> {
  /// Step two for a required body: an absent body is a `missing` error at `body`.
  pub fn from_json(json: Option<Value>) -> Result<Self, Box<Response>> {
    match json {
      Some(value) => deserialize_body(value).map(ValidatedJson),
      None => Err(missing_field(vec![json!("body")])),
    }
  }
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ValidatedJson<T> {
  type Rejection = Response;

  async fn from_request(request: Request, _state: &S) -> Result<Self, Self::Rejection> {
    let (parts, body) = request.into_parts();
    let json = read_json(&parts.headers, body).await.map_err(|response| *response)?;
    Self::from_json(json).map_err(|response| *response)
  }
}

/// A nested object field: the object is checked against `T`, and the field keeps the object as sent. A nested
/// object's errors answer as `T`'s own do, under the field's path.
pub fn checked_value<'de, T: DeserializeOwned, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Value>, D::Error> {
  let value = Option::<Value>::deserialize(deserializer)?;
  if let Some(object) = &value {
    T::deserialize(object).map_err(D::Error::custom)?;
  }
  Ok(value)
}

/// Step two for an optional body: an absent body is `None`.
pub fn optional_json<T: DeserializeOwned>(json: Option<Value>) -> Result<Option<T>, Box<Response>> {
  json.map(deserialize_body).transpose()
}

fn deserialize_body<T: DeserializeOwned>(value: Value) -> Result<T, Box<Response>> {
  serde_path_to_error::deserialize(value).map_err(|error| from_serde("body", error))
}

/// The 422 answer to a serde failure under `part` (`body` or `query`). serde names a missing field in its message, not
/// in its path, so the name joins the path as the failing `loc` step. An undeclared key is already the path's last step,
/// since serde_path_to_error records each map key before its value is read.
fn from_serde(part: &str, error: serde_path_to_error::Error<serde_json::Error>) -> Box<Response> {
  let mut loc = vec![json!(part)];
  loc.extend(error.path().iter().filter_map(|segment| match segment {
    Segment::Seq { index } => Some(json!(index)),
    Segment::Map { key } => Some(json!(key)),
    Segment::Enum { variant } => Some(json!(variant)),
    Segment::Unknown => None,
  }));
  let message = error.inner().to_string();
  if let Some(name) = quoted_after(&message, "missing field `") {
    loc.push(json!(name));
    return missing_field(loc);
  }
  if quoted_after(&message, "unknown field `").is_some() {
    return extra_forbidden(loc);
  }
  unprocessable("value_error", loc, message)
}

/// The name between `prefix` and the next backtick.
fn quoted_after<'a>(message: &'a str, prefix: &str) -> Option<&'a str> {
  message.strip_prefix(prefix)?.split('`').next()
}

/// One query parameter, parsed as `T`. A required parameter that is absent, and a text `T` refuses, answer 422 at
/// `["query", name]`.
pub struct QueryParam<T>(pub T);

impl<T: FromStr> QueryParam<T>
where
  T::Err: Display,
{
  pub fn required(params: &HashMap<String, String>, name: &str) -> Result<Self, Box<Response>> {
    Self::optional(params, name)?.ok_or_else(|| missing_query(name))
  }

  pub fn optional(
    params: &HashMap<String, String>,
    name: &str,
  ) -> Result<Option<Self>, Box<Response>> {
    params
      .get(name)
      .map(|text| {
        text
          .parse::<T>()
          .map(QueryParam)
          .map_err(|error| unprocessable("value_error", query_loc(name), error.to_string()))
      })
      .transpose()
  }
}

fn query_loc(name: &str) -> Vec<Value> {
  vec![json!("query"), json!(name)]
}

/// The 422 answer to a required query parameter that is absent.
pub fn missing_query(name: &str) -> Box<Response> {
  missing_field(query_loc(name))
}

/// A query integer, checked against `ge` and `le` when they are set.
pub fn query_int(
  params: &HashMap<String, String>,
  name: &str,
  ge: Option<i64>,
  le: Option<i64>,
) -> Result<Option<i64>, Box<Response>> {
  params.get(name).map(|text| int_text(name, text, ge, le)).transpose()
}

/// One query integer's text, checked against `ge` and `le` when they are set.
pub fn int_text(
  name: &str,
  text: &str,
  ge: Option<i64>,
  le: Option<i64>,
) -> Result<i64, Box<Response>> {
  let value = text
    .parse::<i64>()
    .map_err(|error| unprocessable("value_error", query_loc(name), error.to_string()))?;
  if let Some(bound) = ge.filter(|bound| value < *bound) {
    let msg = format!("Input should be greater than or equal to {bound}");
    return Err(unprocessable("value_error", query_loc(name), msg));
  }
  if let Some(bound) = le.filter(|bound| value > *bound) {
    let msg = format!("Input should be less than or equal to {bound}");
    return Err(unprocessable("value_error", query_loc(name), msg));
  }
  Ok(value)
}

/// One query boolean's text, in the lax form the query routes accept.
pub fn flag_text(name: &str, text: &str) -> Result<bool, Box<Response>> {
  text
    .parse::<Flag>()
    .map(|flag| flag.0)
    .map_err(|message| unprocessable("value_error", query_loc(name), message.to_string()))
}

/// A query boolean in the lax form the query routes accept: `1`, `on`, `t`, `true`, `y` or `yes`, and their
/// negatives, in any letter case.
pub struct Flag(pub bool);

impl FromStr for Flag {
  type Err = &'static str;

  fn from_str(text: &str) -> Result<Self, Self::Err> {
    match text.to_ascii_lowercase().as_str() {
      "1" | "on" | "t" | "true" | "y" | "yes" => Ok(Flag(true)),
      "0" | "off" | "f" | "false" | "n" | "no" => Ok(Flag(false)),
      _ => Err("Input should be a valid boolean, unable to interpret input"),
    }
  }
}

/// A query text that must be one of `choices`, returned as the matching choice.
pub fn query_choice(
  params: &HashMap<String, String>,
  name: &str,
  choices: &'static [&'static str],
) -> Result<Option<&'static str>, Box<Response>> {
  let Some(text) = params.get(name) else {
    return Ok(None);
  };
  choices
    .iter()
    .copied()
    .find(|choice| *choice == text)
    .map(Some)
    .ok_or_else(|| literal_error(query_loc(name), format!("Input should be {}", one_of(choices))))
}

/// The choices as Pydantic prints them: `'a'`, `'a' or 'b'`, `'a', 'b' or 'c'`.
fn one_of(choices: &[&str]) -> String {
  let quoted: Vec<String> = choices.iter().map(|choice| format!("'{choice}'")).collect();
  match quoted.split_last() {
    Some((last, [])) => last.clone(),
    Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    None => String::new(),
  }
}

/// A multipart form read in full: each text part as a string, each file part as a temporary file.
pub struct Form {
  fields: HashMap<String, String>,
  files: HashMap<String, UploadedFile>,
}

/// A file part: the client's file name and the file that holds its bytes. The file is removed with this value.
pub struct UploadedFile {
  pub filename: String,
  pub file: NamedTempFile,
}

impl Form {
  pub fn text(&self, name: &str) -> Option<&str> {
    self.fields.get(name).map(String::as_str)
  }

  pub fn file(&self, name: &str) -> Option<&UploadedFile> {
    self.files.get(name)
  }

  /// A required file part. A request without it answers 422 `missing` at `["body", name]`.
  pub fn required_file(&self, name: &str) -> Result<&UploadedFile, Box<Response>> {
    self.file(name).ok_or_else(|| missing_part(name))
  }

  /// A required text part. A request without it answers 422 `missing` at `["body", name]`.
  pub fn required_text(&self, name: &str) -> Result<&str, Box<Response>> {
    self.text(name).ok_or_else(|| missing_part(name))
  }
}

fn missing_part(name: &str) -> Box<Response> {
  missing_field(vec![json!("body"), json!(name)])
}

/// Reads a multipart request in full. A malformed form answers 400, and a text part over 1 MiB answers 400 as
/// Starlette's form parser did. A file part streams to a temporary file of any size. The route lifts axum's default
/// body limit (`DefaultBodyLimit::disable`) for a form it accepts in full.
pub async fn read_form(request: Request) -> Result<Form, Box<Response>> {
  let mut multipart =
    Multipart::from_request(request, &()).await.map_err(|error| bad_form(error.body_text()))?;
  let mut form = Form { fields: HashMap::new(), files: HashMap::new() };
  let (mut file_count, mut field_count) = (0usize, 0usize);
  while let Some(mut field) =
    multipart.next_field().await.map_err(|error| bad_form(error.body_text()))?
  {
    let name = field
      .name()
      .ok_or_else(|| bad_form("The Content-Disposition header field \"name\" must be provided."))?
      .to_string();
    match field.file_name().map(str::to_string) {
      Some(filename) => {
        file_count += 1;
        if file_count > MAX_FORM_FILES {
          return Err(bad_form("Too many files. Maximum number of files is 1000."));
        }
        let mut file = NamedTempFile::new().map_err(|error| bad_form(error.to_string()))?;
        while let Some(chunk) = field.chunk().await.map_err(|error| bad_form(error.body_text()))? {
          file.write_all(&chunk).map_err(|error| bad_form(error.to_string()))?;
        }
        form.files.insert(name, UploadedFile { filename, file });
      }
      None => {
        field_count += 1;
        if field_count > MAX_FORM_FIELDS {
          return Err(bad_form("Too many fields. Maximum number of fields is 1000."));
        }
        let mut data = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(|error| bad_form(error.body_text()))? {
          if data.len() + chunk.len() > MAX_FORM_FIELD_BYTES {
            return Err(bad_form("Part exceeded maximum size of 1024KB."));
          }
          data.extend_from_slice(&chunk);
        }
        form.fields.insert(name, String::from_utf8_lossy(&data).into_owned());
      }
    }
  }
  Ok(form)
}

/// Declares a string field's allowed choices as a marker type. `choices!(Mode = MODE_CHOICES);` (a `&[&str]`
/// expression) gives `#[serde(deserialize_with = "Mode::text")]` for a `String` field, `Mode::optional` for an
/// `Option<String>` that refuses null, and `Mode::nullable` for an `Option<String>` where null is valid. A text outside
/// the choices answers `value_error` with `Input should be 'manager' or 'worker'`.
#[macro_export]
macro_rules! choices {
  ($name:ident = $choices:expr) => {
    pub struct $name;

    impl $name {
      pub fn text<'de, D: $crate::extract::__serde::Deserializer<'de>>(
        deserializer: D,
      ) -> Result<String, D::Error> {
        $crate::extract::choice_text(deserializer, $choices)
      }

      pub fn optional<'de, D: $crate::extract::__serde::Deserializer<'de>>(
        deserializer: D,
      ) -> Result<Option<String>, D::Error> {
        $crate::extract::choice_text(deserializer, $choices).map(Some)
      }

      pub fn nullable<'de, D: $crate::extract::__serde::Deserializer<'de>>(
        deserializer: D,
      ) -> Result<Option<String>, D::Error> {
        $crate::extract::nullable_choice_text(deserializer, $choices)
      }
    }
  };
}

#[doc(hidden)]
pub use serde as __serde;

/// The text of a choice field, which must be one of `choices`.
pub fn choice_text<'de, D: Deserializer<'de>>(
  deserializer: D,
  choices: &[&str],
) -> Result<String, D::Error> {
  choice_of(String::deserialize(deserializer)?, choices)
}

/// The optional text of a choice field: null passes, any other text must be one of `choices`.
pub fn nullable_choice_text<'de, D: Deserializer<'de>>(
  deserializer: D,
  choices: &[&str],
) -> Result<Option<String>, D::Error> {
  Option::<String>::deserialize(deserializer)?.map(|text| choice_of(text, choices)).transpose()
}

fn choice_of<E: serde::de::Error>(text: String, choices: &[&str]) -> Result<String, E> {
  if choices.contains(&text.as_str()) {
    Ok(text)
  } else {
    Err(E::custom(format!("Input should be {}", one_of(choices))))
  }
}

/// Bounds on a number field. `#[serde(deserialize_with = "at_least::<0, _>")]` checks a required field and
/// `at_least_or_null` an optional one. A value outside its bound answers `value_error` with the bound's text.
pub fn at_least<'de, const MIN: i64, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<i64, D::Error> {
  at_least_value::<MIN, D::Error>(i64::deserialize(deserializer)?)
}

pub fn at_least_or_null<'de, const MIN: i64, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<i64>, D::Error> {
  Option::<i64>::deserialize(deserializer)?.map(at_least_value::<MIN, D::Error>).transpose()
}

/// A number field within `MIN..=MAX`. An optional one is `between_non_null`, and a null in either refuses.
pub fn between<'de, const MIN: i64, const MAX: i64, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<i64, D::Error> {
  at_most_value::<MAX, D::Error>(at_least_value::<MIN, D::Error>(i64::deserialize(deserializer)?)?)
}

/// A text field of at most `MAX` characters.
pub fn max_chars<'de, const MAX: usize, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<String, D::Error> {
  max_chars_value::<MAX, D::Error>(String::deserialize(deserializer)?)
}

pub fn max_chars_or_null<'de, const MAX: usize, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<String>, D::Error> {
  Option::<String>::deserialize(deserializer)?.map(max_chars_value::<MAX, D::Error>).transpose()
}

/// A text field of at least `MIN` characters.
pub fn min_chars<'de, const MIN: usize, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<String, D::Error> {
  let text = String::deserialize(deserializer)?;
  if text.chars().count() >= MIN {
    Ok(text)
  } else {
    Err(D::Error::custom(format!("String should have at least {MIN} characters")))
  }
}

/// A list of at most `MAX` items.
pub fn max_items<'de, const MAX: usize, T: Deserialize<'de>, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Vec<T>, D::Error> {
  max_items_value::<MAX, T, D::Error>(Vec::deserialize(deserializer)?)
}

/// A field whose absence and null differ: `None` when the key is absent (with `#[serde(default)]`), `Some(None)`
/// when it is null, and `Some(Some(value))` otherwise. A PATCH body reads its fields this way.
pub fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
  Option::<T>::deserialize(deserializer).map(Some)
}

/// An optional field that refuses null: `None` when the key is absent (with `#[serde(default)]`), and a sent null is a
/// 422 that names the field's type.
pub fn non_null<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<T>, D::Error> {
  T::deserialize(deserializer).map(Some)
}

/// The optional form of `between`: an absent key is `None`, and a sent null is refused.
pub fn between_non_null<'de, const MIN: i64, const MAX: i64, D: Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<i64>, D::Error> {
  between::<MIN, MAX, D>(deserializer).map(Some)
}

fn at_least_value<const MIN: i64, E: serde::de::Error>(value: i64) -> Result<i64, E> {
  if value >= MIN {
    Ok(value)
  } else {
    Err(E::custom(format!("Input should be greater than or equal to {MIN}")))
  }
}

fn at_most_value<const MAX: i64, E: serde::de::Error>(value: i64) -> Result<i64, E> {
  if value <= MAX {
    Ok(value)
  } else {
    Err(E::custom(format!("Input should be less than or equal to {MAX}")))
  }
}

fn max_chars_value<const MAX: usize, E: serde::de::Error>(text: String) -> Result<String, E> {
  if text.chars().count() <= MAX {
    Ok(text)
  } else {
    Err(E::custom(format!("String should have at most {MAX} characters")))
  }
}

fn max_items_value<const MAX: usize, T, E: serde::de::Error>(items: Vec<T>) -> Result<Vec<T>, E> {
  if items.len() <= MAX {
    Ok(items)
  } else {
    Err(E::custom(format!("List should have at most {MAX} items")))
  }
}
