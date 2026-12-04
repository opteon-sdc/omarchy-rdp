#!/usr/bin/env bash
# Builds omarchy-rdp and installs it for the current user:
#   binary -> ~/.local/bin/omarchy-rdp
#   unit   -> ~/.config/systemd/user/omarchy-rdp.service
#   bar    -> ~/.config/omarchy/plugins/io.github.opteon-sdc.omarchy-rdp (Omarchy shell widget)
set -euo pipefail
cd "$(dirname "$0")"

BINDIR="${BINDIR:-$HOME/.local/bin}"
UNITDIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"

cargo build --release --locked
install -Dm755 target/release/omarchy-rdp "$BINDIR/omarchy-rdp"
mkdir -p "$UNITDIR"
sed "s|@BINDIR@|$BINDIR|g" systemd/omarchy-rdp.service > "$UNITDIR/omarchy-rdp.service"
systemctl --user daemon-reload

echo "Installed $BINDIR/omarchy-rdp"

# Status and settings in the Omarchy bar.
PLUGIN_ID=io.github.opteon-sdc.omarchy-rdp
PLUGINDIR="${XDG_CONFIG_HOME:-$HOME/.config}/omarchy/plugins/$PLUGIN_ID"
if [ "${NO_BAR_WIDGET:-}" = "" ] && command -v omarchy >/dev/null 2>&1; then
  rm -rf "$PLUGINDIR"
  mkdir -p "$PLUGINDIR"
  cp -r shell-plugin/. "$PLUGINDIR/"
  omarchy-shell shell rescanPlugins >/dev/null 2>&1 || true
  if ! omarchy plugin list 2>/dev/null | grep -qE "^$PLUGIN_ID +enabled"; then
    omarchy plugin enable "$PLUGIN_ID" --section right >/dev/null || true
  fi
  echo "Installed the bar widget ($PLUGIN_ID)"
fi
if [ ! -f "${XDG_CONFIG_HOME:-$HOME/.config}/omarchy-rdp/credentials.toml" ]; then
  echo
  echo "Next: set the login clients will use, then enable the service:"
  echo "  omarchy-rdp set-password"
fi
echo "  systemctl --user enable --now omarchy-rdp"
