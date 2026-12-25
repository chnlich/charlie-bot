//! Perfetto page and merged-trace routes.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header, request::Parts};
use axum::response::Response;
use charliebot_compat::extract::flag_text;
use charliebot_compat::file_urls::{FILE_SERVER_MOUNT, mount_url};
use charliebot_compat::mimetypes::MimeTypes;
use charliebot_compat::mimetypes_table::APPLICATION_GZIP;
use charliebot_compat::responses::Failure;
use charliebot_compat::routing::get_only;
use charliebot_compat::static_files::StaticDirectory;
use charliebot_compat::urlquote::encode_pairs;
use charliebot_compat::{responses, static_files};
use charliebot_services::FeatureContext;
use charliebot_services::templating::STATIC_ASSET_VERSION_KEY;
use serde_json::{Value, json};

use crate::merge::{self, ArtifactShape, BuildFailure, BuildMode};

const VIEWER_PATH: &str = "/perfetto";
const MERGED_PATH: &str = "/perfetto/merged";
const DEFAULT_PATTERN: &str = "*.json";

static MIME_TYPES: OnceLock<MimeTypes> = OnceLock::new();

pub(super) fn router(features: &Arc<FeatureContext>) -> Router {
  Router::new()
    .route(VIEWER_PATH, get_only(perfetto_viewer))
    .route(MERGED_PATH, get_only(perfetto_merged))
    .with_state(Arc::clone(features))
}

pub(super) fn matches(path: &str) -> bool {
  path == VIEWER_PATH || path == MERGED_PATH
}

async fn perfetto_viewer(
  State(features): State<Arc<FeatureContext>>,
  uri: Uri,
  request: Parts,
) -> Response {
  let query = query_pairs(uri.query());
  let traces: Vec<String> = query
    .iter()
    .filter(|(name, value)| name == "trace" && !value.is_empty())
    .map(|(_, value)| value.clone())
    .collect();
  let dir = last_value(&query, "dir").map(str::to_string);
  let pattern = last_value(&query, "pattern").unwrap_or(DEFAULT_PATTERN).to_string();
  let title = last_value(&query, "title").map(str::to_string);
  let slim = match slim_flag(&query) {
    Ok(slim) => slim,
    Err(response) => return *response,
  };

  let mut inputs: Vec<(String, Option<PathBuf>)> =
    traces.iter().map(|value| trace_input(value)).collect();
  if let Some(directory) = dir.as_deref().map(disk_path) {
    let pattern_for_scan = pattern.clone();
    match tokio::task::spawn_blocking(move || discover_trace_paths(&directory, &pattern_for_scan))
      .await
    {
      Ok(Ok(paths)) => inputs.extend(paths.into_iter().map(|path| (mount_url(&path), Some(path)))),
      Ok(Err(error)) => return responses::internal_error("OSError", error.message().to_string()),
      Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
    }
  }
  if inputs.is_empty() {
    return render_perfetto_empty(&features, &request);
  }

  let all_local = inputs.clone();
  let all_local = tokio::task::spawn_blocking(move || all_local_json_traces(&all_local)).await;
  let all_local = match all_local {
    Ok(Ok(all_local)) => all_local,
    Ok(Err(error)) => return responses::internal_error("OSError", error.message().to_string()),
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };
  let mut warn = None;
  let trace_url = if all_local {
    let mut pairs: Vec<(String, String)> =
      traces.iter().map(|trace| ("trace".to_string(), trace.clone())).collect();
    if let Some(dir) = &dir {
      pairs.push(("dir".to_string(), dir.clone()));
      pairs.push(("pattern".to_string(), pattern.clone()));
    }
    if let Some(slim) = slim {
      pairs.push(("slim".to_string(), if slim { "True" } else { "False" }.to_string()));
    }
    format!("{MERGED_PATH}?{}", encode_pairs(&pairs))
  } else {
    if inputs.len() > 1 {
      warn =
        Some("Remote or non-JSON traces cannot be merged, showing first trace only".to_string());
    }
    inputs[0].0.clone()
  };
  let first_url = &inputs[0].0;
  let display_title = title
    .filter(|value| !value.is_empty())
    .or_else(|| dir.clone().filter(|value| !value.is_empty()))
    .or_else(|| {
      inputs[0]
        .1
        .as_deref()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
    })
    .unwrap_or_else(|| first_url.rsplit('/').next().unwrap_or(first_url).to_string());
  let is_merge = trace_url.starts_with(MERGED_PATH) && (inputs.len() > 1 || slim.unwrap_or(false));
  let context = json!({
    "trace_url": trace_url,
    "title": display_title,
    "warn": warn,
    "merge_count": inputs.len(),
    "is_merge": is_merge,
    "is_direct_pass": trace_url.starts_with(MERGED_PATH) && !is_merge,
  });
  match render_perfetto(&features, &context, &request) {
    Ok(response) => response,
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

async fn perfetto_merged(
  State(features): State<Arc<FeatureContext>>,
  uri: Uri,
  headers: HeaderMap,
) -> Response {
  // A preload can have the same fetch destination as JavaScript. Only the viewer requests a merge.
  if headers.contains_key(header::COOKIE)
    && !headers.contains_key(header::AUTHORIZATION)
    && headers.get("x-trace-viewer").is_none_or(|value| value != "1")
  {
    return json_error(StatusCode::FORBIDDEN, "Open the trace in the viewer.");
  }
  let query = query_pairs(uri.query());
  let traces: Vec<PathBuf> =
    query.iter().filter(|(name, _)| name == "trace").map(|(_, value)| disk_path(value)).collect();
  let dir = last_value(&query, "dir").map(disk_path);
  let pattern = last_value(&query, "pattern").unwrap_or(DEFAULT_PATTERN).to_string();
  let shape = match slim_flag(&query) {
    Ok(Some(slim)) => ArtifactShape::from(slim),
    Ok(None) => ArtifactShape::Full,
    Err(response) => return *response,
  };
  if traces.is_empty() && dir.is_none() {
    return json_error(
      StatusCode::BAD_REQUEST,
      "Provide at least one trace path with 'trace' or 'dir'.",
    );
  }

  // The discovery and each selected path check run on the blocking pool; the filesystem work stays off
  // Tokio's worker here.
  let resolve_traces =
    tokio::task::spawn_blocking(move || resolve_trace_paths(traces, dir.as_deref(), &pattern))
      .await;
  let resolved_paths = match resolve_traces {
    Ok(Ok(paths)) => paths,
    Ok(Err(response)) => return *response,
    Err(error) => return responses::internal_error("RuntimeError", error.to_string()),
  };

  let mode = if resolved_paths.len() == 1 && shape == ArtifactShape::Full {
    BuildMode::DirectPass
  } else {
    BuildMode::Merge
  };
  match merge::cached_build(features, resolved_paths.clone(), shape, mode).await {
    Ok(cache_path) => serve_cached_trace(&cache_path, &headers),
    Err(error) => {
      tracing::error!(
        paths = ?resolved_paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
        shape = ?shape,
        detail = %error.message(),
        "perfetto_merge_failed"
      );
      let detail = if mode == BuildMode::Merge
        && resolved_paths.len() == 1
        && shape == ArtifactShape::Slim
        && !error.is_not_a_trace()
      {
        format!("merged-trace build failed: {}", error.message())
      } else {
        error.message().to_string()
      };
      json_error(StatusCode::INTERNAL_SERVER_ERROR, &detail)
    }
  }
}

fn serve_cached_trace(cache_path: &Path, headers: &HeaderMap) -> Response {
  let directory = cache_path.parent().expect("the cache artifact has a parent directory");
  let name = cache_path.file_name().expect("the cache artifact has a file name").to_string_lossy();
  let served = StaticDirectory::new(directory.to_path_buf());
  let mut response = static_files::serve(
    &served,
    MIME_TYPES.get_or_init(MimeTypes::load),
    &format!("/{name}"),
    &Method::GET,
    headers,
  );
  if response.status() == StatusCode::OK || response.status() == StatusCode::PARTIAL_CONTENT {
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(APPLICATION_GZIP));
  }
  response
}

fn render_perfetto(
  features: &FeatureContext,
  context: &Value,
  request: &Parts,
) -> Result<Response, Failure> {
  let templating = &features.services.templating;
  let asset_version = templating
    .static_asset_version()
    .map_err(|error| Failure::new("OSError", error.to_string()))?;
  let mut context = context.clone();
  context
    .as_object_mut()
    .expect("the perfetto page context is an object")
    .insert(STATIC_ASSET_VERSION_KEY.to_string(), Value::String(asset_version));
  templating
    .render_page(features, "perfetto.html", &context, request)
    .map_err(|error| Failure::new(error.kind(), error.to_string()))
}

/// The viewer with no trace selected: a page answer stays a page, so the page's own words say how
/// to open it rather than an API error's JSON standing in for the document.
fn render_perfetto_empty(features: &FeatureContext, request: &Parts) -> Response {
  let context = json!({
    "empty": true,
    "title": "Trace viewer",
    "trace_url": "",
    "warn": null,
    "merge_count": 0,
    "is_merge": false,
    "is_direct_pass": false,
  });
  match render_perfetto(features, &context, request) {
    Ok(response) => response,
    Err(failure) => responses::internal_error(&failure.kind, failure.detail),
  }
}

/// The disk path that a `trace=` or `dir=` value names. The file-server mount comes off an absolute file-link path, and
/// any other value stands for itself. The viewer and the merged route resolve their values here alone.
fn disk_path(value: &str) -> PathBuf {
  match value.strip_prefix(FILE_SERVER_MOUNT).filter(|rest| rest.starts_with('/')) {
    Some(rest) => PathBuf::from(rest),
    None => PathBuf::from(value),
  }
}

/// A `trace=` value as the viewer reads it: a local path with its file-server URL, or a remote URL as given.
fn trace_input(value: &str) -> (String, Option<PathBuf>) {
  if !value.starts_with('/') {
    return (value.to_string(), None);
  }
  let path = disk_path(value);
  (mount_url(&path), Some(path))
}

fn discover_trace_paths(directory: &Path, pattern: &str) -> Result<Vec<PathBuf>, BuildFailure> {
  if !directory.is_dir() {
    tracing::warn!(dir = %directory.display(), "perfetto_dir_not_found");
    return Ok(Vec::new());
  }
  let mut matcher = GlobMatcher::new(pattern);
  let mut paths = Vec::new();
  for entry in fs::read_dir(directory).map_err(|error| BuildFailure::Failed(error.to_string()))? {
    let entry = entry.map_err(|error| BuildFailure::Failed(error.to_string()))?;
    let path = entry.path();
    let is_file = fs::metadata(&path).is_ok_and(|metadata| metadata.is_file());
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
      continue;
    };
    if is_file && matcher.is_match(name) {
      paths.push(path);
    }
  }
  paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
  Ok(paths)
}

fn resolve_trace_paths(
  mut paths: Vec<PathBuf>,
  directory: Option<&Path>,
  pattern: &str,
) -> Result<Vec<PathBuf>, Box<Response>> {
  if let Some(directory) = directory {
    match discover_trace_paths(directory, pattern) {
      Ok(discovered) if discovered.is_empty() => {
        return Err(Box::new(json_error(
          StatusCode::BAD_REQUEST,
          "Provide at least one trace path; 'dir' matched no files.",
        )));
      }
      Ok(discovered) => paths.extend(discovered),
      Err(error) => {
        return Err(Box::new(responses::internal_error("OSError", error.message().to_string())));
      }
    }
  }

  let mut resolved_paths = Vec::with_capacity(paths.len());
  for path in paths {
    match fs::metadata(&path) {
      Ok(metadata) if metadata.is_file() => {}
      Ok(_) | Err(_) => {
        return Err(Box::new(json_error(
          StatusCode::NOT_FOUND,
          &format!("Trace path not found: {}", path.display()),
        )));
      }
    }
    let resolved = match fs::canonicalize(&path) {
      Ok(path) => path,
      Err(error) => {
        return Err(Box::new(responses::internal_error(
          "OSError",
          format!("{}: {error}", path.display()),
        )));
      }
    };
    match merge::is_json_trace(&resolved) {
      Ok(true) => resolved_paths.push(resolved),
      Ok(false) => {
        return Err(Box::new(json_error(
          StatusCode::BAD_REQUEST,
          &format!("Trace is not JSON: {}", path.display()),
        )));
      }
      Err(error) => {
        return Err(Box::new(responses::internal_error("OSError", error.message().to_string())));
      }
    }
  }
  Ok(resolved_paths)
}

fn all_local_json_traces(inputs: &[(String, Option<PathBuf>)]) -> Result<bool, BuildFailure> {
  for (_, path) in inputs {
    let Some(path) = path else {
      return Ok(false);
    };
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
      return Ok(false);
    }
    if !merge::is_json_trace(path)? {
      return Ok(false);
    }
  }
  Ok(true)
}

fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
  form_urlencoded::parse(query.unwrap_or_default().as_bytes())
    .map(|(key, value)| (key.into_owned(), value.into_owned()))
    .collect()
}

/// The `slim` query flag, when the query carries one. A value that is not a boolean answers 422 at `["query", "slim"]`.
fn slim_flag(query: &[(String, String)]) -> Result<Option<bool>, Box<Response>> {
  last_value(query, "slim").map(|value| flag_text("slim", value)).transpose()
}
fn last_value<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
  pairs.iter().rev().find(|(name, _)| name == key).map(|(_, value)| value.as_str())
}

enum GlobToken {
  Star,
  Any,
  Literal(char),
  Class(Vec<char>),
}

/// A reusable glob pattern. It compiles once before the directory loop and reuses the name buffer.
struct GlobMatcher {
  tokens: Vec<GlobToken>,
  name: Vec<char>,
}

impl GlobMatcher {
  fn new(pattern: &str) -> Self {
    let pattern: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut index = 0;
    while index < pattern.len() {
      match pattern[index] {
        '*' => {
          if !matches!(tokens.last(), Some(GlobToken::Star)) {
            tokens.push(GlobToken::Star);
          }
          index += 1;
        }
        '?' => {
          tokens.push(GlobToken::Any);
          index += 1;
        }
        '[' => match parse_class(&pattern, index) {
          Some((class, next)) => {
            tokens.push(GlobToken::Class(class));
            index = next;
          }
          None => {
            tokens.push(GlobToken::Literal('['));
            index += 1;
          }
        },
        literal => {
          tokens.push(GlobToken::Literal(literal));
          index += 1;
        }
      }
    }
    Self { tokens, name: Vec::new() }
  }

  fn is_match(&mut self, name: &str) -> bool {
    self.name.clear();
    self.name.extend(name.chars());
    let (mut name_index, mut token_index) = (0, 0);
    let (mut star_index, mut star_end) = (None, 0);
    while name_index < self.name.len() {
      match self.tokens.get(token_index) {
        Some(GlobToken::Star) => {
          star_index = Some(token_index);
          star_end = name_index;
          token_index += 1;
        }
        Some(token) if glob_token_matches(token, self.name[name_index]) => {
          name_index += 1;
          token_index += 1;
        }
        None | Some(_) => match star_index {
          Some(star) => {
            star_end += 1;
            name_index = star_end;
            token_index = star + 1;
          }
          None => return false,
        },
      }
    }
    while matches!(self.tokens.get(token_index), Some(GlobToken::Star)) {
      token_index += 1;
    }
    token_index == self.tokens.len()
  }
}

fn glob_token_matches(token: &GlobToken, value: char) -> bool {
  match token {
    GlobToken::Star => unreachable!("star tokens are consumed by the matcher"),
    GlobToken::Any => true,
    GlobToken::Literal(literal) => *literal == value,
    GlobToken::Class(class) => class_matches(class, value),
  }
}

fn parse_class(pattern: &[char], start: usize) -> Option<(Vec<char>, usize)> {
  let mut cursor = start + 1;
  if cursor < pattern.len() && pattern[cursor] == '!' {
    cursor += 1;
  }
  if cursor < pattern.len() && pattern[cursor] == ']' {
    cursor += 1;
  }
  let close = (cursor..pattern.len()).find(|index| pattern[*index] == ']')?;
  Some((pattern[start + 1..close].to_vec(), close + 1))
}

fn class_matches(class: &[char], value: char) -> bool {
  let negated = class.first() == Some(&'!');
  let chars = if negated { &class[1..] } else { class };
  let mut matched = false;
  let mut index = 0;
  while index < chars.len() {
    if index + 2 < chars.len() && chars[index + 1] == '-' {
      if chars[index] <= chars[index + 2] && (chars[index]..=chars[index + 2]).contains(&value) {
        matched = true;
      }
      index += 3;
    } else {
      if chars[index] == value {
        matched = true;
      }
      index += 1;
    }
  }
  matched != negated
}

fn json_error(status: StatusCode, detail: &str) -> Response {
  responses::json(status, &json!({"detail": detail}))
}

#[cfg(test)]
mod tests;
