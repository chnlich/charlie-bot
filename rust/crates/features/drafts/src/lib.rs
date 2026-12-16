//! `web/features/drafts` holds the card of a message or publication in the operator's name and the send route. An
//! operator may send any registered draft; an agent run may send only a body starting with the shared auto-reply
//! prefix. The package also holds the per-draft send lock and the three session events (`draft_registered`,
//! `draft_sent`, `draft_failed`).
//!
//! A platform's target validation and sender live in that platform's own feature module and reach this package only
//! through the [`charliebot_services::draft::DraftPlatform`] trait. A new platform adds only its own module.

mod api;
mod card;
mod entry;
mod lock;
mod log;
mod turn_contribution;

pub use entry::register;

#[cfg(test)]
mod test_support;
