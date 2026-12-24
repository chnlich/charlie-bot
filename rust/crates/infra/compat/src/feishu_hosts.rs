//! The Feishu and Lark hosts a link can name.

use std::sync::LazyLock;

use regex::Regex;

/// The domains of a Feishu or Lark host. The listener page's link pattern names the same set; the test below fails
/// when the two differ.
pub const FEISHU_DOMAINS: [&str; 3] = ["feishu.cn", "larksuite.com", "larkoffice.com"];

/// Whether `host`, a link's host with its optional `:port`, is a Feishu or Lark host: one of [`FEISHU_DOMAINS`] or a
/// subdomain of one, in any letter case. A host that only ends in the same letters, such as `notfeishu.cn`, is not.
pub fn is_feishu_host(host: &str) -> bool {
  FEISHU_HOST.is_match(host)
}

/// The host grammar the listener page's pattern states: `[a-z0-9-]` labels, the domains, an optional numeric port.
/// ASCII case and digits only, as the page's `/i` pattern reads them.
static FEISHU_HOST: LazyLock<Regex> = LazyLock::new(|| {
  let domains =
    FEISHU_DOMAINS.iter().map(|domain| domain.replace('.', "\\.")).collect::<Vec<_>>().join("|");
  Regex::new(&format!(r"(?i-u)^(?:[a-z0-9-]+\.)*(?:{domains})(?::\d+)?$")).expect("valid pattern")
});

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;
  use std::path::Path;

  use super::*;

  #[test]
  fn a_feishu_host_is_a_domain_or_subdomain_with_an_optional_port() {
    for host in [
      "feishu.cn",
      "larksuite.com",
      "larkoffice.com",
      "ws.feishu.cn",
      "a.b.larksuite.com",
      "FEISHU.CN",
      "feishu.cn:8080",
      "ws.larkoffice.com:443",
    ] {
      assert!(is_feishu_host(host), "{host}");
    }
    for host in [
      "",
      "notfeishu.cn",
      "notlarkoffice.com",
      "feishu.cn.example.com",
      "feishu.cn:",
      "feishu.cn:abc",
      "feishu.cn:80:90",
      "example.com",
    ] {
      assert!(!is_feishu_host(host), "{host}");
    }
  }

  /// The listener page's link preview names the same Feishu domains the Rust readers accept.
  #[test]
  fn the_listener_page_names_the_same_feishu_domains() {
    let page = Path::new(env!("CARGO_MANIFEST_DIR"))
      .join("../../../../web/features/chat_threads/templates/chat_threads/listener-ui.js");
    let source = std::fs::read_to_string(page).expect("the listener page script reads");
    let line = source
      .lines()
      .find(|line| line.contains("oc_") && line.contains("test(link)"))
      .expect("the listener page's Feishu link branch reads");
    let alternation = Regex::new(r"\(((?:[a-z0-9]+\\\.[a-z0-9]+)(?:\|[a-z0-9]+\\\.[a-z0-9]+)*)\)")
      .expect("valid pattern")
      .captures(line)
      .and_then(|captures| captures.get(1))
      .expect("the Feishu branch names its host domains")
      .as_str();
    let page_domains: BTreeSet<String> =
      alternation.split('|').map(|domain| domain.replace("\\.", ".")).collect();
    let rust_domains: BTreeSet<String> =
      FEISHU_DOMAINS.iter().map(|domain| domain.to_string()).collect();
    assert_eq!(page_domains, rust_domains);
  }
}
