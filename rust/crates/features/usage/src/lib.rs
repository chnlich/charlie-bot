//! The usage crate: the quota panel, the usage ledger capture, the token usage page and the `backend_ids` startup
//! check. The home card stays registered.

#[macro_use(eprintln)]
extern crate charliebot_core;

mod acp_capture;
mod api;
mod backend_ids;
mod cache_write_1h_column;
mod calendar;
pub mod capture;
mod capture_cache;
mod capture_phases;
mod count;
mod curves;
mod curves_view;
mod entry;
mod ext_usage;
mod first_screen;
mod gemini_daily_alert;
mod initial_strip;
pub mod ledger;
mod ledger_calls;
mod list_usd;
mod ndjson;
mod page;
mod page_memo;
mod page_rows;
mod page_snapshot;
mod page_snapshot_service;
mod poller;
mod price_chunks;
mod quota_line;
mod quota_store;
mod rebuild;
mod record_id;
mod run_calls;
mod run_fields;
pub mod run_files;
mod run_parts;
pub mod run_split;
mod run_stamp;
mod sql;
#[cfg(test)]
mod test_support;
mod usd;
pub mod waste_scan;

pub use calendar::Week;
pub use capture::{capture_charliebot, capture_local, capture_usage, host_name};
pub use count::Count;
pub use entry::register;
pub use ledger::{LedgerAccount, LedgerRow, UsageLedger, default_ledger_path};
pub use rebuild::{RunRebuild, rebuild_run_records};

#[cfg(test)]
mod tests {
  use charliebot_services::RuntimeHooks;
  use charliebot_services::hooks::{Phase, TemplateGlobalScope};

  use super::*;

  #[test]
  fn register_mounts_the_routers_starts_the_service_lists_the_card_and_checks_the_ids() {
    let mut registry = RuntimeHooks::new();
    registry.install_package("features.usage", register).expect("the package registers");
    assert_eq!(registry.routers().len(), 2);
    let globals =
      registry.template_globals().map(|(name, global)| (name, global.scope)).collect::<Vec<_>>();
    assert_eq!(globals, [("ext_usage_initial", TemplateGlobalScope::Live)]);
    let services = registry.services_in(Phase::Ready);
    assert_eq!(
      services.iter().map(|service| service.name()).collect::<Vec<_>>(),
      ["ext_usage", "usage_page_snapshot"]
    );
    assert!(registry.services_in(Phase::Early).is_empty());
    let cards = registry.home_cards();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].url, "/token-usage");
    assert_eq!(
      registry.startup_checks().map(|(name, _)| name).collect::<Vec<_>>(),
      ["backend_ids"]
    );
  }
}
