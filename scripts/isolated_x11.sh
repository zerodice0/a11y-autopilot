#!/usr/bin/env bash
# Run one command with a private Xvfb, Openbox, session bus and AT-SPI bus.
# Set A11Y_X11_ROOT to use an unpacked package tree instead of installed binaries.

if (($# == 0)); then
    printf 'Usage: %s CMD [ARG ...]\n' "$0" >&2
    exit 2
fi
if [[ -n ${A11Y_X11_ROOT:-} ]]; then
    if [[ $A11Y_X11_ROOT != /* || ! -d $A11Y_X11_ROOT/usr/bin ]]; then
        printf 'isolated_x11: A11Y_X11_ROOT must be an absolute unpacked package root\n' >&2
        exit 1
    fi
    export PATH="$A11Y_X11_ROOT/usr/bin:$PATH"
    export LD_LIBRARY_PATH="$A11Y_X11_ROOT/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export XDG_DATA_DIRS="$A11Y_X11_ROOT/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
fi
for program in Xvfb openbox xauth dbus-run-session setsid xprop; do
    if ! command -v "$program" >/dev/null; then
        printf 'isolated_x11: %s is required for the isolated desktop\n' "$program" >&2
        exit 1
    fi
done

runtime=$(mktemp -d "${TMPDIR:-/var/tmp}/a11y-x11.XXXXXX") || exit 1
export XDG_RUNTIME_DIR="$runtime" ATSPI_DBUS_IMPLEMENTATION=dbus-daemon XDG_CURRENT_DESKTOP=Openbox
export XDG_SESSION_TYPE=x11 GDK_BACKEND=x11 QT_QPA_PLATFORM=xcb GTK_A11Y=atspi
export XDG_CONFIG_HOME="$runtime/config" XAUTHORITY="$runtime/Xauthority"
export A11Y_AUTOPILOT_LOCK_FILE="$runtime/input.lock"
unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET DBUS_SESSION_BUS_ADDRESS DBUS_SESSION_BUS_PID SESSION_MANAGER
unset AT_SPI_BUS_ADDRESS NO_AT_BRIDGE XAUTHLOCALHOSTNAME
session_pid=
session_done=0

cleanup() {
    local status=$?
    trap '' HUP INT TERM
    if [[ -n $session_pid ]]; then
        kill -TERM -- "-$session_pid" 2>/dev/null || :
        if ((!session_done)); then
            sleep 0.2
        fi
        kill -KILL -- "-$session_pid" 2>/dev/null || :
        if ((!session_done)); then
            wait "$session_pid" 2>/dev/null || :
        fi
    fi
    rm -rf --one-file-system -- "$runtime" || { ((status != 0)) || status=1; }
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

run_desktop() {
    local started=$SECONDS server wm display cookie status
    local -a wm_args=()
    cookie=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
    [[ ${#cookie} == 32 ]] || return 1
    # Xvfb reads the cookie before reporting its chosen display; clients need
    # the entry for that display. The temporary :0 entry is in this file only.
    : >"$XAUTHORITY"
    chmod 600 -- "$XAUTHORITY" || return 1
    xauth add :0 MIT-MAGIC-COOKIE-1 "$cookie" || return 1
    Xvfb -displayfd 5 -auth "$XAUTHORITY" -nolisten tcp -noreset -screen 0 1280x800x24 \
        5>"$XDG_RUNTIME_DIR/display" >"$XDG_RUNTIME_DIR/xvfb.log" 2>&1 &
    server=$!
    until read -r display 2>/dev/null <"$XDG_RUNTIME_DIR/display"; do
        if ((SECONDS - started >= 10)) || ! kill -0 "$server" 2>/dev/null; then
            printf 'isolated_x11: Xvfb did not open a display within 10 s\n' >&3
            cat -- "$XDG_RUNTIME_DIR/xvfb.log" >&3
            return 1
        fi
        sleep 0.05
    done
    export DISPLAY=":$display"
    xauth add "$DISPLAY" MIT-MAGIC-COOKIE-1 "$cookie" || return 1
    if [[ -n ${A11Y_X11_ROOT:-} && -f $A11Y_X11_ROOT/etc/xdg/openbox/rc.xml ]]; then
        wm_args=(--config-file "$A11Y_X11_ROOT/etc/xdg/openbox/rc.xml")
    fi
    openbox "${wm_args[@]}" >"$XDG_RUNTIME_DIR/openbox.log" 2>&1 &
    wm=$!
    started=$SECONDS
    until xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id #'; do
        if ((SECONDS - started >= 10)) || ! kill -0 "$wm" 2>/dev/null; then
            printf 'isolated_x11: Openbox did not take over display %s within 10 s\n' "$DISPLAY" >&3
            cat -- "$XDG_RUNTIME_DIR/openbox.log" >&3
            return 1
        fi
        sleep 0.05
    done
    "$@" 2>&3
    status=$?
    if ((status)) && { ! kill -0 "$server" 2>/dev/null || ! kill -0 "$wm" 2>/dev/null; }; then
        cat -- "$XDG_RUNTIME_DIR/xvfb.log" "$XDG_RUNTIME_DIR/openbox.log" >&3
    fi
    kill "$wm" "$server" 2>/dev/null || :
    wait "$wm" "$server" 2>/dev/null || :
    return "$status"
}
export -f run_desktop

set +m
exec 4<&0
setsid dbus-run-session -- bash -c 'run_desktop "$@"' isolated-x11 "$@" \
    <&4 4<&- 3>&2 2>"$runtime/dbus.log" &
session_pid=$!
exec 4<&-
wait "$session_pid"
status=$?
session_done=1
if ((status)) && [[ ! -s $runtime/display ]]; then
    cat -- "$runtime/dbus.log" >&2
fi
exit "$status"
