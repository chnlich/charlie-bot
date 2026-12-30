//! `web/features/artifacts` holds the `publish:` config section and the artifact file view. It holds the session
//! plan registry with its routes and its four verbs `present`, `amend`, `approve` and `close`, and its sidebar
//! contribution. It holds the search of delivered pages behind the composer's page picker, and the `plan`,
//! `artifact check` and `artifact chart` subcommands.

#[macro_use(print, println, eprintln)]
extern crate charliebot_core;

mod api;
pub mod artifact_check;
mod artifact_view;
mod assertion_outcome;
mod assertion_run;
mod chart_html;
mod chart_stats;
mod chart_words;
mod claim_labels;
pub mod cli;
mod draft_card_check;
mod draft_card_page;
mod entry;
mod figure_scroll;
mod fork_ids;
mod fork_kind;
mod fork_question;
mod fork_resolved;
mod fork_resolved_shape;
mod headless_render;
mod height_report;
mod layout_probe;
mod log_back;
mod package;
mod page_answers;
mod page_ask;
mod page_layout;
mod page_search;
mod plan_close_verify;
pub mod plan_diff;
mod plan_paths;
mod plan_verbs;
pub mod plans;
mod renderer_owner;
mod requester_opening;
mod sequence_diff;
mod sidebar;
mod sitrep_check;
mod sitrep_one_place;
mod table_scroll;
mod taste_gate;
#[cfg(test)]
mod test_support;
mod tracking_issue;
mod user_view;
mod view_policy;
mod waiting_asks;

pub use entry::{close_renderer, register};
pub use package::PACKAGE;
