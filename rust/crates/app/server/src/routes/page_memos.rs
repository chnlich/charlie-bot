//! The finished bodies of the pages and the memo that serves a repeat of one.
//!
//! A page's body is its rendered template with the sidebar text and, on the chat page, the session bootstrap
//! substituted in. The chat page's sidebar text runs to about nine megabytes for a full home, and the events
//! viewer's document carries its stylesheet, so a body is far larger than the template it came from. Rendering
//! and deflating it again on every request costs the copy, the substitution and the deflate each time, so the
//! memo serves the body it already built.
//!
//! The chat page changes with the sidebar and bootstrap texts, so brotli compresses it at the fast quality. The
//! start-up step also compresses the shared scripts at a higher quality, outside the memo's lock ([`build_brotli_tail`]).
//! From then on a brotli request compresses only the bytes before those scripts. No request pays the higher
//! quality, and no request can replace that form. A page without live texts uses the memo quality.
//!
//! The rendered template is part of the key: a template, page part or template directory edited on disk renders
//! different bytes and never matches. The chat page's two large texts compare by identity, and an entry keeps
//! their `Arc`s alive, so an address an entry holds is never handed to a different text.

use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use bytes::Bytes;
use charliebot_compat::brotli_form;
use charliebot_compat::compression::{
  BrotliTail, CompressedEncoding, PageTail, ResponseEncoding, coded_entity_tag, entity_tag,
  gzip_memoized_body, zstd_data_memo_body,
};
use charliebot_compat::responses::Failure;
use charliebot_services::templating;
use charliebot_session_api::page_phases::PagePhases;

use crate::gzip;

/// The number of finished bodies one page keeps: the body it served most recently, and the ones before it that the
/// reader comes back to. A reader who moves between two sessions reopens a body the page built a moment ago, and a
/// single slot would rebuild it on every switch.
pub(super) const PAGE_BODY_MEMO_ENTRIES_PER_PAGE: usize = 4;

/// The finished bodies of the pages, up to `PAGE_BODY_MEMO_ENTRIES_PER_PAGE` of each, every body kept while its
/// rendered template and its own texts still hold their value.
#[derive(Default)]
pub(super) struct PageBodyMemo {
  entries: Vec<PageBodyEntry>,
  /// The gzip and zstd forms of each page's static tail, one entry per page, kept while the tail's bytes hold.
  tails: Vec<PageTailEntry>,
  /// The brotli form of the chat page's tail, which [`build_brotli_tail`] alone writes.
  brotli_tail: Option<BrotliTail>,
  #[cfg(test)]
  builds: usize,
}

struct PageBodyEntry {
  name: &'static str,
  template_html: Arc<String>,
  sidebar_text: Option<Arc<String>>,
  bootstrap_text: Option<Arc<String>>,
  body: Bytes,
  /// The identity body's entity tag, hashed once when the body is built.
  tag: String,
  /// The bytes this body ends with in common with the page's last body: the tail a page keeps compressed once.
  tail: Bytes,
  gzip: Option<Bytes>,
  zstd: Option<Bytes>,
  brotli: Option<Bytes>,
}

struct PageTailEntry {
  name: &'static str,
  tail: PageTail,
}

/// The encoding a page body travels in: the shared response-encoding negotiation.
pub(super) type PageEncoding = ResponseEncoding;

/// A page body's compressed form, its coding, and the form's entity tag: the identity body's tag with the coding's
/// name.
#[derive(Clone)]
pub(super) struct PageCompressed {
  pub(super) encoding: CompressedEncoding,
  pub(super) bytes: Bytes,
  pub(super) tag: String,
}

/// The shortest tail worth keeping compressed: a smaller one saves less deflate than the memo costs to compare.
const PAGE_TAIL_MINIMUM: usize = 16 * 1024;

/// The start of a script element, where a page's tail starts.
const SCRIPT_TAG: &[u8] = b"<script";

/// The tail `body` shares with the page's last body: the bytes it ends with that the last body ended with too.
///
/// A page places every value that changes with the request before its scripts and its trailing markup, so the bytes
/// after the last of them are the same in every body the page serves. Two bodies can also share some of those values,
/// so their longest shared suffix can start at a different byte for each pair. The tail therefore starts at the first
/// script tag in that suffix, when it holds one: a tail that moves with the pair misses the compressed form the memo
/// keeps. A run shorter than [`PAGE_TAIL_MINIMUM`] is no tail at all. The memo's kept tail answers first, because a
/// request that repeats a page's round takes it without a scan.
fn page_tail(
  name: &'static str,
  body: &Bytes,
  previous: Option<&Bytes>,
  tails: &[PageTailEntry],
) -> Bytes {
  if let Some(entry) = tails.iter().find(|entry| entry.name == name)
    && body.ends_with(entry.tail.bytes())
  {
    return body.slice(body.len() - entry.tail.len()..);
  }
  let Some(previous) = previous else { return Bytes::new() };
  let shared = &body[body.len() - common_suffix_len(previous, body)..];
  let script = shared.windows(SCRIPT_TAG.len()).position(|window| window == SCRIPT_TAG);
  let len = shared.len() - script.unwrap_or(0);
  if len < PAGE_TAIL_MINIMUM { Bytes::new() } else { body.slice(body.len() - len..) }
}

/// The length of the longest suffix `new` shares with `last`, at most the shorter body's length.
fn common_suffix_len(last: &[u8], new: &[u8]) -> usize {
  let max = last.len().min(new.len());
  let (mut low, mut high) = (0, max);
  while low < high {
    let middle = low + (high - low).div_ceil(2);
    if new[new.len() - middle..] == last[last.len() - middle..] {
      low = middle;
    } else {
      high = middle - 1;
    }
  }
  low
}

/// The compressed form of `body`, whose kept tail is `tail`.
///
/// Until two bodies share a tail, the page compresses whole. Once they do, gzip and zstd reuse the compressed tail
/// across sessions. A brotli chat page joins `brotli_tail` when it ends with it, whatever `tail` is.
fn compressed_page(
  name: &'static str,
  body: &Bytes,
  tail: &Bytes,
  live_text: bool,
  encoding: PageEncoding,
  tails: &mut Vec<PageTailEntry>,
  brotli_tail: Option<&BrotliTail>,
) -> Bytes {
  if encoding == PageEncoding::Brotli && live_text {
    let joined = brotli_tail.and_then(|form| form.join(body));
    return Bytes::from(joined.unwrap_or_else(|| brotli_form::fast_body(body)));
  }
  if tail.is_empty() || encoding == PageEncoding::Brotli {
    return Bytes::from(match encoding {
      PageEncoding::Gzip => gzip_memoized_body(body),
      PageEncoding::Zstd => zstd_data_memo_body(body),
      PageEncoding::Brotli => brotli_form::memo_body(body),
      PageEncoding::Identity => unreachable!("an identity page body travels whole"),
    });
  }
  let held = tails.iter().position(|entry| entry.name == name && entry.tail.holds(tail));
  let index = held.unwrap_or_else(|| {
    tails.retain(|entry| entry.name != name);
    tails.push(PageTailEntry { name, tail: PageTail::new(tail) });
    tails.len() - 1
  });
  let head = &body[..body.len() - tail.len()];
  let forms = &mut tails[index].tail;
  Bytes::from(match encoding {
    PageEncoding::Gzip => forms.gzip(head),
    PageEncoding::Zstd => forms.zstd(head),
    PageEncoding::Brotli => unreachable!("a brotli body has returned above"),
    PageEncoding::Identity => unreachable!("an identity page body travels whole"),
  })
}

/// Whether an optional substituted text still holds its value: both absent, or the same `Arc`.
fn same_text(held: Option<&Arc<String>>, current: Option<&Arc<String>>) -> bool {
  match (held, current) {
    (Some(held), Some(current)) => Arc::ptr_eq(held, current),
    (None, None) => true,
    _ => false,
  }
}

impl PageBodyMemo {
  /// The finished page body, from the memo when every input still holds its value, recording the memo state and the
  /// substitution, build and compression laps into `phases`.
  #[allow(clippy::too_many_arguments)]
  pub(super) fn body(
    &mut self,
    name: &'static str,
    template_html: &Arc<String>,
    substitutions: &[(&str, &str)],
    sidebar_text: Option<&Arc<String>>,
    bootstrap_text: Option<&Arc<String>>,
    encoding: PageEncoding,
    mut phases: Option<&mut PagePhases>,
  ) -> Result<(Bytes, Option<PageCompressed>), Failure> {
    let held = self.entries.iter().position(|entry| {
      entry.name == name
        && (Arc::ptr_eq(&entry.template_html, template_html)
          || entry.template_html.as_str() == template_html.as_str())
        && same_text(entry.sidebar_text.as_ref(), sidebar_text)
        && same_text(entry.bootstrap_text.as_ref(), bootstrap_text)
    });
    let index = match held {
      Some(index) => {
        PagePhases::note(phases.as_deref_mut(), |p| p.page_body_hit = Some(true));
        // A body served again is this page's most recent entry, so an eviction takes the body it served longest ago.
        let entry = self.entries.remove(index);
        self.entries.push(entry);
        self.entries.len() - 1
      }
      None => {
        PagePhases::note(phases.as_deref_mut(), |p| p.page_body_hit = Some(false));
        let build_started = Instant::now();
        let substitution_started = Instant::now();
        let html = templating::substitute_placeholders(
          name,
          template_html.as_str().to_string(),
          substitutions,
        );
        PagePhases::record_lap(phases.as_deref_mut(), substitution_started, |p| {
          &mut p.substitution_ms
        });
        let html = html.map_err(|error| Failure::new(error.kind(), error.to_string()))?;
        let body = Bytes::from(html);
        let tag = entity_tag(&body);
        let previous =
          self.entries.iter().find(|entry| entry.name == name).map(|entry| &entry.body);
        let tail = page_tail(name, &body, previous, &self.tails);
        let entry = PageBodyEntry {
          name,
          template_html: Arc::clone(template_html),
          sidebar_text: sidebar_text.cloned(),
          bootstrap_text: bootstrap_text.cloned(),
          body,
          tag,
          tail,
          gzip: None,
          zstd: None,
          brotli: None,
        };
        self.entries.push(entry);
        #[cfg(test)]
        {
          self.builds += 1;
        }
        let mut index = self.entries.len() - 1;
        // The page's least recently served body goes once the page holds one past its limit.
        let mut held_bodies = self.entries.iter().filter(|entry| entry.name == name).count();
        while held_bodies > PAGE_BODY_MEMO_ENTRIES_PER_PAGE {
          let oldest = self
            .entries
            .iter()
            .position(|entry| entry.name == name)
            .expect("the page holds a body");
          self.entries.remove(oldest);
          if oldest < index {
            index -= 1;
          }
          held_bodies -= 1;
        }
        PagePhases::record_lap(phases.as_deref_mut(), build_started, |p| &mut p.page_body_build_ms);
        index
      }
    };
    let PageBodyMemo { entries, tails, brotli_tail, .. } = self;
    let entry = entries.get_mut(index).expect("the page body entry matched or was built");
    let body = entry.body.clone();
    let tail = entry.tail.clone();
    let compressed = if let Some(coding) = encoding.compressed()
      && body.len() >= gzip::MINIMUM_SIZE
    {
      let tag = coded_entity_tag(&entry.tag, coding);
      let slot = match encoding {
        PageEncoding::Gzip => &mut entry.gzip,
        PageEncoding::Zstd => &mut entry.zstd,
        PageEncoding::Brotli => &mut entry.brotli,
        PageEncoding::Identity => unreachable!("an identity page body travels whole"),
      };
      let fresh = slot.is_none();
      let live_text = entry.sidebar_text.is_some() || entry.bootstrap_text.is_some();
      let compress_started = Instant::now();
      let bytes = slot
        .get_or_insert_with(|| {
          compressed_page(name, &body, &tail, live_text, encoding, tails, brotli_tail.as_ref())
        })
        .clone();
      if fresh {
        PagePhases::record_lap(phases, compress_started, |p| &mut p.compression_ms);
      }
      Some(PageCompressed { encoding: coding, bytes, tag })
    } else {
      None
    };
    Ok((body, compressed))
  }
}

static PAGE_BODY_MEMO: LazyLock<Mutex<PageBodyMemo>> =
  LazyLock::new(|| Mutex::new(PageBodyMemo::default()));

/// Compresses the tail that two bodies of a page share in the brotli form, when they share one, and keeps it for the
/// requests that follow. It reads neither the memo's bodies nor its kept tails: a request for a page with another ending
/// can change both at any time. The compression takes hundreds of milliseconds and runs without the memo's lock, so a
/// page opened meanwhile does not wait for it.
pub(super) fn build_brotli_tail(name: &'static str, first: &Bytes, second: &Bytes) {
  let tail = page_tail(name, second, Some(first), &[]);
  if tail.is_empty() {
    return;
  }
  let built = BrotliTail::new(&tail);
  PAGE_BODY_MEMO.lock().expect("the page body memo mutex is not poisoned").brotli_tail =
    Some(built);
}

/// The negotiated response coding's name, spelled as the `Content-Encoding` header spells it.
pub(super) fn encoding_name(encoding: PageEncoding) -> &'static str {
  match encoding {
    PageEncoding::Identity => "identity",
    PageEncoding::Gzip => "gzip",
    PageEncoding::Zstd => "zstd",
    PageEncoding::Brotli => "br",
  }
}

/// The finished body of a page, with its compressed form when the client asked for one, recording the memo wait
/// into `phases`.
pub(super) fn page_body(
  name: &'static str,
  template_html: &Arc<String>,
  substitutions: &[(&str, &str)],
  sidebar_text: Option<&Arc<String>>,
  bootstrap_text: Option<&Arc<String>>,
  encoding: PageEncoding,
  mut phases: Option<&mut PagePhases>,
) -> Result<(Bytes, Option<PageCompressed>), Failure> {
  let wait_started = Instant::now();
  let mut memo = PAGE_BODY_MEMO.lock().expect("the page body memo mutex is not poisoned");
  PagePhases::record_lap(phases.as_deref_mut(), wait_started, |p| &mut p.page_body_memo_wait_ms);
  memo.body(name, template_html, substitutions, sidebar_text, bootstrap_text, encoding, phases)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::routes::pages::tests::gunzip;
  use crate::routes::pages::{INITIAL_SESSIONS_PLACEHOLDER, SESSION_BOOTSTRAP_PLACEHOLDER};

  /// A chat page template carrying both placeholders, so the memo's substitution path runs.
  fn index_template() -> String {
    format!(
      "const INITIAL_SESSIONS = {INITIAL_SESSIONS_PLACEHOLDER}; const SESSION_BOOTSTRAP = {SESSION_BOOTSTRAP_PLACEHOLDER};"
    )
  }

  /// A chat page template whose static scripts carry more than [`PAGE_TAIL_MINIMUM`], as the served page's do.
  fn tailed_index_template() -> String {
    format!("{}<script>{}</script>", index_template(), "const tail = 1;".repeat(1600))
  }

  fn substitutions<'a>(sidebar: &'a str, bootstrap: &'a str) -> Vec<(&'static str, &'a str)> {
    vec![(INITIAL_SESSIONS_PLACEHOLDER, sidebar), (SESSION_BOOTSTRAP_PLACEHOLDER, bootstrap)]
  }

  #[test]
  fn a_repeat_page_body_is_served_from_the_memo_until_an_input_changes() {
    let mut memo = PageBodyMemo::default();
    let sidebar = Arc::new("x".repeat(4096));
    let bootstrap = Arc::new("{\"messages\":[]}".to_string());
    let template = Arc::new(index_template());
    let (first, gzip) = memo
      .body(
        "index.html",
        &template,
        &substitutions(sidebar.as_str(), bootstrap.as_str()),
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Gzip,
        None,
      )
      .unwrap();
    let gzip = gzip.expect("a gzip client gets a compressed body");
    assert_eq!(gunzip(&gzip.bytes), String::from_utf8(first.to_vec()).unwrap());
    let (again, again_gzip) = memo
      .body(
        "index.html",
        &template,
        &substitutions(sidebar.as_str(), bootstrap.as_str()),
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Gzip,
        None,
      )
      .unwrap();
    assert_eq!(again.as_ptr(), first.as_ptr(), "a repeat request serves the body the memo kept");
    assert_eq!(again_gzip.expect("the compressed body was kept").bytes, gzip.bytes);

    let new_bootstrap = Arc::new("{\"messages\":[1]}".to_string());
    let (rebuilt, _) = memo
      .body(
        "index.html",
        &template,
        &substitutions(sidebar.as_str(), new_bootstrap.as_str()),
        Some(&sidebar),
        Some(&new_bootstrap),
        PageEncoding::Identity,
        None,
      )
      .unwrap();
    assert!(rebuilt.ends_with(b"{\"messages\":[1]};"), "a new bootstrap text rebuilds the body");
  }

  #[test]
  fn a_brotli_chat_page_without_a_shared_tail_takes_the_fast_quality() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(index_template());
    // Rows that differ from each other: on a body of one repeated byte the two qualities can give the same stream.
    let rows: String = (0..400u64)
      .map(|row| format!("[{row},\"{:016x}\"],", row.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
      .collect();
    let sidebar = Arc::new(format!("[{rows}null]"));
    let bootstrap = Arc::new("{\"messages\":[]}".to_string());
    let (body, compressed) = memo
      .body(
        "index.html",
        &template,
        &substitutions(sidebar.as_str(), bootstrap.as_str()),
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Brotli,
        None,
      )
      .unwrap();
    let served = compressed.expect("a brotli client gets a compressed body").bytes;
    assert_eq!(served.as_ref(), brotli_form::fast_body(&body).as_slice());
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut served.as_ref(), &mut decoded).expect("the brotli body decodes");
    assert_eq!(decoded, body.to_vec());
  }

  #[test]
  fn every_session_of_a_page_serves_its_one_static_tail_form() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(tailed_index_template());
    let sidebar = Arc::new("x".repeat(4096));
    for bootstrap_text in ["{\"messages\":[]}", "{\"messages\":[1,2,3]}"] {
      let bootstrap = Arc::new(bootstrap_text.to_string());
      let (body, compressed) = memo
        .body(
          "index.html",
          &template,
          &substitutions(sidebar.as_str(), bootstrap.as_str()),
          Some(&sidebar),
          Some(&bootstrap),
          PageEncoding::Gzip,
          None,
        )
        .unwrap();
      let body = String::from_utf8(body.to_vec()).unwrap();
      assert!(body.ends_with("</script>"), "the body carries the template's tail");
      let gzip = compressed.expect("a gzip client gets a compressed body");
      assert_eq!(gunzip(&gzip.bytes), body);
    }
    assert_eq!(memo.tails.len(), 1, "both bodies take the same tail form, built once");
    let tail = memo.tails[0].tail.bytes();
    assert!(
      tail.len() >= PAGE_TAIL_MINIMUM
        && tail.starts_with(SCRIPT_TAG)
        && tail.ends_with(b"</script>"),
      "the kept tail is the template's scripts, without the values two bodies happen to share before them"
    );

    let bootstrap = Arc::new("{\"messages\":[1,2,3]}".to_string());
    let mut page = |encoding| {
      memo
        .body(
          "index.html",
          &template,
          &substitutions(sidebar.as_str(), bootstrap.as_str()),
          Some(&sidebar),
          Some(&bootstrap),
          encoding,
          None,
        )
        .unwrap()
    };
    let (body, _) = page(PageEncoding::Identity);
    let (_, compressed) = page(PageEncoding::Zstd);
    let stream = compressed.expect("a zstd client gets a compressed body").bytes;
    let decoded = zstd::decode_all(stream.as_ref()).expect("a zstd page body decodes");
    assert_eq!(decoded, body.to_vec(), "the two zstd frames decode to the head and the tail");

    let (_, compressed) = page(PageEncoding::Brotli);
    let fast = compressed.expect("a brotli client gets a compressed body").bytes;
    assert_eq!(fast.as_ref(), brotli_form::fast_body(&body), "no brotli tail is ready yet");
    memo.brotli_tail = Some(BrotliTail::new(memo.tails[0].tail.bytes()));
    let later = Arc::new("{\"messages\":[1,2,3,4]}".to_string());
    let (body, compressed) = memo
      .body(
        "index.html",
        &template,
        &substitutions(sidebar.as_str(), later.as_str()),
        Some(&sidebar),
        Some(&later),
        PageEncoding::Brotli,
        None,
      )
      .unwrap();
    let stream = compressed.expect("a brotli client gets a compressed body").bytes;
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut stream.as_ref(), &mut decoded).expect("a brotli page decodes");
    assert_eq!(decoded, body.as_ref());
    assert_ne!(stream.as_ref(), brotli_form::fast_body(&body), "the body joins the ready tail");
  }

  #[test]
  fn a_page_with_another_ending_leaves_the_brotli_tail_in_place() {
    // The global memo, under a name no other test renders.
    let name = "another_ending.html";
    let script = |line: &str| format!("<script>{}</script>", line.repeat(1600));
    let ending = script("const tail = 1;");
    let template = Arc::new(format!("{}{}{ending}", index_template(), script("const head = 1;")));
    let sidebar = Arc::new("x".repeat(4096));
    let page = |template: &Arc<String>, message: &str, encoding| {
      let bootstrap = Arc::new(format!("[{message}]"));
      let values = substitutions(&sidebar, &bootstrap);
      let (body, compressed) =
        page_body(name, template, &values, Some(&sidebar), Some(&bootstrap), encoding, None)
          .unwrap();
      (body, compressed.expect("a compressing client gets a compressed body").bytes)
    };
    let other = Arc::new(format!("<p>no session</p>{}{ending}", index_template()));
    let (first, _) = page(&template, "1", PageEncoding::Brotli);
    let (second, _) = page(&template, "2", PageEncoding::Brotli);
    // Before the build reads its two bodies, and again after it, a request brings in the other ending.
    page(&other, "3", PageEncoding::Gzip);
    build_brotli_tail(name, &first, &second);
    page(&other, "5", PageEncoding::Gzip);

    let (body, stream) = page(&template, "4", PageEncoding::Brotli);
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut stream.as_ref(), &mut decoded).expect("a brotli page decodes");
    assert_eq!(decoded, body.as_ref());
    assert_ne!(
      stream.as_ref(),
      brotli_form::fast_body(&body),
      "the body still joins the ready tail"
    );
  }

  #[test]
  fn a_reader_switching_between_two_sessions_serves_each_kept_body() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(index_template());
    let sidebar = Arc::new("x".repeat(4096));
    let a = Arc::new("{\"messages\":[\"a\"]}".to_string());
    let b = Arc::new("{\"messages\":[\"b\"]}".to_string());
    let open = |memo: &mut PageBodyMemo, bootstrap: &Arc<String>| {
      memo
        .body(
          "index.html",
          &template,
          &substitutions(sidebar.as_str(), bootstrap.as_str()),
          Some(&sidebar),
          Some(bootstrap),
          PageEncoding::Identity,
          None,
        )
        .unwrap()
        .0
    };
    let first_a = open(&mut memo, &a);
    let first_b = open(&mut memo, &b);
    let again_a = open(&mut memo, &a);
    let again_b = open(&mut memo, &b);
    assert_eq!(
      again_a.as_ptr(),
      first_a.as_ptr(),
      "the session opened before is served from the memo"
    );
    assert_eq!(again_b.as_ptr(), first_b.as_ptr(), "and so is the one opened after it");
    assert_eq!(memo.builds, 2, "each session's body is built once");
  }

  #[test]
  fn a_page_keeps_its_newest_bodies_and_rebuilds_the_one_it_dropped() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(index_template());
    let sidebar = Arc::new("x".repeat(4096));
    let bootstraps: Vec<Arc<String>> = (0..=PAGE_BODY_MEMO_ENTRIES_PER_PAGE)
      .map(|at| Arc::new(format!("{{\"messages\":[{at}]}}")))
      .collect();
    let open = |memo: &mut PageBodyMemo, bootstrap: &Arc<String>| {
      memo
        .body(
          "index.html",
          &template,
          &substitutions(sidebar.as_str(), bootstrap.as_str()),
          Some(&sidebar),
          Some(bootstrap),
          PageEncoding::Identity,
          None,
        )
        .unwrap()
        .0
    };
    for bootstrap in &bootstraps {
      open(&mut memo, bootstrap);
    }
    assert_eq!(
      memo.builds,
      PAGE_BODY_MEMO_ENTRIES_PER_PAGE + 1,
      "each new session's body is built once"
    );
    open(&mut memo, &bootstraps[PAGE_BODY_MEMO_ENTRIES_PER_PAGE - 1]);
    assert_eq!(
      memo.builds,
      PAGE_BODY_MEMO_ENTRIES_PER_PAGE + 1,
      "the last bodies the page kept are still there"
    );
    open(&mut memo, &bootstraps[0]);
    assert_eq!(
      memo.builds,
      PAGE_BODY_MEMO_ENTRIES_PER_PAGE + 2,
      "the body the page dropped is built again"
    );
  }

  #[test]
  fn a_changed_template_rebuilds_the_page_body() {
    let mut memo = PageBodyMemo::default();
    let sidebar = Arc::new("[]".to_string());
    let bootstrap = Arc::new("null".to_string());
    let substitutions = substitutions(sidebar.as_str(), bootstrap.as_str());
    let (first, _) = memo
      .body(
        "index.html",
        &Arc::new(index_template()),
        &substitutions,
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Identity,
        None,
      )
      .unwrap();
    let edited = Arc::new(format!("{} // edited on disk", index_template()));
    let (second, _) = memo
      .body(
        "index.html",
        &edited,
        &substitutions,
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Identity,
        None,
      )
      .unwrap();
    assert_ne!(first, second, "a template edited on disk never matches the memo");
    assert!(second.ends_with(b"// edited on disk"));
  }

  #[test]
  fn each_page_keeps_its_own_body() {
    // A page's body is keyed by its name as well as its rendered template: rendering the home page between two
    // events viewer requests leaves the viewer's body in the memo, and a returning request serves it again.
    let mut memo = PageBodyMemo::default();
    let home_template: Arc<String> = Arc::new("<p>home</p>".to_string());
    let events_template: Arc<String> = Arc::new("<p>events</p>".to_string());
    let (home, _) = memo
      .body("home.html", &home_template, &[], None, None, PageEncoding::Identity, None)
      .unwrap();
    let (events, _) = memo
      .body("events_viewer.html", &events_template, &[], None, None, PageEncoding::Identity, None)
      .unwrap();
    let (home_again, _) = memo
      .body("home.html", &home_template, &[], None, None, PageEncoding::Identity, None)
      .unwrap();
    assert_eq!(
      home_again.as_ptr(),
      home.as_ptr(),
      "the home page keeps its body beside another page's"
    );
    assert_eq!(events, "<p>events</p>");
    let changed: Arc<String> = Arc::new("<p>other session</p>".to_string());
    let (events_changed, _) = memo
      .body("events_viewer.html", &changed, &[], None, None, PageEncoding::Identity, None)
      .unwrap();
    assert_eq!(
      events_changed, "<p>other session</p>",
      "a changed context rebuilds that page's body"
    );
  }

  /// The body memo times the deflate at its own site: a miss records `compression_ms` beside the build and
  /// substitution laps, a kept compressed form records none, and an identity body records none — so the event's
  /// compression field is the deflate's own cost, never folded into a build total.
  #[test]
  fn the_body_memo_attributes_compression_apart_from_the_page_build() {
    let mut memo = PageBodyMemo::default();
    let template = Arc::new(format!("{}{}", "padding ".repeat(400), index_template()));
    let sidebar = Arc::new("x".repeat(4096));
    let bootstrap = Arc::new("{\"messages\":[]}".to_string());
    let substitutions = substitutions(sidebar.as_str(), bootstrap.as_str());

    let mut phases = PagePhases::default();
    let (body, compressed) = memo
      .body(
        "index.html",
        &template,
        &substitutions,
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Gzip,
        Some(&mut phases),
      )
      .unwrap();
    let compressed = compressed.expect("a gzip client gets a compressed form");
    assert!(compressed.bytes.len() < body.len(), "the gzip form is the smaller one");
    assert_eq!(phases.page_body_hit, Some(false), "the first request builds the body");
    assert!(phases.page_body_build_ms.is_some(), "the miss builds the body");
    assert!(phases.substitution_ms.is_some(), "the miss substitutes the placeholders");
    assert!(phases.compression_ms.is_some(), "the deflate is timed at its own site");
    assert!(
      phases.index_build_ms.is_none() && phases.index_memo_hit.is_none(),
      "the body memo writes no outer-build field"
    );

    let mut hit_phases = PagePhases::default();
    let (_, again) = memo
      .body(
        "index.html",
        &template,
        &substitutions,
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Gzip,
        Some(&mut hit_phases),
      )
      .unwrap();
    assert_eq!(hit_phases.page_body_hit, Some(true), "a repeat request serves the kept body");
    assert!(hit_phases.page_body_build_ms.is_none(), "a hit builds nothing");
    assert!(hit_phases.substitution_ms.is_none(), "a hit substitutes nothing");
    assert!(hit_phases.compression_ms.is_none(), "a kept compressed form is not deflated again");
    assert_eq!(
      again.expect("the kept form serves").bytes,
      compressed.bytes,
      "the kept compressed form is the one the miss built"
    );

    let mut identity_phases = PagePhases::default();
    let (_, plain) = memo
      .body(
        "index.html",
        &template,
        &substitutions,
        Some(&sidebar),
        Some(&bootstrap),
        PageEncoding::Identity,
        Some(&mut identity_phases),
      )
      .unwrap();
    assert!(plain.is_none(), "an identity client gets no compressed form");
    assert!(identity_phases.compression_ms.is_none(), "an identity body deflates nothing");
  }
}
