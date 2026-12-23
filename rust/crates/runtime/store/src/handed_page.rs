//! Which reply text hands the user a page or document: a file-server link, a Feishu or Lark document, or a Google Docs
//! document. The task fold records it, and the CLI's lost-response readback reads it with the same rule.

use charliebot_compat::file_urls::FILE_SERVER_ROOT_URL;

const FEISHU_DOMAINS: [&str; 3] = ["feishu.cn", "larksuite.com", "larkoffice.com"];
const FEISHU_DOCUMENT_KINDS: [&str; 9] =
  ["docx", "docs", "doc", "wiki", "sheets", "base", "slides", "mindnotes", "file"];

/// Whether `text` links a page or document.
pub fn links_page(text: &str) -> bool {
  text.contains(FILE_SERVER_ROOT_URL)
    || text.contains("docs.google.com/document/")
    || text.split("://").skip(1).any(is_feishu_document)
}

/// Whether the text after a `://` names a Feishu or Lark document.
fn is_feishu_document(rest: &str) -> bool {
  let Some((host, path)) = rest.split_once('/') else { return false };
  let feishu = FEISHU_DOMAINS.iter().any(|domain| {
    host.strip_suffix(domain).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'))
  });
  feishu && path.split_once('/').is_some_and(|(kind, _)| FEISHU_DOCUMENT_KINDS.contains(&kind))
}

#[cfg(test)]
mod tests {
  use super::links_page;

  #[test]
  fn only_page_and_document_links_hand_over_a_page() {
    for text in [
      "[page](https://host.example/absolute_filepath/home/u/page.html)",
      "see https://team.feishu.cn/docx/AbC123",
      "see https://team.larksuite.com/wiki/AbC123",
      "see https://docs.google.com/document/d/AbC123/edit",
    ] {
      assert!(links_page(text), "{text}");
    }
    for text in [
      "done",
      "https://github.com/o/r/pull/1",
      "https://open.feishu.cn/open-apis/im/v1/messages",
      "https://notfeishu.cn/docx/AbC123",
      "https://docs.google.com/spreadsheets/d/AbC123",
    ] {
      assert!(!links_page(text), "{text}");
    }
  }
}
