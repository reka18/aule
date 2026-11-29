#!/bin/bash
# packaging/install.sh: install aulë as a system service (systemd on Linux,
# launchd on macOS).
#
#   cargo build --release && sudo bash packaging/install.sh
#
# Installs the binary to /usr/local/bin, the service definition, and
# /etc/aule (with a root-only secrets directory). Creates group `aule`: its
# members can run `aule status` and `aule drain`. Doesn't start the service;
# `sudo aule init` writes the config and starts it.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${1:-target/release/aule}
[ "$(id -u)" -eq 0 ] || { echo "run with sudo"; exit 1; }
[ -x "$BIN" ] || { echo "no binary at $BIN; run cargo build --release first"; exit 1; }

install -d -m 755 /usr/local/bin
install -m 755 "$BIN" /usr/local/bin/aule
install -d -m 755 /etc/aule
install -d -m 700 /etc/aule/secrets

case "$(uname -s)" in
  Linux)
    getent group aule >/dev/null || groupadd --system aule
    install -m 644 packaging/systemd/aule.service /etc/systemd/system/aule.service
    systemctl daemon-reload
    ;;
  Darwin)
    if ! dseditgroup -o read aule >/dev/null 2>&1; then
      # An id that is neither a uid nor a gid, from 600 up (as aule init
      # picks for job users); dseditgroup's own pick is often the first
      # user's uid.
      id=600
      while dscl . -search /Users UniqueID "$id" | grep -q . ||
            dscl . -search /Groups PrimaryGroupID "$id" | grep -q .; do
        id=$((id + 1))
      done
      dseditgroup -o create -r "aulë control" -i "$id" aule
    fi
    install -m 644 -o root -g wheel packaging/launchd/io.github.reka18.aule.plist \
      /Library/LaunchDaemons/io.github.reka18.aule.plist
    ;;
  *)
    echo "unsupported OS: $(uname -s)"; exit 1
    ;;
esac

echo "installed $(/usr/local/bin/aule --version)"
echo "next: sudo aule init     (adds a pool step by step, then starts aulë)"
