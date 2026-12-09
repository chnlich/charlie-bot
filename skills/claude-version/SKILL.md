---
name: claude-version
description: Manage Claude Code CLI versions across official installer and npm global installs.
version: 1.0.0
---

# Claude CLI Version Management

Manage Claude Code CLI versions — install, switch, rollback, list.

## Two install methods

| Method | How it works | Version switch |
|--------|-------------|----------------|
| **Official installer** (`curl -fsSL https://claude.ai/install.sh \| sh`) | Standalone binary at `~/.local/share/claude/versions/<ver>`, symlinked from `~/.local/bin/claude` | Re-point the symlink |
| **npm global** (`npm i -g @anthropic-ai/claude-code`) | Lives in the active Node prefix (`$(npm prefix -g)/bin/claude`) | `npm i -g @anthropic-ai/claude-code@<ver>` |

Detect the method in use: `which claude` (`~/.local/bin/claude` means the official installer; a path under the Node
version manager means npm). `file $(readlink -f $(which claude))` reports an ELF binary for the installer and a script
for npm.

## Official installer method

| Path | Purpose |
|------|---------|
| `~/.local/bin/claude` | Symlink to the active version |
| `~/.local/share/claude/versions/<ver>` | Binary (≥ ~2.1.80) or wrapper script |
| `~/.local/share/claude/versions/<ver>-node/` | Unpacked npm package, for older Node-based versions |

- List: `ls ~/.local/share/claude/versions/`. Check the active version with `readlink ~/.local/bin/claude` and `claude --version`.
- Switch: `ln -sf ~/.local/share/claude/versions/<VERSION> ~/.local/bin/claude`.
- Older Node-based versions (before ~2.1.80) need Node ≥ 18. Unpack the npm tarball into `versions/<ver>-node/`, and add a
  wrapper script at `versions/<ver>` that runs that tree's `cli.js` with the newest installed Node.
- Cleanup: each binary release is about 220 MB. Remove an old `versions/<OLD>` file, and its `<OLD>-node` directory when it has one.

## npm global method

- Switch or roll back: `npm i -g @anthropic-ai/claude-code@<VERSION>`, then `claude --version`.
- List available versions: `npm view @anthropic-ai/claude-code versions --json`.

## Notes

- A version switch does not affect a running Claude session; only new invocations use the new version.
- The two methods can coexist, and `$PATH` order decides which `claude` binary runs.
