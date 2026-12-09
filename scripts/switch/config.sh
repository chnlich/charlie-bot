#!/usr/bin/env bash
# Config views and the backup used by switch-server.sh. The switch sources this file, as it sources the other
# scripts/switch/ helpers. Each function reads the switch's globals (HOME_DIR, WORK, TARGET_HOME, CONFIG_FILE,
# CONFIG_BACKUP, CONFIG_INSTALLED) and calls `helper`, the target release's `switch-helper`
# (rust/crates/app/cli/src/commands/switch_helper).

# config_prepare: TARGET_HOME, the home the target's config check reads. Without --config the target reads the home.
config_prepare() {
  TARGET_HOME="$HOME_DIR"
  [ -n "$CONFIG_FILE" ] || return 0
  TARGET_HOME="$(helper config-view "$CONFIG_FILE" "$HOME_DIR" "$WORK")" || return 1
}

# config_install: backs up the home's config.yaml, logs the backup path and installs the target's config.
config_install() {
  CONFIG_BACKUP="$(helper config-backup "$HOME_DIR")" || return 1
  log "config backup: $CONFIG_BACKUP"
  CONFIG_INSTALLED=1
  helper config-replace "$WORK/target-config.yaml" "$HOME_DIR" || return 1
  TARGET_HOME="$HOME_DIR"
}

# config_restore: puts the backup back. The installed config is kept in $WORK/new-config.yaml for config_restore_new.
config_restore() {
  [ "$CONFIG_INSTALLED" = 1 ] || return 0
  cp -p -- "$HOME_DIR/config.yaml" "$WORK/new-config.yaml" || return 1
  helper config-replace "$CONFIG_BACKUP" "$HOME_DIR" || return 1
  log "restored config backup: $CONFIG_BACKUP"
}

# config_restore_new: puts the installed config back after a restore that did not complete.
config_restore_new() {
  [ "$CONFIG_INSTALLED" = 1 ] || return 0
  helper config-replace "$WORK/new-config.yaml" "$HOME_DIR"
}

