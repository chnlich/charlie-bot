---
name: skill-management
description: >
  CharlieBot skill directory layout, sync rules, and CLI tool mappings.
  Use when creating, installing, or syncing skills across Claude Code, Codex, Gemini, OpenCode, and Antigravity.
---

# Skill Management

## Skill Sources (canonical)

| Location | Scope | Description |
|----------|-------|-------------|
| `<charlie-bot-repo>/skills/` | General (shared across hosts) | Integration skills, self-knowledge |
| `$CHARLIEBOT_HOME/skills/` | Host-specific (per-machine) | Domain skills tied to local repos/hardware |

Shared and host-specific skills both sync into `~/.claude/skills/`.
Claude Code auto-loads skills with `user-invocable: false` when they are relevant to the task.

## CLI Tool Skill Directories

| CLI Tool | User Skills Path | Notes |
|----------|-----------------|-------|
| **Claude Code** | `~/.claude/skills/<name>/SKILL.md` | Also reads `.claude/skills/` at project level |
| **Codex CLI** | `~/.agents/skills/<name>/SKILL.md` | `.system/` in `~/.codex/skills/` is Codex built-in; user skills go in `~/.agents/skills/` |
| **Gemini CLI** | `~/.agents/skills/<name>/SKILL.md` or `~/.gemini/skills/<name>/SKILL.md` | `~/.agents/skills/` takes precedence |
| **OpenCode** | scans `~/.claude/` and `~/.agents/` | No target. Disable with `OPENCODE_DISABLE_CLAUDE_CODE_SKILLS=1` |
| **Antigravity (`agy`)** | `~/.gemini/antigravity-cli/skills/<name>/SKILL.md` | Also scans `~/.gemini/skills/`; does NOT read `~/.claude` or `~/.agents` |
| **charlie-code** | scans `~/.claude/skills/` and `~/.agents/skills/` | No target. Also reads `.claude/skills/` and `.agents/skills/` at the git worktree root of its cwd; a repo skill wins a name collision. `--skills-root DIR` replaces the host roots for one run |

### Deduplication

Four sync targets cover all five CLIs:

1. `~/.claude/skills/` — Claude Code
2. `~/.agents/skills/` — Codex and Gemini (shared open standard)
3. `~/.gemini/antigravity-cli/skills/` — Antigravity (`agy`)
4. `$CHARLIEBOT_HOME/.claude/skills/` — Claude Code cwd-ancestor root. Claude Code collects `.claude/skills/` from every ancestor of its cwd up to `$HOME`, so this one root reaches every Claude account's masters. The per-account config dirs get no target. The same file visible through two roots loads once.

OpenCode and charlie-code need no target: both scan `~/.claude/skills/` and `~/.agents/skills/`.

Outside `-n` runs and when `claude` is on `PATH`, a real sync fails if Claude reports no discovery count, or a count that differs from target 4's symlink count.

## Sync Rules

- Each skill entry in a target dir is a **symlink** to the canonical source.
- Never overwrite a non-symlink entry or a dotfile (for example Codex `.system/`).
- Remove stale symlinks whose targets no longer exist.
- The sync script is `<charlie-bot-repo>/scripts/sync-skills.sh`.
- Workers see skills through the backend CLI's skill dir, not directly from `$CHARLIEBOT_HOME/skills/`.

## Host-Specific Content Boundary

Repo-level shared files (`<charlie-bot-repo>/skills/**`, `<charlie-bot-repo>/prompts/**`) MUST NOT contain host-specific info: hostnames, local paths, GPU specs, or per-host ports and IPs. Host-specific content belongs in the memory store's `host` topic (`$CHARLIEBOT_HOME/memory/entries/host/`) or in `$CHARLIEBOT_HOME/skills/<name>/`. A rule such as "feature X is local-host only" is flagged in the repo-level skill, so that workers on any host see it.

Repo-level skills stay free of session-specific debug artifacts: dated transcripts, internal task IDs, specific bug strings, and phrasing that reads like a LESSONS.md entry. Workers loading shared skills cannot see `$CHARLIEBOT_HOME/LESSONS.md`. Shared skills hold static principles. A finding enters a shared skill only after its debug is closed and the lesson reads as a generic rule.

`dev/git-hooks/pre-commit` checks staged files for host-specific identifiers.
Edit profile-home files in place. Never stage, commit, or push them, even when `$CHARLIEBOT_HOME` is a git repository.

## Person-Identifying Session Content Boundary

Repo-level shared files carry no material that identifies a real person when read together with the repository's public
authorship: names, orders, preferences, schedules, or other session-derived personal data. Examples in skills and docs
are synthetic end to end, covering people, items, and quantities, even when a real session supplies the template. The
authoring-time test: a reader who knows this repository's owner learns nothing about any real person from the content.
`dev/check-skills-host-leak.sh` scans for host identifiers only, so this boundary rides on the author's judgment. A skill
drafted from a live session applies the test to every example before it lands.

## File Name Convention

All CLIs require `SKILL.md` (exact name, case-sensitive) as the entry point file.

## Updating Existing Skills

Before a subagent returns or a reviewer merges, the master skims its context or transcript for recurring pain points.
When a pattern is confirmed, update the relevant skill.

- **Reorganize, don't append.** Edit the existing section in place when related content already lives in the skill.
  Re-read the whole skill first, then make the smallest diff that captures the new lesson. Skills stay concise and
  scannable.
- **Report each change to a local skill.** State the edit and how to undo it in the session reply or report, even for a
  clarifying line.
- **Present the change as a file diff.** In that reply or report, show the literal before and after lines, with
  surrounding context, so the user can judge the edit.
