#!/usr/bin/env bash
# Config views and the backup used by switch-server.sh. All file replacements use a rename in the home directory.

config_prepare() {
  TARGET_HOME="$HOME_DIR"
  [ -n "$CONFIG_FILE" ] || return 0
  local entry name home
  home="$(cd "$HOME_DIR" && pwd -P)" || return 1
  cp -p -- "$CONFIG_FILE" "$WORK/target-config.yaml" || return 1
  TARGET_HOME="$WORK/target-home"
  mkdir "$TARGET_HOME" || return 1
  shopt -s dotglob nullglob
  for entry in "$home"/*; do
    name=${entry##*/}
    [ "$name" = config.yaml ] && continue
    ln -s -- "$entry" "$TARGET_HOME/$name" || return 1
  done
  shopt -u dotglob nullglob
  ln -s -- "$WORK/target-config.yaml" "$TARGET_HOME/config.yaml"
}

config_check() {
  local binary=$1 commit=$2 home=$3 tree text rc
  tree="$(mktemp -d)" || { echo "cannot create a directory for the export of $commit"; return 1; }
  if ! git -C "$REPO_ROOT" archive --format=tar "$commit" | tar -x -C "$tree"; then
    rm -rf "$tree" || { echo "cannot remove the export $tree"; return 1; }
    echo "cannot export $commit from $REPO_ROOT"
    return 1
  fi
  text="$(CHARLIEBOT_HOME="$home" CHARLIEBOT_REPO_ROOT="$tree" "$binary" --check-config 2>&1)"
  rc=$?
  rm -rf "$tree" || { echo "cannot remove the export $tree"; return 1; }
  if [ "$rc" -ne 0 ]; then
    printf '%s\n' "$text"
    return 1
  fi
}

config_replace() {
  local source=$1 staged
  staged="$(mktemp "$HOME_DIR/.config.yaml.switch.XXXXXXXX")" || return 1
  cp -p -- "$source" "$staged" && mv -fT -- "$staged" "$HOME_DIR/config.yaml"
}

config_install() {
  CONFIG_BACKUP="$(mktemp "$HOME_DIR/config.yaml.switch-backup.XXXXXXXX")" || return 1
  cp -p -- "$HOME_DIR/config.yaml" "$CONFIG_BACKUP" || return 1
  log "config backup: $CONFIG_BACKUP"
  CONFIG_INSTALLED=1
  config_replace "$WORK/target-config.yaml" || return 1
  TARGET_HOME="$HOME_DIR"
}

config_restore() {
  [ "$CONFIG_INSTALLED" = 1 ] || return 0
  cp -p -- "$HOME_DIR/config.yaml" "$WORK/new-config.yaml" || return 1
  config_replace "$CONFIG_BACKUP" || return 1
  log "restored config backup: $CONFIG_BACKUP"
}

config_restore_new() {
  [ "$CONFIG_INSTALLED" = 1 ] || return 0
  config_replace "$WORK/new-config.yaml"
}
