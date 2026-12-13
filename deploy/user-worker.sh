#!/bin/bash
# Run on the worker with a matching release binary piped to stdin.
set -euo pipefail
umask 077
dir="$HOME/.local/lib/kiln"
cfg="$HOME/.config/kiln/worker.toml"
mkdir -p "$dir" "$(dirname "$cfg")"
tmp=$(mktemp "$dir/.incoming.XXXXXXXX")
cat > "$tmp"
echo "$1  $tmp" | sha256sum -c -
chmod 700 "$tmp"
mv "$tmp" "$dir/kiln"
if [[ ! -e "$cfg" ]]; then
  printf 'rootfs = "/"\ntimeout = 300\n' > "$cfg"
fi
cat /etc/hostname
