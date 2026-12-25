#!/usr/bin/env bash
# Launch a disposable Wayland compositor without inheriting host sockets or settings.
set -euo pipefail

run_in_session() {
    local compositor=$1 shell_pid display
    shift
    export GDK_BACKEND=wayland QT_QPA_PLATFORM=wayland ATSPI_DBUS_IMPLEMENTATION=dbus-daemon
    export XDG_SESSION_TYPE=wayland
    dbus-daemon --config-file=/session/system.conf --fork
    # Both compositor portal backends need PipeWire for screen sharing. The
    # bounded PID namespace stops these services with the compositor.
    pipewire >"$XDG_RUNTIME_DIR/pipewire.log" 2>&1 &
    wireplumber >"$XDG_RUNTIME_DIR/wireplumber.log" 2>&1 &
    case "$compositor" in
        gnome)
            export XDG_CURRENT_DESKTOP=GNOME GNOME_SHELL_SESSION_MODE=gnome WAYLAND_DISPLAY=isolated-wayland
            local -a monitors=(--virtual-monitor "$A11Y_ISOLATED_MONITOR")
            if [[ $A11Y_ISOLATED_OUTPUTS == 2 ]]; then monitors+=(--virtual-monitor 1024x768); fi
            gnome-shell --wayland --no-x11 --headless --wayland-display "$WAYLAND_DISPLAY" "${monitors[@]}" \
                >"$XDG_RUNTIME_DIR/compositor.log" 2>&1 &
            shell_pid=$!
            ;;
        sway)
            export XDG_CURRENT_DESKTOP=sway WLR_BACKENDS=headless WLR_RENDERER=pixman
            export WLR_HEADLESS_OUTPUTS="$A11Y_ISOLATED_OUTPUTS"
            cat >"$XDG_RUNTIME_DIR/sway.conf" <<CONFIG
output HEADLESS-1 mode 1280x800 position 0 0 scale $A11Y_ISOLATED_SCALE
output HEADLESS-2 mode 1024x768 position $((1280 / A11Y_ISOLATED_SCALE)) 0 scale 1
swaybg_command -
xwayland disable
CONFIG
            sway -c "$XDG_RUNTIME_DIR/sway.conf" >"$XDG_RUNTIME_DIR/compositor.log" 2>&1 &
            shell_pid=$!
            ;;
        *) return 2 ;;
    esac
    if [[ $compositor == gnome ]]; then
        dbus-update-activation-environment XDG_CURRENT_DESKTOP XDG_SESSION_TYPE GDK_BACKEND WAYLAND_DISPLAY
    fi
    local started=$SECONDS
    until (( SECONDS - started >= 12 )); do
        if [[ $compositor == sway ]]; then
            for display in "$XDG_RUNTIME_DIR"/wayland-*; do
                if [[ -S $display ]]; then export WAYLAND_DISPLAY=${display##*/}; break; fi
            done
            for display in "$XDG_RUNTIME_DIR"/sway-ipc.*.sock; do
                if [[ -S $display ]]; then export SWAYSOCK=$display; break; fi
            done
        fi
        if [[ -n ${WAYLAND_DISPLAY:-} && -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]] &&
            [[ $compositor != sway || -n ${SWAYSOCK:-} ]]; then break; fi
        if ! kill -0 "$shell_pid" 2>/dev/null; then break; fi
        sleep .05
    done
    if [[ -z ${WAYLAND_DISPLAY:-} || ! -S $XDG_RUNTIME_DIR/$WAYLAND_DISPLAY ]]; then
        cat "$XDG_RUNTIME_DIR/compositor.log" >&2
        return 1
    fi
    dbus-update-activation-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE GDK_BACKEND ATSPI_DBUS_IMPLEMENTATION
    if [[ $compositor == gnome ]]; then
        gdbus wait --session --timeout 8 org.gnome.Mutter.DisplayConfig
        gsettings set org.gnome.desktop.interface toolkit-accessibility true
        gsettings set org.gnome.desktop.interface enable-animations false
    fi
    "$@"
}

if [[ ${1:-} == --inside ]]; then
    shift
    run_in_session "$@"
    exit
fi
if (( $# == 0 )); then
    echo "Usage: A11Y_WAYLAND_ROOT=/path/to/arch-root $0 CMD [ARG ...]" >&2
    exit 2
fi
root=${A11Y_WAYLAND_ROOT:?set A11Y_WAYLAND_ROOT to the extracted Arch desktop root}
compositor=${A11Y_ISOLATED_WAYLAND_COMPOSITOR:-gnome}
monitors=${A11Y_ISOLATED_OUTPUTS:-1}
scale=${A11Y_ISOLATED_SCALE:-1}
[[ $monitors == 1 || $monitors == 2 ]] && [[ $scale == 1 || $scale == 2 ]] || exit 2
here=$(cd -- "$(dirname -- "$0")"; pwd)
worktree=$(dirname -- "$here")
# Keep the session bus and compositor separate even when a command crashes.
# The PID namespace kills its descendants, including services started by D-Bus.
base=${A11Y_ISOLATED_RUNTIME_PARENT:-/var/tmp/aw-$(id -u)}
mkdir -p -- "$base"
run=$(mktemp -d -- "$base/a11y-wayland.XXXXXX")
trap 'rm -rf --one-file-system -- "$run"' EXIT
mkdir -m 700 -- "$run"/{runtime,home,config,data,cache,state}
dbus-uuidgen >"$run/machine-id"
printf 'root:x:0:0:root:/root:/bin/bash\na11y:x:%s:%s:Isolated desktop:/session/home:/bin/bash\n' "$(id -u)" "$(id -g)" >"$run/passwd"
printf 'root:x:0:\na11y:x:%s:\n' "$(id -g)" >"$run/group"
sed -e 's@unix:tmpdir=/tmp@unix:tmpdir=/session/runtime@' \
    -e 's@<includedir>session.d@<includedir>/usr/share/dbus-1/session.d@' \
    "$root/usr/share/dbus-1/session.conf" >"$run/session.conf"
sed 's@unix:dir=/tmp@unix:dir=/session/runtime@' \
    "$root/usr/share/defaults/at-spi2/accessibility.conf" >"$run/accessibility.conf"
cat >"$run/system.conf" <<'CONFIG'
<busconfig>
  <type>system</type>
  <listen>unix:path=/session/runtime/system-bus</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONFIG
font_mount=()
if [[ ${A11Y_ISOLATED_NO_BANNER_FONT:-0} == 1 ]]; then
    font_mount+=(--tmpfs /usr/share/fonts)
fi
# The disposable root shares no host home, devices, user bus, or desktop socket.
# Glycin loaders stay inside this namespace instead of nesting another user namespace.
# OMP's native desktop locks use absolute /tmp paths. Use a private mount;
# TMPDIR still points at /session/runtime for screenshots and other artifacts.
bwrap --unshare-all --die-with-parent --tmpfs / --size 8388608 --tmpfs /tmp --proc /proc --dev /dev \
    --ro-bind "$root/usr" /usr --ro-bind "$root/etc" /etc "${font_mount[@]}" \
    --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib /lib64 \
    --ro-bind "$run/machine-id" /var/lib/dbus/machine-id \
    --ro-bind "$run/passwd" /etc/passwd --ro-bind "$run/group" /etc/group \
    --ro-bind "$run/accessibility.conf" /usr/share/defaults/at-spi2/accessibility.conf \
    --bind "$run" /session --ro-bind "$worktree" "$worktree" --chdir "$worktree" \
    --clearenv --setenv PATH /usr/bin --setenv LC_ALL C.UTF-8 --setenv USER a11y \
    --setenv HOME /session/home --setenv XDG_RUNTIME_DIR /session/runtime \
    --setenv XDG_CONFIG_HOME /session/config --setenv XDG_DATA_HOME /session/data \
    --setenv XDG_CACHE_HOME /session/cache --setenv XDG_STATE_HOME /session/state \
    --setenv TMPDIR /session/runtime --setenv A11Y_AUTOPILOT_LOCK_FILE /session/runtime/input.lock \
    --setenv DBUS_SYSTEM_BUS_ADDRESS unix:path=/session/runtime/system-bus \
    --setenv GLYCIN_DISABLE_SANDBOX i-know-the-risks \
    --setenv A11Y_ISOLATED_OUTPUTS "$monitors" --setenv A11Y_ISOLATED_SCALE "$scale" \
    --setenv A11Y_ISOLATED_MONITOR "${A11Y_ISOLATED_MONITOR:-1280x800}" \
    --setenv A11Y_WAYLAND_PROBE_CHILD 1 \
    -- dbus-run-session --config-file=/session/session.conf -- "$here/isolated_gnome.sh" --inside "$compositor" "$@" || {
        status=$?
        for log in "$run"/runtime/{compositor,pipewire,wireplumber}.log; do
            [[ ! -f $log ]] || tail -25 -- "$log" >&2
        done
        exit "$status"
    }
