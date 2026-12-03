#!/usr/bin/env bash
# Builds omarchy-rdp and installs it for the current user:
#   binary -> ~/.local/bin/omarchy-rdp
#   unit   -> ~/.config/systemd/user/omarchy-rdp.service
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
if [ ! -f "${XDG_CONFIG_HOME:-$HOME/.config}/omarchy-rdp/credentials.toml" ]; then
  echo
  echo "Next: set the login clients will use, then enable the service:"
  echo "  omarchy-rdp set-password"
fi
echo "  systemctl --user enable --now omarchy-rdp"
