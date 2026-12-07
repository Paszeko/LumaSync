#!/usr/bin/env bash
# LumaSync macOS & Linux Uninstaller
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Paszeko/LumaSync/main/uninstall.sh | bash

set -euo pipefail

BIN_PATH="${HOME}/.local/bin/lumasync"
OS="$(uname -s)"

echo "Stopping and uninstalling LumaSync..."

if [ "${OS}" = "Darwin" ]; then
  PLIST="${HOME}/Library/LaunchAgents/com.paszeko.lumasync.plist"
  if [ -f "${PLIST}" ]; then
    launchctl bootout "gui/$(id -u)" "${PLIST}" >/dev/null 2>&1 || launchctl unload "${PLIST}" >/dev/null 2>&1 || true
    rm -f "${PLIST}"
  fi
  CONFIG_HINT="${HOME}/Library/Application Support/LumaSync/config.toml"
elif [ "${OS}" = "Linux" ]; then
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now lumasync.service >/dev/null 2>&1 || true
    rm -f "${HOME}/.config/systemd/user/lumasync.service"
    systemctl --user daemon-reload >/dev/null 2>&1 || true
  fi
  rm -f "${HOME}/.config/autostart/lumasync.desktop"
  CONFIG_HINT="${XDG_CONFIG_HOME:-${HOME}/.config}/lumasync/config.toml"
else
  CONFIG_HINT=""
fi

pkill -TERM -x lumasync >/dev/null 2>&1 || true
sleep 0.3
rm -f "${BIN_PATH}"

echo "LumaSync uninstalled."
if [ -n "${CONFIG_HINT}" ]; then
  echo "Your config was preserved at: ${CONFIG_HINT}"
fi
