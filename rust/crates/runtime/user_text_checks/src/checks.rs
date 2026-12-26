//! The check scans of one reply's text or one page: internal ids, session ids, links, commit hashes and vocabulary.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::LazyLock;

use charliebot_compat::file_urls;
use fancy_regex::Regex;

use crate::api::{
  COMMIT_NAMED, LINK_RENDERABLE, PROSE_DASH, RULE_DEFINED_TERMS, SESSION_LINKED, TRACKER_ID_NEARBY,
  TextViolation, UserTextChecks, VOCABULARY_RULE_TERM,
};
use crate::links::check_page_link;
use crate::markup::{
  fenced_code_ranges, inline_code_spans, markdown_links, session_target_matches,
};
use crate::page::PageScan;
use crate::text::{
  display_block, em_dash_runs, is_inside, is_url_or_path, line_blocks, line_for_span,
  within_linear_window,
};

const LINEAR_ID_PATTERN: &str = r"[A-Z]{2,}-\d+";
const SESSION_ID_PATTERN: &str = concat!(
  r"(?<![\p{L}\p{N}_])(?:",
  r"(?P<full>[A-Fa-f0-9]{8}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{4}-[A-Fa-f0-9]{12})",
  r"|(?P<short>[0-9a-f]{8}))",
  r"(?![\p{L}\p{N}_])",
);
const COMMIT_HASH_PATTERN: &str = r"(?<![\p{L}\p{N}_])(?P<hash>[0-9a-fA-F]{7,40})(?![\p{L}\p{N}_])";

static LINEAR_ID_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(LINEAR_ID_PATTERN).expect("the Linear id pattern is valid"));
static SESSION_ID_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(SESSION_ID_PATTERN).expect("the session id pattern is valid"));
static COMMIT_HASH_RE: LazyLock<Regex> =
  LazyLock::new(|| Regex::new(COMMIT_HASH_PATTERN).expect("the commit hash pattern is valid"));

#[derive(Clone)]
struct SessionMatch {
  range: Range<usize>,
  snippet: String,
  full_id: String,
}

impl UserTextChecks {
  /// The reply's internal ids that have no Linear id within the window. A link target is not body text, so an internal id
  /// in a target needs no Linear id beside it.
  pub(crate) fn reply_tracker_violations(&self, text: &str) -> anyhow::Result<Vec<TextViolation>> {
    let targets: Vec<Range<usize>> =
      markdown_links(text)?.into_iter().map(|link| link.target).collect();
    self.tracker_violations(line_blocks(text), &targets)
  }

  /// The internal ids of `blocks` that have no Linear id within the window. A block is `(offset, text)`, its byte offset
  /// in the reply or its index in a page; an internal id inside one of `excluded` (a reply's link targets) is not body text.
  pub(crate) fn tracker_violations<'a>(
    &self,
    blocks: impl IntoIterator<Item = (usize, &'a str)>,
    excluded: &[Range<usize>],
  ) -> anyhow::Result<Vec<TextViolation>> {
    let mut violations = Vec::new();
    for (offset, block) in blocks {
      let mut linear = Vec::new();
      for found in LINEAR_ID_RE.find_iter(block) {
        linear.push(found?.range());
      }
      let internal = self.internal_matches(block)?;
      for (range, snippet) in internal {
        let in_text = offset + range.start..offset + range.end;
        if is_inside(excluded, &in_text) {
          continue;
        }
        if !linear.iter().any(|linear| within_linear_window(block, &range, linear)) {
          violations.push(TextViolation::new(
            TRACKER_ID_NEARBY,
            snippet,
            Some(display_block(block)),
          ));
        }
      }
    }
    Ok(violations)
  }

  fn internal_matches(&self, text: &str) -> anyhow::Result<Vec<(Range<usize>, String)>> {
    let mut matches = BTreeSet::new();
    for pattern in &self.config.patterns {
      for found in pattern.compiled.find_iter(text) {
        let found = found?;
        matches.insert((found.start(), found.end()));
      }
    }
    Ok(
      matches
        .into_iter()
        .map(|(start, end)| ((start..end), text[start..end].to_string()))
        .collect(),
    )
  }

  pub(crate) fn reply_session_violations(&self, text: &str) -> anyhow::Result<Vec<TextViolation>> {
    let links = markdown_links(text)?;
    let fenced = fenced_code_ranges(text);
    let inline_code = inline_code_spans(text, &fenced);
    let mut violations = Vec::new();
    for matched in self.session_matches(text)? {
      if is_inside(&fenced, &matched.range)
        || is_url_or_path(text, &matched.range, &links)
        || inline_code.iter().any(|code| {
          code.content.start <= matched.range.start
            && matched.range.end <= code.content.end
            && text[code.content.clone()].trim() != matched.snippet
        })
      {
        continue;
      }
      if links.iter().any(|link| {
        link.label.start <= matched.range.start
          && matched.range.end <= link.label.end
          && session_target_matches(&link.target_text, &matched.full_id)
      }) {
        continue;
      }
      violations.push(TextViolation::new(SESSION_LINKED, matched.snippet, None));
    }
    Ok(violations)
  }

  pub(crate) fn page_session_violations(
    &self,
    page: &PageScan,
  ) -> anyhow::Result<Vec<TextViolation>> {
    let mut violations = Vec::new();
    for text in &page.text {
      if text.in_pre {
        continue;
      }
      for matched in self.session_matches(&text.text)? {
        if is_url_or_path(&text.text, &matched.range, &[]) {
          continue;
        }
        if text
          .anchor_href
          .as_deref()
          .is_some_and(|href| session_target_matches(href, &matched.full_id))
        {
          continue;
        }
        violations.push(TextViolation::new(
          SESSION_LINKED,
          matched.snippet,
          violation_block(page, text.block, &text.text),
        ));
      }
    }
    for code in &page.code {
      if code.in_pre || code.text.trim().is_empty() {
        continue;
      }
      for matched in self.session_matches(&code.text)? {
        if code.text.trim() != matched.snippet || is_url_or_path(&code.text, &matched.range, &[]) {
          continue;
        }
        if code
          .anchor_href
          .as_deref()
          .is_some_and(|href| session_target_matches(href, &matched.full_id))
        {
          continue;
        }
        violations.push(TextViolation::new(
          SESSION_LINKED,
          matched.snippet,
          violation_block(page, code.block, &code.text),
        ));
      }
    }
    Ok(violations)
  }

  pub(crate) fn reply_link_violations(&self, text: &str) -> anyhow::Result<Vec<TextViolation>> {
    let targets = file_urls::scan_link_targets(text);
    let fenced = fenced_code_ranges(text);
    let inline_code = inline_code_spans(text, &fenced);
    let mut violations = Vec::new();
    for target in targets {
      if is_inside(&fenced, &target.span)
        || inline_code.iter().any(|code| {
          let closing_delimiters =
            text.as_bytes()[code.content.end..].iter().take_while(|byte| **byte == b'`').count();
          code.content.start <= target.span.start
            && target.span.end <= code.content.end + closing_delimiters
        })
      {
        continue;
      }
      if check_page_link(Some(&target.target)).is_err() {
        violations.push(TextViolation::new(
          LINK_RENDERABLE,
          target.target,
          Some(display_block(line_for_span(text, &target.span))),
        ));
      }
    }
    Ok(violations)
  }

  pub(crate) fn page_link_violations(&self, page: &PageScan) -> anyhow::Result<Vec<TextViolation>> {
    let mut violations = Vec::new();
    for link in &page.links {
      // A same-page link names a target id that the page holds; a dangling or bare `#` link still fails.
      if link
        .href
        .strip_prefix('#')
        .is_some_and(|target| !target.is_empty() && page.ids.contains(target))
      {
        continue;
      }
      if check_page_link(Some(&link.href)).is_err() {
        violations.push(TextViolation::new(
          LINK_RENDERABLE,
          link.href.clone(),
          violation_block(page, link.block, &link.label),
        ));
      }
    }
    Ok(violations)
  }

  /// The fixed rule terms that stand in the page's prose: every text run outside preformatted text and a verbatim
  /// requester quote. Code elements land in `page.code`, so `page.text` already skips `<code>` and `<pre>`.
  pub(crate) fn page_vocabulary_violations(
    &self,
    page: &PageScan,
  ) -> anyhow::Result<Vec<TextViolation>> {
    let mut violations = Vec::new();
    for text in &page.text {
      if text.in_pre || text.asked {
        continue;
      }
      for &term in RULE_DEFINED_TERMS {
        let mut cursor = 0;
        while let Some(index) = text.text[cursor..].find(term) {
          let start = cursor + index;
          cursor = start + term.len();
          violations.push(TextViolation::new(
            VOCABULARY_RULE_TERM,
            term.to_string(),
            violation_block(page, text.block, &text.text),
          ));
        }
      }
    }
    Ok(violations)
  }

  /// The em-dash runs of the page's prose, outside preformatted text, a verbatim requester quote and a URL or path.
  pub(crate) fn page_prose_dash_violations(
    &self,
    page: &PageScan,
  ) -> anyhow::Result<Vec<TextViolation>> {
    let mut violations = Vec::new();
    for text in &page.text {
      if text.in_pre || text.asked {
        continue;
      }
      for run in em_dash_runs(&text.text) {
        if is_url_or_path(&text.text, &run, &[]) {
          continue;
        }
        violations.push(TextViolation::new(
          PROSE_DASH,
          text.text[run.clone()].to_string(),
          violation_block(page, text.block, &text.text),
        ));
      }
    }
    Ok(violations)
  }

  fn session_matches(&self, text: &str) -> anyhow::Result<Vec<SessionMatch>> {
    let mut matches = Vec::new();
    for captures in SESSION_ID_RE.captures_iter(text) {
      let captures = captures?;
      let id = captures
        .name("full")
        .or_else(|| captures.name("short"))
        .expect("the pattern captures one id");
      let Some(full_id) = self.sessions.resolve(id.as_str(), captures.name("full").is_some())
      else {
        continue;
      };
      matches.push(SessionMatch {
        range: id.range(),
        snippet: id.as_str().to_string(),
        full_id: full_id.to_string(),
      });
    }
    Ok(matches)
  }

  pub(crate) fn reply_commit_violations(&self, text: &str) -> anyhow::Result<Vec<TextViolation>> {
    let links = markdown_links(text)?;
    let fenced = fenced_code_ranges(text);
    let inline_code = inline_code_spans(text, &fenced);
    let session_matches = self.session_matches(text)?;
    let mut violations = Vec::new();
    for captures in COMMIT_HASH_RE.captures_iter(text) {
      let captures = captures?;
      let matched = captures.name("hash").expect("the pattern captures hash");
      let s = matched.as_str();
      if !s.chars().any(|c| c.is_ascii_digit()) || !s.chars().any(|c| c.is_ascii_alphabetic()) {
        continue;
      }
      let range = matched.range();
      let before = text[..range.start].chars().next_back();
      let after = text[range.end..].chars().next();
      if before == Some('-') || after == Some('-') {
        continue;
      }
      if session_matches.iter().any(|sm| sm.range == range) {
        continue;
      }
      if is_inside(&fenced, &range) || is_url_or_path(text, &range, &links) {
        continue;
      }
      if inline_code.iter().any(|code| {
        code.content.start <= range.start
          && range.end <= code.content.end
          && text[code.content.clone()].trim() != s
      }) {
        continue;
      }
      if let Some(link) =
        links.iter().find(|link| link.label.start <= range.start && range.end <= link.label.end)
      {
        let label = &text[link.label.clone()];
        let label_stripped = label.trim().trim_matches('`').trim();
        if label_stripped != s && label.chars().any(|c| c.is_alphabetic() && !c.is_ascii_hexdigit())
        {
          continue;
        }
      }
      violations.push(TextViolation::new(COMMIT_NAMED, s.to_string(), None));
    }
    Ok(violations)
  }

  /// The fixed rule terms that stand in the reply outside fenced code.
  pub(crate) fn reply_vocabulary_violations(
    &self,
    text: &str,
  ) -> anyhow::Result<Vec<TextViolation>> {
    let fenced = fenced_code_ranges(text);
    let mut violations = Vec::new();
    for &term in RULE_DEFINED_TERMS {
      let mut cursor = 0;
      while let Some(index) = text[cursor..].find(term) {
        let start = cursor + index;
        let end = start + term.len();
        cursor = end;
        let range = start..end;
        if is_inside(&fenced, &range) {
          continue;
        }
        violations.push(TextViolation::new(VOCABULARY_RULE_TERM, term.to_string(), None));
      }
    }
    Ok(violations)
  }

  /// The em-dash runs of the reply outside fenced and inline code, link targets, URLs and blockquote lines: a `>`
  /// line quotes the user, so its dashes are the user's own punctuation, not the reply's prose.
  pub(crate) fn reply_prose_dash_violations(
    &self,
    text: &str,
  ) -> anyhow::Result<Vec<TextViolation>> {
    let fenced = fenced_code_ranges(text);
    let inline = inline_code_spans(text, &fenced);
    let links = markdown_links(text)?;
    let exempt: Vec<Range<usize>> = fenced
      .iter()
      .cloned()
      .chain(inline.iter().map(|code| code.content.clone()))
      .chain(links.iter().map(|link| link.target.clone()))
      .collect();
    let mut violations = Vec::new();
    for (offset, line) in line_blocks(text) {
      if line.trim_start().starts_with('>') {
        continue;
      }
      for run in em_dash_runs(line) {
        let span = offset + run.start..offset + run.end;
        if is_inside(&exempt, &span) || is_url_or_path(line, &run, &[]) {
          continue;
        }
        violations.push(TextViolation::new(
          PROSE_DASH,
          line[run].to_string(),
          Some(display_block(line)),
        ));
      }
    }
    Ok(violations)
  }
}

/// The violation's reported block: the text of the block that holds it, or the display form of `fallback`.
fn violation_block(page: &PageScan, block: Option<usize>, fallback: &str) -> Option<String> {
  block.map(|index| display_block(&page.blocks[index])).or_else(|| Some(display_block(fallback)))
}
