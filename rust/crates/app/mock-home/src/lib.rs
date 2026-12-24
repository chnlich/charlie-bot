//! The synthetic session home of the improve rounds. `generate` writes it, and `check` reads a served copy back against
//! the manifest that `generate` wrote beside it.
//!
//! The home holds one directory per session, with `metadata.json` and `data/chat_events.jsonl`, one `manifest.json`
//! beside the sessions, and the scheduled-task files of `.cron.d` (`cron`). The event-log sizes follow the production
//! shape in `session::SIZE_KNOTS`. Every sentence is
//! written for this crate, so no text comes from a real session. One seed gives the same bytes on every run, so the
//! servers under test load the same data.
//!
//! The task-tree shape (`task_tree`) adds the production startup's task tree to the same sessions, and `reset` returns
//! such a home to its generated state after a server start. `recovery_check` holds the startup lab recovery check's
//! sessions and digests. `replies` adds each manager session's web replies to its event log, in the live server's form.
//! `artifact_cards` adds the chat messages that link artifact pages, and writes the pages into their sessions.
//! `artifact_pages` builds each page from a genre template under `prompts/`, its prose filled by `page_fill`.
//! `plan_material` adds the plan registries of the selected manager sessions, written by the server's own writer.
//! `voice_recordings` adds the voice recording runs of the serve shape, in the layout the voice feature stores.
//! `usage_ledger` writes the usage ledger that a version 16 home holds, and the priced calls that a version 17 home
//! adds to it, through the usage feature's own writer, and a version 19 home leaves the unpriced model's calls out of
//! it. A trial copies the ledger into the last calendar week. `bubble_and_pending` adds the synthetic serve session,
//! with its artifact-comment bubble and open sudo request, that a version 18 serve home holds. A version 19 home adds
//! to it the artifact page that the bubble names, a synthetic Claude credential (`claude_credential`), and the
//! manifest's declared files and total (`declared_files`). `card_target` adds the serve session of a version 20 home
//! whose chat links draw as artifact cards. `thread_replies` adds the chat thread messages of a version 21 home, whose
//! replies carry Slack mention markers.

mod artifact_cards;
mod artifact_pages;
mod bubble_and_pending;
mod card_target;
pub mod check;
mod claude_credential;
mod constants;
mod cron;
mod declared_files;
mod disk_space;
mod event_bytes;
pub mod generate;
mod manifest;
mod options;
mod page_fill;
mod plan_material;
#[cfg(test)]
mod privacy;
pub mod recovery_check;
mod replies;
mod rng;
mod session;
pub mod task_tree;
mod text;
mod thread_replies;
pub mod usage_ledger;
mod voice_recordings;

pub use constants::{DATA_VERSION, DEFAULT_SEED, PRODUCTION_SESSIONS, SEARCH_WORDS, SearchWords};
pub use options::{DataVersion, Language, Shape};
