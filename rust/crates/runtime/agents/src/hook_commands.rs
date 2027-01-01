//! The subcommands of the charliebot executable that agent hooks and git hook wrappers run. A
//! backend or a launch writes a `*_COMMAND` line, or a `*_SUBCOMMAND` word behind the
//! executable's path, and the CLI serves the same `*_SUBCOMMAND`, so a rename here reaches both
//! sides.

/// Define each hook's subcommand word and the command line that runs it from `PATH`. An entry may
/// add one more command line that passes a flag.
macro_rules! hook_commands {
  ($(
    $(#[$doc:meta])*
    $subcommand:ident, $command:ident = $name:literal
    $(, $(#[$flag_doc:meta])* $flagged:ident = $flag:literal)?;
  )*) => {
    $(
      $(#[$doc])*
      pub const $subcommand: &str = $name;
      $(#[$doc])*
      pub const $command: &str = concat!("charliebot ", $name);
      $(
        $(#[$flag_doc])*
        pub const $flagged: &str = concat!("charliebot ", $name, " ", $flag);
      )?
    )*
  };
}

hook_commands! {
  /// The `PreToolUse` hook that rewrites a shell command into the call entry.
  FOREGROUND_CAP_SUBCOMMAND, FOREGROUND_CAP_COMMAND = "foreground-cap";
  /// The call entry that runs one rewritten shell command.
  FOREGROUND_CALL_SUBCOMMAND, FOREGROUND_CALL_COMMAND = "foreground-call";
  /// The `PreToolUse` hook that refuses an unbounded scan, a new home entry or a guarded write.
  SCAN_GUARD_SUBCOMMAND, SCAN_GUARD_COMMAND = "scan-guard";
  /// The `PreToolUse` hook that refuses a process kill by name, pattern or unscoped
  /// process-table scan.
  KILL_GUARD_SUBCOMMAND, KILL_GUARD_COMMAND = "kill-guard";
  /// The `PreToolUse` hook that refuses a long wait or a GitHub watch in a Bash command.
  WAIT_GUARD_SUBCOMMAND, WAIT_GUARD_COMMAND = "wait-guard";
  /// The `PreToolUse` hook of a run that may only read.
  READ_ONLY_GUARD_SUBCOMMAND, READ_ONLY_GUARD_COMMAND = "read-only-guard";
  /// The `PostToolUse` hook that masks the stored secret values in a tool's output.
  SECRET_MASK_SUBCOMMAND, SECRET_MASK_COMMAND = "secret-mask",
  /// `SECRET_MASK_COMMAND` answering in the shape Devin reads.
  DEVIN_SECRET_MASK_COMMAND = "--devin";
  /// The tool-result hook that checks each result against the per-output limit.
  READ_BUDGET_SUBCOMMAND, READ_BUDGET_COMMAND = "read-budget";
  /// The `SessionStart` hook that puts context back after a compaction.
  COMPACTION_CONTEXT_SUBCOMMAND, COMPACTION_CONTEXT_COMMAND = "compaction-context";
  /// The git hook wrappers of a repository work run.
  PUSH_GUARD_SUBCOMMAND, PUSH_GUARD_COMMAND = "push-guard";
  /// The `gh` wrapper's check of the texts a write sends to a public GitHub repository.
  OUTBOUND_GUARD_SUBCOMMAND, OUTBOUND_GUARD_COMMAND = "outbound-guard";
}
