//! The Google search call and its grounding sources: one `generateContent` request with the `google_search` tool,
//! then one redirect resolution per grounding chunk.

use charliebot_compat::mimetypes_table::APPLICATION_JSON;
use charliebot_core::config::{API_BASE_KEY, BackendOption, CREDENTIAL_KEY};
use charliebot_core::credentials::{API_KEY_FIELD, Credentials};
use charliebot_core::headers::X_GOOG_API_KEY;
use futures_util::future::join_all;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

/// How many characters of an upstream body an error text carries.
const BODY_EXCERPT_CHARS: usize = 500;

/// One grounding chunk: the redirect URL Google returned and the page title it named.
struct Chunk {
  uri: String,
  title: String,
}

/// One source line: the real URL when its redirect resolved, else the redirect URL and the failure text.
struct Source {
  title: String,
  url: String,
  error: Option<String>,
}

/// One search: the answer text, the queries Google ran, and the sources.
pub struct Search {
  answer: String,
  queries: Vec<String>,
  sources: Vec<Source>,
}

impl Search {
  /// The tool result text: the answer, one `Search queries:` line, then `Sources:` with one line per source.
  pub fn render(&self) -> String {
    let queries = match self.queries.is_empty() {
      true => "none".to_string(),
      false => self.queries.join(", "),
    };
    let mut lines =
      vec![self.answer.clone(), format!("Search queries: {queries}"), "Sources:".to_string()];
    let indexed_sources = self.sources.iter().enumerate();
    for (index, source) in indexed_sources {
      let mut line = format!("[{}] {} — {}", index + 1, source.title, source.url);
      if let Some(error) = &source.error {
        line.push_str(&format!(" (redirect resolution failed: {error})"));
      }
      lines.push(line);
    }
    lines.join("\n")
  }
}

/// One web search for `query` on the model of `option`, at its `api_base`, with each source's redirect URL resolved or
/// its resolution failure kept.
///
/// Every failure is the tool result text: an option without its `api_base` or `credential` string, a credential the
/// profile lacks, a non-200 answer, a body without a candidate, or a request that did not complete.
pub async fn search(
  credentials: &Credentials,
  client: &Client,
  option: &BackendOption,
  query: &str,
) -> Result<Search, String> {
  let endpoint = option_str(option, API_BASE_KEY)?;
  let credential = option_str(option, CREDENTIAL_KEY)?;
  let key = credentials
    .get(credential, API_KEY_FIELD)
    .filter(|value| value.is_truthy())
    .map(|value| value.value_str())
    .ok_or_else(|| {
      format!("web search is not configured: credentials.yaml has no {credential}.api_key")
    })?;
  let url = format!("{}/models/{}:generateContent", endpoint.trim_end_matches('/'), option.model);
  let payload = json!({
    "contents": [{"role": "user", "parts": [{"text": query}]}],
    "tools": [{"google_search": {}}],
  });
  let response = client
    .post(&url)
    .header(reqwest::header::CONTENT_TYPE, APPLICATION_JSON)
    .header(X_GOOG_API_KEY, key)
    .body(serde_json::to_vec(&payload).expect("a JSON value serializes"))
    .send()
    .await
    .map_err(|error| format!("the Google search request failed: {error}"))?;
  let status = response.status();
  let body = response
    .bytes()
    .await
    .map_err(|error| format!("reading the Google search answer failed: {error}"))?;
  if status != StatusCode::OK {
    return Err(format!("Google search failed with HTTP {}: {}", status.as_u16(), excerpt(&body)));
  }
  let document: Value = serde_json::from_slice(&body).map_err(|error| {
    format!("the Google search answer is not JSON: {error}: {}", excerpt(&body))
  })?;
  let candidate = document
    .get("candidates")
    .and_then(Value::as_array)
    .and_then(|candidates| candidates.first())
    .ok_or_else(|| format!("Google search returned no candidate (HTTP 200): {}", excerpt(&body)))?;
  let answer = candidate
    .pointer("/content/parts")
    .and_then(Value::as_array)
    .map(|parts| {
      parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
    })
    .unwrap_or_default();
  let grounding = candidate.get("groundingMetadata");
  let queries = grounding
    .and_then(|grounding| grounding.get("webSearchQueries"))
    .and_then(Value::as_array)
    .map(|values| values.iter().filter_map(Value::as_str).map(str::to_string).collect())
    .unwrap_or_default();
  let chunks = grounding
    .and_then(|grounding| grounding.get("groundingChunks"))
    .and_then(Value::as_array)
    .map(|values| values.iter().filter_map(chunk).collect())
    .unwrap_or_default();
  Ok(Search { answer, queries, sources: resolve_sources(client, chunks).await })
}

/// The string value of one type key of the search option.
fn option_str<'a>(option: &'a BackendOption, key: &str) -> Result<&'a str, String> {
  option
    .type_fields
    .get(key)
    .and_then(|value| value.as_str())
    .ok_or_else(|| format!("backends.options {} has no string {key}", option.id))
}

/// One grounding chunk's redirect URL and title. A chunk without a `web.uri` names no source.
fn chunk(value: &Value) -> Option<Chunk> {
  let web = value.get("web")?;
  let uri = web.get("uri").and_then(Value::as_str).filter(|uri| !uri.is_empty())?;
  let title = web.get("title").and_then(Value::as_str).unwrap_or("").to_string();
  Some(Chunk { uri: uri.to_string(), title })
}

/// One source per chunk, with every redirect URL resolved in parallel. A failed chunk keeps its redirect URL and
/// carries the error.
async fn resolve_sources(client: &Client, chunks: Vec<Chunk>) -> Vec<Source> {
  join_all(chunks.into_iter().map(|chunk| resolve_source(client, chunk))).await
}

async fn resolve_source(client: &Client, chunk: Chunk) -> Source {
  match redirect_target(client, &chunk.uri).await {
    Ok(url) => Source { title: chunk.title, url, error: None },
    Err(error) => Source { title: chunk.title, url: chunk.uri, error: Some(error) },
  }
}

/// One GET that does not follow redirects. A source's real URL is the `Location` of its grounding redirect.
async fn redirect_target(client: &Client, uri: &str) -> Result<String, String> {
  let response = client.get(uri).send().await.map_err(|error| error.to_string())?;
  let status = response.status();
  match response.headers().get(reqwest::header::LOCATION).and_then(|value| value.to_str().ok()) {
    Some(location) => Ok(location.to_string()),
    None => Err(format!("HTTP {} without a Location header", status.as_u16())),
  }
}

/// The start of an upstream body, for an error text.
fn excerpt(body: &[u8]) -> String {
  String::from_utf8_lossy(body).chars().take(BODY_EXCERPT_CHARS).collect()
}
