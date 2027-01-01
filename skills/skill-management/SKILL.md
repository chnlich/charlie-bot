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

Four sync targets cover all six CLIs, plus one skills root per `accounts.antigravity` login:

1. `~/.claude/skills/` — Claude Code
2. `~/.agents/skills/` — Codex and Gemini (shared open standard)
3. `~/.gemini/antigravity-cli/skills/` for Antigravity (`agy`). Each `accounts.antigravity` login's
   `<config_dir>/antigravity-cli/skills/` joins the targets on the default home
4. `$CHARLIEBOT_HOME/.claude/skills/` — Claude Code cwd-ancestor root: Claude Code collects `.claude/skills/` from every
   ancestor of its cwd up to `$HOME`, so this one root reaches every Claude account's masters; the per-account config
   dirs get no target, and a file visible through two roots loads once.

OpenCode and charlie-code need no target: both scan `~/.claude/skills/` and `~/.agents/skills/`.

## Sync Rules

`<charlie-bot-repo>/scripts/sync-skills.sh` symlinks each canonical skill into the targets; it never overwrites a
non-symlink entry or a dotfile. The entry point file is `SKILL.md`, case-sensitive.
`scripts/setup.sh` runs it at setup, and `scripts/switch-server.sh` runs the clone's copy once a switch leaves a
release serving; run it by hand after a skill change outside a switch, such as a host skill under
`$CHARLIEBOT_HOME/skills/`.

## Host-Specific Content Boundary

Repo-level shared files (`<charlie-bot-repo>/skills/**`, `<charlie-bot-repo>/prompts/**`) MUST NOT contain host-specific
info: hostnames, local paths, GPU specs, or per-host ports and IPs. Host-specific content belongs in the memory store's
`host` topic (`$CHARLIEBOT_HOME/memory/entries/host/`) or in `$CHARLIEBOT_HOME/skills/<name>/`. A rule such as "feature
X is local-host only" is flagged in the repo-level skill, so that workers on any host see it.

Repo-level skills stay free of session-specific debug artifacts: dated transcripts, internal task IDs, specific bug
strings, and phrasing that reads like a `LESSONS.md` entry — an incident is a dated record of one instance, and
`$CHARLIEBOT_HOME/LESSONS.md` holds it. Shared
skills hold static principles; a finding enters one only after its debug is closed and the lesson reads as a generic
rule; tentative observations stay in `LESSONS.md` or the session transcript.

`dev/git-hooks/pre-commit` checks staged files for host-specific identifiers.
Edit profile-home files in place. Never stage, commit, or push them, even when `$CHARLIEBOT_HOME` is a git repository.

## Person-Identifying Session Content Boundary

Repo-level shared files are public text, so AGENTS.md's Public Text rule governs them: they carry no material that
identifies a real person when read together with the repository's public authorship, meaning names, orders,
preferences, schedules, or other session-derived personal data. Examples in skills and docs are synthetic end to end,
covering people, items, and quantities, even when a real session supplies the template. The authoring-time test: a
reader who knows this repository's owner learns nothing about any real person from the content.
`dev/check-skills-host-leak.sh` scans for host identifiers only, so this boundary rides on the author's judgment. A
skill drafted from a live session applies the test to every example before it lands.

## Updating Existing Skills

When a delivered run's report shows a recurring pain point, the master edits the relevant skill's existing section in
place with the smallest diff. Report each change to a local skill in the reply or report, with the literal before and
after lines and surrounding context so the user can judge the edit.
