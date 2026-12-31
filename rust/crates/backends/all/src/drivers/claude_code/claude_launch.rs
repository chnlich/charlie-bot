//! Claude CLI command settings and headless environment names.

use charliebot_agents::cli_base::IMAGE_EXTENSIONS;
use charliebot_agents::hook_commands::{
  COMPACTION_CONTEXT_COMMAND, FOREGROUND_CAP_COMMAND, KILL_GUARD_COMMAND, READ_BUDGET_COMMAND,
  SCAN_GUARD_COMMAND, SECRET_MASK_COMMAND, WAIT_GUARD_COMMAND,
};
use charliebot_core::config::PoolBilling;
use charliebot_core::event_types::SKILL_TOOL;
/// The PreToolUse hook event: the backend registers the run guards under it, and the CLI answer must name it.
pub use charliebot_core::hooks::PRE_TOOL_USE_HOOK_EVENT;
use charliebot_core::model_id;
use charliebot_core::shell_word;
use charliebot_services::backend::Env;
use charliebot_store::run_records::RunKind;
use serde_json::{Map, Value, json};

pub const AUTO_COMPACT_WINDOW_ENV: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
pub const AUTOCOMPACT_PCT_OVERRIDE_ENV: &str = "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE";
pub const MAX_CONTEXT_TOKENS_ENV: &str = "CLAUDE_CODE_MAX_CONTEXT_TOKENS";
pub const THINKING_DISPLAY_UPDATES_ENV: &str = "CLAUDE_CODE_THINKING_DISPLAY_UPDATES";
pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const CLAUDE_CODE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
pub const SIMPLE_SYSTEM_PROMPT_ENV: &str = "CLAUDE_CODE_SIMPLE_SYSTEM_PROMPT";
pub const TOTAL_TOKENS_REMINDER_ENV: &str = "CLAUDE_CODE_TOTAL_TOKENS_REMINDER";
pub(crate) const PROMPT_CACHE_TTL_ENV: &str = "CLAUDE_CODE_PROMPT_CACHE_TTL";
pub const AUTO_COMPACT_DEFAULT: u64 = 433_000;
pub const COMPACT_OUTPUT_RESERVE: u64 = 20_000;
pub const COMPACT_CONTEXT_RESERVE: u64 = 13_000;
pub const DISABLE_CONNECTOR_SETTINGS_KEY: &str = "disableClaudeAiConnectors";
pub const SYNC_CLAUDE_AI_SKILLS_SETTINGS_KEY: &str = "syncClaudeAiSkills";
pub const DISABLE_BUNDLED_SKILLS_SETTINGS_KEY: &str = "disableBundledSkills";
pub const FAST_MODE_SETTINGS_KEY: &str = "fastMode";

/// The PostToolUse hook event: the backend registers `charliebot secret-mask` or `charliebot read-budget` under it, and
/// the CLI's answer names it.
pub use charliebot_core::hooks::POST_TOOL_USE_HOOK_EVENT;
/// The PostToolUseFailure hook event: the backend registers `charliebot read-budget` under it too.
pub const POST_TOOL_USE_FAILURE_HOOK_EVENT: &str = "PostToolUseFailure";
/// The SessionStart hook event: the backend registers `charliebot compaction-context` under it, and the CLI's answer
/// names it.
pub const SESSION_START_HOOK_EVENT: &str = "SessionStart";

/// The number of `charliebot compaction-context` slots the SessionStart hook installs, one command per slot. The
/// command accepts these slots and splits the re-attached text into at most as many parts, so it reads this count.
pub const COMPACTION_CONTEXT_SLOTS: usize = 6;

pub const HEADLESS_FORWARDED_ENV: [&str; 4] = [
  AUTOCOMPACT_PCT_OVERRIDE_ENV,
  MAX_CONTEXT_TOKENS_ENV,
  AUTO_COMPACT_WINDOW_ENV,
  SIMPLE_SYSTEM_PROMPT_ENV,
];

/// The declared Claude window for a run kind: every run kind declares `AUTO_COMPACT_DEFAULT`.
pub fn declared_window_by_run_kind(run_kind: RunKind) -> u64 {
  match run_kind {
    RunKind::ManagerTurn
    | RunKind::Work
    | RunKind::Review
    | RunKind::Iteration
    | RunKind::ScheduledStep
    | RunKind::ConditionsCheck => AUTO_COMPACT_DEFAULT,
  }
}

/// Whether a run of this kind on this model writes its prompt cache for five minutes instead of the hour that Claude
/// Code asks for on a subscription login. A five-minute write costs 1.25x the input price and an hour's costs 2x, but a
/// run that pauses longer than the lifetime writes its context again. Over each run's real gaps between calls from
/// 2026-12-22 to 2026-12-28, rewrites included, five minutes saved about USD 532 of 2,964 on Opus work runs and USD 161
/// of 514 on conditions checks. It cost more on review runs (resumed after their cache expired), Sonnet work runs (which
/// wait on long commands) and manager turns. A gateway or API-key run gets five minutes either way.
pub(crate) fn use_short_cache(
  run_kind: RunKind,
  model: Option<&str>,
  billing: Option<PoolBilling>,
  env: &Env,
) -> bool {
  // Endpoint launches leave the CLI model unset and select it through gateway variables.
  let Some(model) = model else {
    return false;
  };
  if billing == Some(PoolBilling::Payg) || env.contains_key(ANTHROPIC_API_KEY_ENV) {
    return false;
  }
  match run_kind {
    RunKind::ConditionsCheck => true,
    RunKind::Work => model_id::family(model_id::model_key(model)) == model_id::CLAUDE_FAMILIES[0],
    RunKind::ManagerTurn | RunKind::Review | RunKind::Iteration | RunKind::ScheduledStep => false,
  }
}

/// The SessionStart hook that restores a session's context after compaction: the skills the session read, and the memo
/// sentence in a manager session.
pub fn compaction_context_hook_settings(session_id: &str) -> Map<String, Value> {
  let session = shell_word::quoted_if_needed(session_id);
  let hooks: Vec<Value> = (1..=COMPACTION_CONTEXT_SLOTS)
    .map(|slot| {
      let command = format!("{COMPACTION_CONTEXT_COMMAND} --session {session} --slot {slot}");
      json!({"type": "command", "command": command})
    })
    .collect();
  let mut settings = Map::new();
  settings.insert(
    "hooks".to_string(),
    json!({SESSION_START_HOOK_EVENT: [{"matcher": "compact", "hooks": hooks}]}),
  );
  settings
}

/// The PreToolUse guards a headless Claude process runs under: wait-guard refuses a long wait or a
/// GitHub watch, scan-guard refuses unbounded scans and new home entries, and kill-guard refuses
/// name-based kills and a `systemd-analyze` test user manager on the live runtime directory.
#[derive(Clone, Copy)]
struct PreToolUseGuards {
  wait_guard: bool,
  scan_guard: bool,
  kill_guard: bool,
}

/// The guards a run kind runs under. Scheduled steps run the scan and kill guards only.
fn pre_tool_use_guards(run_kind: RunKind) -> PreToolUseGuards {
  match run_kind {
    RunKind::ManagerTurn
    | RunKind::Work
    | RunKind::Review
    | RunKind::Iteration
    | RunKind::ConditionsCheck => {
      PreToolUseGuards { wait_guard: true, scan_guard: true, kill_guard: true }
    }
    RunKind::ScheduledStep => {
      PreToolUseGuards { wait_guard: false, scan_guard: true, kill_guard: true }
    }
  }
}

/// The Bash `PreToolUse` hook list of a run: the guards that the run kind runs, then the foreground cap, which rewrites
/// each Bash command into the call entry. The cap comes last, so the guards judge the command as the agent wrote it.
/// A run without guards still carries the cap.
fn add_pre_tool_use_hooks(settings: &mut Map<String, Value>, guards: Option<PreToolUseGuards>) {
  let mut hooks = Vec::new();
  if let Some(guards) = guards {
    if guards.wait_guard {
      hooks.push(json!({"type": "command", "command": WAIT_GUARD_COMMAND}));
    }
    if guards.scan_guard {
      hooks.push(json!({"type": "command", "command": SCAN_GUARD_COMMAND}));
    }
    if guards.kill_guard {
      hooks.push(json!({"type": "command", "command": KILL_GUARD_COMMAND}));
    }
  }
  hooks.push(json!({"type": "command", "command": FOREGROUND_CAP_COMMAND}));
  let event_hooks =
    settings.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()));
  let mut entries =
    vec![json!({"matcher": charliebot_core::event_types::SHELL_TOOL, "hooks": hooks})];
  if guards.is_some_and(|guards| guards.scan_guard) {
    entries.push(json!({"matcher": "Write|Edit|MultiEdit|NotebookEdit", "hooks": [
      {"type": "command", "command": SCAN_GUARD_COMMAND}
    ]}));
  }
  event_hooks
    .as_object_mut()
    .expect("Claude hook settings are an object")
    .insert(PRE_TOOL_USE_HOOK_EVENT.to_string(), json!(entries));
}

/// The secret-mask hook entry of a run without the read-budget hook, which masks inside itself: two hooks that both
/// replace one output would race.
fn add_secret_mask_hook(settings: &mut Map<String, Value>) {
  let event_hooks =
    settings.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()));
  event_hooks.as_object_mut().expect("Claude hook settings are an object").insert(
    POST_TOOL_USE_HOOK_EVENT.to_string(),
    json!([{"matcher": "*", "hooks": [
      {"type": "command", "command": SECRET_MASK_COMMAND}
    ]}]),
  );
}

/// The read-budget hook entry: one command that checks each tool result against the per-output limit.
fn read_budget_hook(session_id: &str, run_id: &str, can_delegate: bool) -> Value {
  let mut command = format!(
    "{READ_BUDGET_COMMAND} --session {} --run {}",
    shell_word::quoted_if_needed(session_id),
    shell_word::quoted_if_needed(run_id)
  );
  if can_delegate {
    command.push_str(" --can-delegate");
  }
  json!({"type": "command", "command": command})
}

/// The read-budget hook entries a manager turn's guarded settings carry: every tool result's PostToolUse and
/// PostToolUseFailure.
fn add_read_budget_hooks(
  settings: &mut Map<String, Value>,
  session_id: &str,
  run_id: &str,
  can_delegate: bool,
) {
  let hook = read_budget_hook(session_id, run_id, can_delegate);
  let entries = [
    (POST_TOOL_USE_HOOK_EVENT, json!([{"matcher": "*", "hooks": [hook]}])),
    (POST_TOOL_USE_FAILURE_HOOK_EVENT, json!([{"matcher": "*", "hooks": [hook]}])),
  ];
  let event_hooks =
    settings.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()));
  let hooks = event_hooks.as_object_mut().expect("Claude hook settings are an object");
  for (event, entry) in entries {
    hooks.insert(event.to_string(), entry);
  }
}

/// The `--disallowed-tools` rules a review run carries when its backend rejects image and document content blocks:
/// `Read` of each image or PDF file, in lower and upper case. A `Read` of those files returns an image or document
/// content block, and such a backend's review request carries text blocks only, so the Read is denied and its result
/// is text instead.
pub fn review_non_text_read_rules() -> String {
  IMAGE_EXTENSIONS
    .iter()
    .copied()
    .chain(["pdf"])
    .flat_map(|extension| [extension.to_string(), extension.to_uppercase()])
    .map(|extension| format!("Read(//**/*.{extension})"))
    .collect::<Vec<_>>()
    .join(",")
}

/// The `--disallowed-tools` entries a review run adds to its list: its skill tool, and the `Read` deny rules unless the
/// backend takes image and PDF content blocks (`enable_review_image_reads`, the backend option's switch).
pub fn review_disallowed_tools(enable_review_image_reads: bool) -> Vec<String> {
  let mut tools = vec![SKILL_TOOL.to_string()];
  if !enable_review_image_reads {
    tools.push(review_non_text_read_rules());
  }
  tools
}

/// The one settings object every headless Claude process receives for its run kind. A manager turn
/// passes its run id, which the read-budget hook entries need.
pub fn headless_claude_settings(
  run_kind: RunKind,
  session_id: Option<&str>,
  run_id: Option<&str>,
  can_delegate: bool,
) -> anyhow::Result<Map<String, Value>> {
  headless_claude_settings_for(
    run_kind,
    session_id,
    Some(pre_tool_use_guards(run_kind)),
    run_id,
    can_delegate,
  )
}

/// The unguarded headless settings: no PreToolUse guard and no read-budget hook.
pub fn headless_claude_settings_without_guards(
  run_kind: RunKind,
  session_id: Option<&str>,
  run_id: Option<&str>,
) -> anyhow::Result<Map<String, Value>> {
  headless_claude_settings_for(run_kind, session_id, None, run_id, false)
}

fn headless_claude_settings_for(
  run_kind: RunKind,
  session_id: Option<&str>,
  guards: Option<PreToolUseGuards>,
  run_id: Option<&str>,
  can_delegate: bool,
) -> anyhow::Result<Map<String, Value>> {
  let mut settings = Map::new();
  settings.insert(DISABLE_CONNECTOR_SETTINGS_KEY.to_string(), Value::Bool(true));
  settings.insert(SYNC_CLAUDE_AI_SKILLS_SETTINGS_KEY.to_string(), Value::Bool(false));
  match run_kind {
    RunKind::ManagerTurn => {
      let Some(session_id) = session_id else {
        anyhow::bail!("manager_turn Claude settings require a CharlieBot session id");
      };
      settings.extend(compaction_context_hook_settings(session_id));
    }
    RunKind::Work
    | RunKind::Review
    | RunKind::Iteration
    | RunKind::ScheduledStep
    | RunKind::ConditionsCheck => {
      let Some(session_id) = session_id else {
        anyhow::bail!("worker Claude settings require a CharlieBot session id");
      };
      settings.insert(DISABLE_BUNDLED_SKILLS_SETTINGS_KEY.to_string(), Value::Bool(true));
      settings.extend(compaction_context_hook_settings(session_id));
    }
  }
  add_pre_tool_use_hooks(&mut settings, guards);
  if guards.is_some() && run_kind == RunKind::ManagerTurn {
    let Some(run_id) = run_id.filter(|value| !value.is_empty()) else {
      anyhow::bail!(
        "manager_turn Claude settings require a CharlieBot run id for the read-budget hook"
      );
    };
    let session_id = session_id.expect("manager_turn settings checked the session id above");
    add_read_budget_hooks(&mut settings, session_id, run_id, can_delegate);
  } else {
    add_secret_mask_hook(&mut settings);
  }
  Ok(settings)
}

/// Set the request variables that every Claude Code launch carries: headless turns, compaction calls and one-shot
/// `claude -p` calls. This is the one owner of them.
pub fn insert_request_env(env: &mut Env) {
  // Claude Code's own request limit, in ms: it sits above the 540 s per-request timeout that the aigw options ask
  // the gateway for (`x-litellm-timeout`), so the gateway's answer or 408 arrives before Claude Code gives up.
  // Streamed calls keep the 600 s that Claude Code already applies to them.
  env.insert("API_TIMEOUT_MS".to_string(), "600000".to_string());
  // Keep at 1: a streamed call that breaks mid-reply must end the call with an error. Without it, Claude Code
  // re-sends the request as a non-streamed call, which hides the break.
  env.insert("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK".to_string(), "1".to_string());
}

/// The environment of one `claude -p` one-shot: `env` with the total-tokens reminder off. The CLI reads that reminder's
/// mode from the account's cached `tengu_lapis_anchor` flag in `.claude.json`, which every one-shot loads whatever its
/// directory is. Left on, the reminder joins the user turn as `<total_tokens>15000000 tokens left</total_tokens>`, and
/// a probe reads that line as part of its input. The variable outranks the account flag, so one-shots set it.
pub fn one_shot_launch_env(env: &Env) -> Env {
  let mut env = env.clone();
  env.insert(TOTAL_TOKENS_REMINDER_ENV.to_string(), "off".to_string());
  env
}

/// Build the Claude headless environment from the server snapshot, the run kind and the option's `context_window`. The
/// option's window replaces the declared window of the run kind and any forwarded host value of the same variable; an
/// option without a window keeps both.
pub fn headless_claude_env(run_kind: RunKind, context_window: Option<u64>, source: &Env) -> Env {
  let mut result = Env::from([
    ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".to_string(), "1".to_string()),
    ("BASH_DEFAULT_TIMEOUT_MS".to_string(), "900000".to_string()),
    ("BASH_MAX_TIMEOUT_MS".to_string(), "900000".to_string()),
    ("CLAUDE_CODE_DISABLE_ADVISOR_TOOL".to_string(), "1".to_string()),
    (AUTO_COMPACT_WINDOW_ENV.to_string(), declared_window_by_run_kind(run_kind).to_string()),
  ]);
  insert_request_env(&mut result);
  for name in HEADLESS_FORWARDED_ENV {
    if let Some(value) = source.get(name) {
      result.insert(name.to_string(), value.clone());
    }
  }
  if let Some(window) = context_window {
    result.insert(AUTO_COMPACT_WINDOW_ENV.to_string(), window.to_string());
  }
  result
}

#[cfg(test)]
mod tests {
  use super::{
    AUTO_COMPACT_WINDOW_ENV, RunKind, headless_claude_env, one_shot_launch_env,
    review_non_text_read_rules,
  };
  use crate::drivers::claude_code::test_support::default_backend;
  use charliebot_services::backend::{Env, LaunchArgs};

  #[test]
  fn one_shot_env_turns_the_total_tokens_reminder_off_and_keeps_the_rest() {
    let base = Env::from([("CLAUDE_CONFIG_DIR".to_string(), "/accounts/main".to_string())]);
    let env = one_shot_launch_env(&base);
    assert_eq!(env.get("CLAUDE_CODE_TOTAL_TOKENS_REMINDER").map(String::as_str), Some("off"));
    assert_eq!(env.get("CLAUDE_CONFIG_DIR").map(String::as_str), Some("/accounts/main"));
    assert!(
      !base.contains_key("CLAUDE_CODE_TOTAL_TOKENS_REMINDER"),
      "the caller's env is not changed"
    );
  }

  /// Every run kind carries the option's window when the option sets one, and the declared window when it does not. The
  /// option's window overrides a forwarded host value, and an option without one keeps that value.
  #[test]
  fn the_option_window_replaces_the_declared_window_for_every_run_kind() {
    let host = Env::from([(AUTO_COMPACT_WINDOW_ENV.to_string(), "300000".to_string())]);
    for kind in [
      RunKind::ManagerTurn,
      RunKind::Work,
      RunKind::Review,
      RunKind::Iteration,
      RunKind::ScheduledStep,
    ] {
      let window = |env: &Env| env[AUTO_COMPACT_WINDOW_ENV].clone();
      assert_eq!(
        window(&headless_claude_env(kind, Some(128_000), &Env::new())),
        "128000",
        "{kind:?}"
      );
      assert_eq!(window(&headless_claude_env(kind, None, &Env::new())), "433000", "{kind:?}");
      assert_eq!(window(&headless_claude_env(kind, Some(128_000), &host)), "128000", "{kind:?}");
      assert_eq!(window(&headless_claude_env(kind, None, &host)), "300000", "{kind:?}");
    }
  }

  #[test]
  fn review_rules_deny_each_image_and_pdf_extension_in_both_cases() {
    let rules = review_non_text_read_rules();
    let rules = rules.split(',').collect::<Vec<_>>();
    for extension in ["png", "jpg", "jpeg", "gif", "webp", "pdf"] {
      for case in [extension.to_string(), extension.to_uppercase()] {
        let rule = format!("Read(//**/*.{case})");
        assert!(rules.contains(&rule.as_str()), "missing {rule} in {rules:?}");
      }
    }
  }

  /// A review run carries no `Read` rule in its launch command when its backend takes image blocks, and carries the
  /// deny rules for every image and PDF extension when its backend rejects them.
  #[test]
  fn a_review_run_denies_image_reads_only_when_its_backend_rejects_images() {
    let accepting = review_launch_command(true);
    assert!(accepting.iter().all(|value| !value.contains("Read(")), "{accepting:?}");
    let rejecting = review_launch_command(false);
    assert!(
      rejecting.iter().any(|value| value.contains(&review_non_text_read_rules())),
      "{rejecting:?}"
    );
  }

  /// The launch command of a review run on a backend whose option sets `enable_review_image_reads` to this value.
  fn review_launch_command(enable_review_image_reads: bool) -> Vec<String> {
    let launch = LaunchArgs {
      cgroup_session_id: Some("review-session".to_string()),
      backend_kwargs: serde_json::json!({"run_id": "review-run", "run_kind": "review"})
        .as_object()
        .unwrap()
        .clone(),
      ..Default::default()
    };
    default_backend(launch)
      .with_enable_review_image_reads(enable_review_image_reads)
      .build_command("prompt")
      .unwrap()
  }
}
