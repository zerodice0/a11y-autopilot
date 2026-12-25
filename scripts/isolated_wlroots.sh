#!/usr/bin/env bash
# Run one command on a headless sway compositor hosted by the isolated Arch root.
set -euo pipefail
exec env A11Y_ISOLATED_WAYLAND_COMPOSITOR=sway "$(dirname -- "$0")/isolated_gnome.sh" "$@"
