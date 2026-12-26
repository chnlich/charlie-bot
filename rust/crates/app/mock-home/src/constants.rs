//! The synthetic home's constants: its data version, the production session count, the default seed and the search
//! words.

use crate::DataVersion;

/// The data version of the default `generate`. It names the mock home's directory,
/// `~/improve/mock-home/<version>/`, and changes with any change to the bytes that `generate` writes. Version 22, the
/// default, is version 17 with the serve fixture's Waiting on you item on the manager child of the fixture row instead
/// of the worker child. Apart from the two sessions' `metadata.json` and the manifest's `data_version`, a version 22
/// home's files equal those of version 17 written at the same output path. Version 19 is
/// selectable and is not the default: it copies version 18 and changes the files it declares (`declared_files`): the
/// usage ledger without the calls of the model with no list price, a synthetic Claude credential at the root, and the
/// artifact page that the fixture session's bubble names. It also names `UNHOSTED_HOME_ROOT` as its final home in its
/// artifact links and run records, so the session files that held the output path (`metadata.json` and
/// `chat_events.jsonl`) differ from version 18's. Version 20 is selectable and is not the default: it adds the card target
/// session (`card_target`) to version 19. Version 21 is
/// selectable and is not the default: it adds chat thread messages with mention markers (`thread_replies`) to version
/// 20; apart from those lines, the manifest's `data_version` and byte counts, and the final home path
/// `UNHOSTED_HOME_ROOT` followed by the version, its files equal version 20's. Version 18 is selectable and is not the default: it adds
/// one synthetic serve session (`bubble_and_pending`), whose id is a UUID v5 derived from the version that added it,
/// with one artifact-comment bubble and one open sudo request. Apart from that session's files, the request file, and
/// the manifest's `data_version`, session list and byte counts, a version 18 home's files equal those of version 17
/// written at the same output path.
///
/// Version 17 adds three priced calls to the usage ledger, in the seeded week, so the ledger's last-week table shows a
/// 9-character and a 10-character amount. Apart from the ledger file and the
/// manifest's `data_version`, a version 17 home's files equal those of version 16 written at the same output path.
/// Version 16 adds the usage ledger at the home's root (`usage_ledger`): synthetic rows in the layout the usage feature
/// reads, for two sources and three models, one model with no published list price. Apart from the ledger file and the
/// manifest's `data_version`, a version 16 home's files equal those of version 15 written at the same output path.
/// Version 15 seeds voice recordings into the serve shape (`voice_recordings`):
/// four recording runs across three manager sessions, 11 files in all. Each run is one stem under its session's
/// `voice/` directory: a WAV of synthetic tone and a `.json` part that the voice feature reads. Three of the four runs
/// also keep a transcript. Apart from those 11 files, every file equals its version 14 counterpart once two values are
/// normalized: the embedded home path (`/mock-home/14/` in home 14, `/mock-home/15/` in home 15), which
/// `metadata.json`, `data/chat_events.jsonl` and `manifest.json` carry; and the manifest's `data_version`, the only
/// manifest field that differs.
/// Version 14 adds each selected manager session's plan registry: `plans.json`,
/// one to three lineages of versions drawn from the live store's histogram, each version a `plan_<slug>_v<n>.html` page
/// of the plan template (`plan_material`). The registry is written by the server's own writer, and 28 % of the manager
/// sessions hold one, the live store's share. Version 13 builds each artifact page from its genre's template under
/// `prompts/`, with synthetic prose filling the template's blocks (`artifact_pages`, `page_fill`). A page's prose draws
/// from a stream of its own, so the card messages that link the pages change in file names and rows, and no other line
/// does.
/// Version 12 ends each manager session's longest web reply at a whole sentence within the reply budget
/// (`replies::longest`). Version 11 adds HTML artifact cards: every 200th session in plan order
/// carries chat messages that link its artifact pages, and the pages sit in the session's `artifacts/` directory
/// (`artifact_cards`). Version 10 adds each manager session's web replies to its event log (`replies`) and writes the
/// version as the manifest's `data_version`. Version 9 is the task-tree shape, which the improve rounds
/// generate: its boot marker lets a start skip every session that holds no open task, run or worktree. Its serve shape
/// also writes the fixture row that a ux round captures: one sidebar row that carries six row indicators (the child
/// count, the unread dot, the pending-trigger bell, both waiting boxes and the loader) with a long display name and a
/// backend whose label is long (`task_tree::ServeFixture`).
pub const DATA_VERSION: DataVersion = DataVersion::V22;
/// The session count of the production home, and the default of `generate`: the live store's session directories when
/// it was measured (14,451 at 18:04Z on 2026-11-19).
pub const PRODUCTION_SESSIONS: usize = 14_451;
/// The seed of `generate` when no seed is given.
pub const DEFAULT_SEED: u64 = 1;
/// The directory that a version 19 home names as its final home in its artifact links and run records, followed by its
/// version. No host holds it, so the home's files carry no path of the host that generated them. An earlier version names
/// its output path instead (`DataVersion::names_output_path`).
pub const UNHOSTED_HOME_ROOT: &str = "/mock-home";

/// The fixed words that the search measurement sends to the sidebar search route on this home. Each role names the
/// answer it gives on the production-size home at `DEFAULT_SEED`, counted over the session names and chat logs: a
/// session matches a word when the word occurs in either. The route answers at most 200 rows.
pub struct SearchWords {
  /// A word most sessions hold: 13,625 sessions match, so the answer fills its 200 rows.
  pub common: &'static str,
  /// A word whose 8,074 matching sessions fill the answer's 200 rows.
  pub hits_200: &'static str,
  /// A word one session holds: the first eight characters of that session's id, which its checkpoint line writes.
  pub rare: &'static str,
}

/// The search measurement's words, as the counts above state them.
pub const SEARCH_WORDS: SearchWords =
  SearchWords { common: "the", hits_200: "sidebar", rare: "0000c694" };
