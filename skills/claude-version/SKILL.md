---
name: claude-version
description: Manage Claude Code CLI versions across official installer and npm global installs.
version: 1.0.0
---

# Claude CLI Version Management

Two install methods can coexist; `$PATH` order decides which `claude` runs, and a switch affects only new sessions.

- Official installer: binaries at `~/.local/share/claude/versions/<ver>`, `~/.local/bin/claude` symlinked to the active
  one; switch by re-pointing the link. A version before ~2.1.80 is Node-based (Node ≥ 18): unpack its npm tarball into
  `versions/<ver>-node/` and put a wrapper for its `cli.js` at `versions/<ver>`. The installer writes to
  `$XDG_DATA_HOME/claude` when that variable is set, so run it with `env -u XDG_DATA_HOME`.
- npm global: `npm i -g @anthropic-ai/claude-code@<ver>`.
