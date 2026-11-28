#!/bin/bash
# packaging/install.sh: install aulë as a systemd service.
#
#   cargo build --release && sudo bash packaging/install.sh
#
# Installs the binary to /usr/local/bin, the unit to /etc/systemd/system,
# and /etc/aule (config and a root-only secrets directory). Creates group
# `aule`: its members can run `aule status` and `aule drain`. Doesn't start
# the service and never overwrites an existing config.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${1:-target/release/aule}
[ "$(id -u)" -eq 0 ] || { echo "run with sudo"; exit 1; }
[ -x "$BIN" ] || { echo "no binary at $BIN; run cargo build --release first"; exit 1; }

install -m 755 "$BIN" /usr/local/bin/aule
getent group aule >/dev/null || groupadd --system aule
install -d -m 755 /etc/aule
install -d -m 700 /etc/aule/secrets
if [ ! -e /etc/aule/aule.toml ]; then
  install -m 644 packaging/aule.toml.example /etc/aule/aule.toml
  echo "wrote /etc/aule/aule.toml from the example: edit it"
fi
install -m 644 packaging/systemd/aule.service /etc/systemd/system/aule.service
systemctl daemon-reload

echo "installed $(/usr/local/bin/aule --version)"
echo "next: edit /etc/aule/aule.toml, put each pool's token in /etc/aule/secrets (chmod 600),"
echo "      check with: sudo aule doctor"
echo "      then:       sudo systemctl enable --now aule && aule status"
