//! The page render over the template engine: the render of a named template for a request, and the template globals
//! of a feature context. The engine in `templating` owns the sources, the watch and the asset digests; this module reads
//! the feature context, so the engine never names one.

use axum::http::request::Parts;
use axum::response::Response;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::hooks::{FeatureContext, TemplateGlobalScope};
use crate::templating::{
  RENDER_MEMO_ENTRIES, RenderError, RenderMemo, StableGlobalsMemo, TemplateGlobal, Templating,
  request_context, substitute_placeholders,
};

impl Templating {
  /// The render of template `name` with `context`, the request under `request`, the template globals of
  /// `features.hooks` and the page parts, as Starlette's `TemplateResponse(request, name, context)` does.
  /// A failing global fails the render.
  pub fn render_page(
    &self,
    features: &FeatureContext,
    name: &str,
    context: &Value,
    request: &Parts,
  ) -> Result<Response, RenderError> {
    self.render_page_with_substitutions(features, name, context, request, &[])
  }

  /// The render of a page, with each `(placeholder, text)` pair's text written where the page carries its placeholder.
  ///
  /// The template engine copies every value it writes, and a page can carry one value far larger than its template.
  /// Such a value renders as a short placeholder and is substituted into the finished HTML, so one request copies it
  /// once instead of once per engine stage. A placeholder that the rendered page does not carry fails the render,
  /// because serving the placeholder would break the page's script.
  pub fn render_page_with_substitutions(
    &self,
    features: &FeatureContext,
    name: &str,
    context: &Value,
    request: &Parts,
    substitutions: &[(&str, &str)],
  ) -> Result<Response, RenderError> {
    let html = self.render_page_html(features, name, context, request, substitutions)?;
    Ok(self.page_response(name, html, request))
  }

  /// The registered template globals of the feature context's current config and credentials, for a caller that
  /// keeps a rendered page and must tell when the values it rendered with moved.
  pub fn render_globals(
    &self,
    features: &FeatureContext,
  ) -> Result<Vec<TemplateGlobal>, RenderError> {
    self.globals(features)
  }

  /// The rendered page and each `(placeholder, text)` substitution, as the finished HTML.
  ///
  /// A caller that builds its own response reads the page this way, so the response headers have one owner.
  pub fn render_page_html(
    &self,
    features: &FeatureContext,
    name: &str,
    context: &Value,
    request: &Parts,
    substitutions: &[(&str, &str)],
  ) -> Result<String, RenderError> {
    let html = self.render_page_template(features, name, context, request)?;
    substitute_placeholders(name, (*html).clone(), substitutions)
  }

  /// The render of a page with its placeholders still in place, for a caller that keeps the finished page while its
  /// template output and substituted texts hold their value.
  pub fn render_page_template(
    &self,
    features: &FeatureContext,
    name: &str,
    context: &Value,
    request: &Parts,
  ) -> Result<Arc<String>, RenderError> {
    let globals = self.globals(features)?;
    let request = request_context(request);
    let revision = self.watch.revision();
    {
      let mut memo = self.render_memo.lock().expect("the render memo mutex is not poisoned");
      if let Some(at) = memo.iter().position(|entry| {
        entry.revision == revision
          && entry.name == name
          && entry.globals == globals
          && entry.context == *context
          && entry.request == request
      }) {
        // The page served again is the newest render, so an eviction takes the one served longest ago.
        let entry = memo.remove(at);
        let html = Arc::clone(&entry.html);
        memo.push(entry);
        return Ok(html);
      }
    }
    let mut render_context = context.clone();
    render_context
      .as_object_mut()
      .expect("a page context is a JSON object")
      .insert("request".to_string(), request.clone());
    let html = Arc::new(self.render(name, &render_context, globals.clone(), revision)?);
    let mut memo = self.render_memo.lock().expect("the render memo mutex is not poisoned");
    // A moved tree renders under a new revision, and the renders it replaces never answer again.
    memo.retain(|entry| entry.revision == revision);
    memo.push(RenderMemo {
      revision,
      name: name.to_string(),
      globals,
      context: context.clone(),
      request,
      html: Arc::clone(&html),
    });
    if memo.len() > RENDER_MEMO_ENTRIES {
      memo.remove(0);
    }
    Ok(html)
  }

  /// The stable globals of the current config and credentials, evaluated once per version of the two files and served
  /// from the memo until either moves, with the two values they were read from.
  pub fn stable_globals(
    &self,
    features: &FeatureContext,
  ) -> Result<StableGlobalsMemo, RenderError> {
    let config = features.config.get().map_err(|error| RenderError::Global(error.to_string()))?;
    let credentials =
      features.credentials.get().map_err(|error| RenderError::Global(error.to_string()))?;
    let held = self
      .globals_memo
      .lock()
      .expect("the globals memo mutex is not poisoned")
      .as_ref()
      .filter(|entry| {
        Arc::ptr_eq(&entry.config, &config) && Arc::ptr_eq(&entry.credentials, &credentials)
      })
      .cloned();
    if let Some(held) = held {
      return Ok(held);
    }
    let mut values = HashMap::new();
    for (global_name, global) in features.hooks.template_globals() {
      if global.scope == TemplateGlobalScope::Stable {
        let value = (global.function)(features).map_err(RenderError::Global)?;
        values.insert(global_name, value);
      }
    }
    let entry = StableGlobalsMemo { config, credentials, values: Arc::new(values) };
    *self.globals_memo.lock().expect("the globals memo mutex is not poisoned") =
      Some(entry.clone());
    Ok(entry)
  }

  /// The registered template globals of the feature context's current config and credentials.
  ///
  /// A stable global is evaluated once per config and credentials version and served from the memo until either
  /// file moves; a live global is evaluated here at every render. Both hot reloads hand out a new `Arc` when their
  /// file moves, so a reload still reaches every template.
  fn globals(&self, features: &FeatureContext) -> Result<Vec<TemplateGlobal>, RenderError> {
    let stable = self.stable_globals(features)?.values;
    let mut globals = Vec::new();
    for (global_name, global) in features.hooks.template_globals() {
      let value = match global.scope {
        TemplateGlobalScope::Stable => {
          stable.get(global_name).cloned().expect("every stable global was evaluated into the memo")
        }
        TemplateGlobalScope::Live => (global.function)(features).map_err(RenderError::Global)?,
      };
      globals.push((global_name, value));
    }
    Ok(globals)
  }
}
