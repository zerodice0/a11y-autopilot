#!/usr/bin/env bash
# Run one command with a private Wayland compositor, session bus and AT-SPI bus.

if (($# == 0)); then
    printf 'Usage: %s CMD [ARG ...]\n' "$0" >&2
    exit 2
fi
for program in kwin_wayland dbus-run-session setsid mountpoint; do
    if ! command -v "$program" >/dev/null; then
        printf 'isolated_session: %s is required for the isolated desktop\n' "$program" >&2
        exit 1
    fi
done

# The portal backend and optional PipeWire daemon must inherit the private desktop.
if [[ ${A11Y_ISOLATED_PORTALS:-0} == 1 ]]; then
    for program in dbus-update-activation-environment pipewire; do
        command -v "$program" >/dev/null || {
            printf 'isolated_session: %s is required with A11Y_ISOLATED_PORTALS=1\n' "$program" >&2
            exit 1
        }
    done
fi

# Wayland and D-Bus use Unix sockets, so keep the runtime path short.
runtime=$(mktemp -d "${TMPDIR:-/var/tmp}/a11y-iso.XXXXXX") || exit 1
export XDG_RUNTIME_DIR="$runtime" ATSPI_DBUS_IMPLEMENTATION=dbus-daemon XDG_CURRENT_DESKTOP=none
export XDG_SESSION_TYPE=wayland A11Y_AUTOPILOT_LOCK_FILE="$runtime/input.lock"
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS DBUS_SESSION_BUS_PID SESSION_MANAGER
unset AT_SPI_BUS_ADDRESS NO_AT_BRIDGE
unset XAUTHORITY PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR UMBRIEL_SOCKET LIBEI_SOCKET
unset A11Y_AUTOPILOT_NATIVE_HOSTS_DIR A11Y_AUTOPILOT_RELAY_SOCKET
if [[ ${A11Y_ISOLATED_PORTALS:-0} == 1 ]]; then
    export XDG_CURRENT_DESKTOP=KDE
    export XDG_CONFIG_HOME="$runtime/config" XDG_DATA_HOME="$runtime/data"
    export XDG_STATE_HOME="$runtime/state" XDG_CACHE_HOME="$runtime/cache"
    mkdir -p -- "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME"
    # Do not inherit KWin's system input method in seat-delivery tests.
    printf '[Wayland]\nInputMethod=\n' >"$XDG_CONFIG_HOME/kwinrc"
fi
session_pid=
session_done=0

cleanup() {
    local status=$?
    trap '' HUP INT TERM
    if [[ -n $session_pid ]]; then
        # The bus, compositor and clients have a private process group.
        if ((session_done)); then
            kill -TERM -- "-$session_pid" 2>/dev/null || :
        else
            kill -TERM -- "-$session_pid" 2>/dev/null || kill -TERM "$session_pid" 2>/dev/null || :
            sleep 0.2
        fi
        kill -KILL -- "-$session_pid" 2>/dev/null || :
        if ((!session_done)); then
            wait "$session_pid" 2>/dev/null || :
        fi
    fi
    # The documents portal can leave a FUSE mount after the bus exits. Never
    # traverse it while removing files from the private runtime directory.
    fusermount3 -uz -- "$runtime/doc" 2>/dev/null || fusermount -uz -- "$runtime/doc" 2>/dev/null || :
    if mountpoint -q -- "$runtime/doc"; then
        printf 'isolated_session: could not unmount %s/doc; keeping %s\n' "$runtime" "$runtime" >&2
        ((status != 0)) || status=1
        exit "$status"
    fi
    rm -rf --one-file-system -- "$runtime" || { ((status != 0)) || status=1; }
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
chmod 700 -- "$runtime" || exit 1

run_desktop() {
    if [[ ${A11Y_ISOLATED_PORTALS:-0} == 1 ]]; then
        local entry="$XDG_RUNTIME_DIR/start" pipewire_pid
        local input_method=()
        if [[ -n ${A11Y_ISOLATED_INPUT_METHOD:-} ]]; then
            input_method=(--inputmethod "$A11Y_ISOLATED_INPUT_METHOD")
        fi
        {
            printf '#!/usr/bin/env bash\n'
            printf 'export GDK_BACKEND=wayland QT_QPA_PLATFORM=wayland\n'
            printf 'dbus-update-activation-environment WAYLAND_DISPLAY DISPLAY XAUTHORITY QT_QPA_PLATFORM\n'
            printf 'exec'
            printf ' %q' "$@"
            printf ' >&5 2>&3\n'
        } >"$entry"
        chmod 700 "$entry" || return
        pipewire >"$XDG_RUNTIME_DIR/pipewire.log" 2>&1 &
        pipewire_pid=$!
        trap "kill $pipewire_pid 2>/dev/null || :; wait $pipewire_pid 2>/dev/null || :" EXIT
        kwin_wayland --virtual --width 1920 --height 1080 --no-lockscreen --socket wlb \
            --xwayland --scale "${A11Y_ISOLATED_SCALE:-1}" \
            "${input_method[@]}" \
            --output-count "${A11Y_ISOLATED_OUTPUTS:-1}" --exit-with-session "$entry" \
            5>&1 >"$XDG_RUNTIME_DIR/kwin.log" 2>&1 || {
                cat -- "$XDG_RUNTIME_DIR/kwin.log" >&3
                return 1
            }
        return
    fi
    local started=$SECONDS compositor
    kwin_wayland --virtual --width 1920 --height 1080 --no-lockscreen --socket wlb \
        >"$XDG_RUNTIME_DIR/kwin.log" 2>&1 &
    compositor=$!
    trap "kill $compositor 2>/dev/null || :; wait $compositor 2>/dev/null || :" EXIT
    until [[ -S $XDG_RUNTIME_DIR/wlb ]]; do
        if ((SECONDS - started >= 10)) || ! kill -0 "$compositor" 2>/dev/null; then
            printf 'isolated_session: kwin_wayland did not open its Wayland socket within 10 s\n' >&3
            cat -- "$XDG_RUNTIME_DIR/kwin.log" >&3
            return 1
        fi
        sleep 0.05
    done
    export WAYLAND_DISPLAY=wlb GDK_BACKEND=wayland QT_QPA_PLATFORM=wayland
    "$@" 2>&3
}
export -f run_desktop

# Keep daemon diagnostics out of the command's stderr and retain its stdin
# despite the background launch needed to forward signals to the session.
set +m
exec 4<&0
setsid dbus-run-session -- bash -c 'run_desktop "$@"' isolated-desktop "$@" \
    <&4 4<&- 3>&2 2>"$runtime/dbus.log" &
session_pid=$!
exec 4<&-
wait "$session_pid"
status=$?
session_done=1
if ((status)) && [[ ! -e $runtime/kwin.log ]]; then
    cat -- "$runtime/dbus.log" >&2
fi
exit "$status"
