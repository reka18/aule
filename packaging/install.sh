#!/bin/bash
# packaging/install.sh: install aulë as a systemd service.
#
#   cargo build --release && sudo bash packaging/install.sh
#
# Installs the binary to /usr/local/bin, the unit to /etc/systemd/system,
# and /etc/aule (with a root-only secrets directory). Creates group `aule`:
# its members can run `aule status` and `aule drain`. Doesn't start the
# service; `sudo aule init` writes the config and starts it.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${1:-target/release/aule}
[ "$(id -u)" -eq 0 ] || { echo "run with sudo"; exit 1; }
[ -x "$BIN" ] || { echo "no binary at $BIN; run cargo build --release first"; exit 1; }

install -m 755 "$BIN" /usr/local/bin/aule
getent group aule >/dev/null || groupadd --system aule
install -d -m 755 /etc/aule
install -d -m 700 /etc/aule/secrets
install -m 644 packaging/systemd/aule.service /etc/systemd/system/aule.service
systemctl daemon-reload

echo "installed $(/usr/local/bin/aule --version)"
echo "next: sudo aule init     (adds a pool step by step, then starts aulë)"
