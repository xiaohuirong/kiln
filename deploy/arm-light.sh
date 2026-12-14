#!/usr/bin/bash
# Forced command for the controller's restricted SSH key.
set -euo pipefail
case "${SSH_ORIGINAL_COMMAND:-}" in
  *" worker-status "*) action=worker-status ;;
  *" worker-connect "*) action=worker-connect ;;
  *) echo "Expected a Kiln daemon request" >&2; exit 1 ;;
esac
exec "$HOME/.local/lib/kiln/kiln" "$action" "$HOME/.config/kiln/worker.toml"
