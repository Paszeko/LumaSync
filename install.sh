#!/usr/bin/env bash
# LumaSync macOS & Linux One-Click Installer
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Paszeko/LumaSync/main/install.sh | bash

set -euo pipefail

REPO="Paszeko/LumaSync"
INSTALL_DIR="${HOME}/.local/bin"
BIN_PATH="${INSTALL_DIR}/lumasync"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}" in
  Darwin)
    case "${ARCH}" in
      arm64)  ASSET="lumasync-macos-arm64" ;;
      x86_64) ASSET="lumasync-macos-x86_64" ;;
      *) echo "Unsupported macOS architecture: ${ARCH}" >&2; exit 1 ;;
    esac
    ;;
  Linux)
    case "${ARCH}" in
      x86_64)        ASSET="lumasync-linux-x86_64" ;;
      aarch64|arm64) ASSET="" ;;
      *) echo "Unsupported Linux architecture: ${ARCH}" >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "Unsupported OS: ${OS}. For Windows, use install.ps1." >&2
    exit 1
    ;;
esac

echo "Installing LumaSync (${ASSET:-local-build}) to ${BIN_PATH} ..."
mkdir -p "${INSTALL_DIR}"

# Stop any running instance cleanly so display gamma restores first
if [ "${OS}" = "Darwin" ]; then
  PLIST="${HOME}/Library/LaunchAgents/com.paszeko.lumasync.plist"
  if [ -f "${PLIST}" ]; then
    launchctl bootout "gui/$(id -u)" "${PLIST}" >/dev/null 2>&1 || launchctl unload "${PLIST}" >/dev/null 2>&1 || true
  fi
elif [ "${OS}" = "Linux" ]; then
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user stop lumasync.service >/dev/null 2>&1 || true
  fi
fi
pkill -TERM -x lumasync >/dev/null 2>&1 || true
sleep 0.4

# Use local release build if run from a cloned repo; otherwise download latest GitHub Release
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"
if [ -n "${SCRIPT_DIR}" ] && [ -f "${SCRIPT_DIR}/target/release/lumasync" ]; then
  echo "Using local build: ${SCRIPT_DIR}/target/release/lumasync"
  cp -f "${SCRIPT_DIR}/target/release/lumasync" "${BIN_PATH}"
else
  if [ -z "${ASSET}" ]; then
    echo "No prebuilt ${OS} ${ARCH} release asset is published yet." >&2
    echo "Build locally with: cargo build --release && ./install.sh" >&2
    exit 1
  fi
  URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
  echo "Downloading ${URL} ..."
  curl -fsSL "${URL}" -o "${BIN_PATH}"
fi
chmod +x "${BIN_PATH}"

if [ "${OS}" = "Darwin" ]; then
  PLIST_DIR="${HOME}/Library/LaunchAgents"
  PLIST="${PLIST_DIR}/com.paszeko.lumasync.plist"
  mkdir -p "${PLIST_DIR}" "${HOME}/Library/Logs/LumaSync"
  cat > "${PLIST}" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.paszeko.lumasync</string>
  <key>ProgramArguments</key>
  <array>
    <string>${BIN_PATH}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>${HOME}/Library/Logs/LumaSync/launchd.out.log</string>
  <key>StandardErrorPath</key>
  <string>${HOME}/Library/Logs/LumaSync/launchd.err.log</string>
</dict>
</plist>
EOF
  launchctl bootstrap "gui/$(id -u)" "${PLIST}" >/dev/null 2>&1 || launchctl load -w "${PLIST}"
  echo ""
  echo "LumaSync installed and started on macOS!"
  echo "  Binary:      ${BIN_PATH}"
  echo "  Config:      ${HOME}/Library/Application Support/LumaSync/config.toml"
  echo "  Logs:        ${HOME}/Library/Logs/LumaSync/lumasync.log"
  echo "  Autostart:   Enabled (LaunchAgent: com.paszeko.lumasync)"
  echo "  Reload cfg:  killall -HUP lumasync"
else
  if command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
    UNIT_DIR="${HOME}/.config/systemd/user"
    UNIT="${UNIT_DIR}/lumasync.service"
    mkdir -p "${UNIT_DIR}"
    cat > "${UNIT}" <<EOF
[Unit]
Description=LumaSync - Solar/Weather Theme, Circadian Filter & DDC/CI Brightness
After=graphical-session.target

[Service]
ExecStart=${BIN_PATH}
ExecReload=/bin/kill -HUP \$MAINPID
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF
    systemctl --user daemon-reload
    systemctl --user enable --now lumasync.service
    AUTOSTART_INFO="Enabled (systemd --user: lumasync.service)"
  else
    AUTOSTART_DIR="${HOME}/.config/autostart"
    mkdir -p "${AUTOSTART_DIR}"
    cat > "${AUTOSTART_DIR}/lumasync.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=LumaSync
Exec=${BIN_PATH}
X-GNOME-Autostart-enabled=true
NoDisplay=true
EOF
    nohup "${BIN_PATH}" >/dev/null 2>&1 &
    AUTOSTART_INFO="Enabled (XDG autostart: ~/.config/autostart/lumasync.desktop)"
  fi
  echo ""
  echo "LumaSync installed and started on Linux!"
  echo "  Binary:      ${BIN_PATH}"
  echo "  Config:      \${XDG_CONFIG_HOME:-\$HOME/.config}/lumasync/config.toml"
  echo "  Logs:        \${XDG_STATE_HOME:-\$HOME/.local/state}/lumasync/lumasync.log"
  echo "  Autostart:   ${AUTOSTART_INFO}"
  echo "  Reload cfg:  pkill -HUP -x lumasync"
fi
