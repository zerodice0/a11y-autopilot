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
for program in Xvfb openbox xauth dbus-run-session setsid xprop mkfifo timeout pidwait stat; do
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
            sleep 3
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

display_taken() {
    [[ -e /tmp/.X$1-lock || -L /tmp/.X$1-lock || -e /tmp/.X11-unix/X$1 || -L /tmp/.X11-unix/X$1 ]] ||
        grep -q " @/tmp/\\.X11-unix/X$1$" /proc/net/unix
}

stop_desktop() {
    local status=$? pid lock socket owner xstatus=0
    for pid in "${wm:-}" "${xserver:-}"; do
        [[ -z $pid ]] || kill -TERM "$pid" 2>/dev/null || :
    done
    if [[ -n $xserver ]]; then
        printf '%s\n' "$xserver" >"$XDG_RUNTIME_DIR/xvfb.pid"
        if ! timeout 2 pidwait -F "$XDG_RUNTIME_DIR/xvfb.pid" 2>/dev/null &&
            grep -Fzxq -- "$XAUTHORITY" "/proc/$xserver/cmdline" 2>/dev/null; then
            printf 'isolated_x11: terminating the unresponsive private Xvfb\n' >&3
            kill -KILL "$xserver" 2>/dev/null || :
        fi
        wait "$xserver" 2>/dev/null || xstatus=$?
        if [[ -n $lock_id ]]; then
            lock=/tmp/.X${DISPLAY#:}-lock
            socket=/tmp/.X11-unix/X${DISPLAY#:}
            # Never unlink entries that were replaced since this server started.
            if [[ -f $lock && ! -L $lock ]] && { read -r owner <"$lock"; } 2>/dev/null &&
                [[ $owner == "$xserver" && $(stat -c '%d:%i' -- "$lock" 2>/dev/null) == "$lock_id" ]]; then
                if [[ -S $socket && $(stat -c '%d:%i' -- "$socket" 2>/dev/null) == "$socket_id" ]]; then
                    rm -f -- "$socket"
                fi
                rm -f -- "$lock"
            fi
        fi
    fi
    [[ -z $wm ]] || wait "$wm" 2>/dev/null || :
    if [[ ${A11Y_X11_CHECK_SHUTDOWN:-} == 1 ]]; then
        printf 'isolated_x11: Xvfb exit=%s\n' "$xstatus" >&3
        cat -- "$XDG_RUNTIME_DIR/xvfb.log" >&3
        if grep -Eqi 'corrupt|segmentation fault|double free|fatal server error|AddressSanitizer|backtrace|assertion.*failed' "$XDG_RUNTIME_DIR/xvfb.log"; then
            ((xstatus != 0)) || xstatus=1
        fi
        ((status != 0)) || status=$xstatus
        exit "$status"
    fi
}

run_desktop() {
    local group=$1 started display cookie owner status
    local -a wm_args=()
    shift
    wm= xserver= lock_id= socket_id=
    trap stop_desktop EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    # The controller holds the sole writer. EOF also handles its SIGKILL.
    (
        trap '' HUP INT TERM
        read -r _ <&8 || :
        kill -TERM -- "-$group" 2>/dev/null || :
        sleep 3
        kill -KILL -- "-$group" 2>/dev/null || :
    ) &
    exec 8<&-

    cookie=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
    [[ ${#cookie} == 32 ]] || return 1
    : >"$XAUTHORITY"
    chmod 600 -- "$XAUTHORITY" || return 1
    # An explicit display makes Xvfb reserve the number with the X server lock.
    for ((display=100; display<=255; display++)); do
        display_taken "$display" && continue
        export DISPLAY=":$display"
        xauth add "$DISPLAY" MIT-MAGIC-COOKIE-1 "$cookie" || return 1
        Xvfb "$DISPLAY" -auth "$XAUTHORITY" -nolisten tcp -noreset -screen 0 1280x800x24 \
            >"$XDG_RUNTIME_DIR/xvfb.log" 2>&1 &
        xserver=$!
        started=$SECONDS
        while kill -0 "$xserver" 2>/dev/null; do
            if [[ -S /tmp/.X11-unix/X$display ]] &&
                { read -r owner </tmp/.X"$display"-lock; } 2>/dev/null && [[ $owner == "$xserver" ]]; then
                break 2
            fi
            if ((SECONDS - started >= 10)); then
                printf 'isolated_x11: Xvfb did not open display %s within 10 s\n' "$DISPLAY" >&3
                cat -- "$XDG_RUNTIME_DIR/xvfb.log" >&3
                return 1
            fi
            sleep 0.05
        done
        wait "$xserver" 2>/dev/null || :
        xserver=
        if ! display_taken "$display" && ! grep -q 'Server is already active' "$XDG_RUNTIME_DIR/xvfb.log"; then
            cat -- "$XDG_RUNTIME_DIR/xvfb.log" >&3
            return 1
        fi
    done
    if [[ -z $xserver ]]; then
        printf 'isolated_x11: no free X11 display from :100 to :255\n' >&3
        return 1
    fi
    lock_id=$(stat -c '%d:%i' -- "/tmp/.X$display-lock") || return 1
    socket_id=$(stat -c '%d:%i' -- "/tmp/.X11-unix/X$display") || return 1
    printf '%s\n' "$display" >"$XDG_RUNTIME_DIR/display"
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
    if ((status)) && { ! kill -0 "$xserver" 2>/dev/null || ! kill -0 "$wm" 2>/dev/null; }; then
        cat -- "$XDG_RUNTIME_DIR/xvfb.log" "$XDG_RUNTIME_DIR/openbox.log" >&3
    fi
    return "$status"
}
export -f display_taken stop_desktop run_desktop

mkfifo -m 600 "$runtime/lifeline" || exit 1
exec 7<>"$runtime/lifeline" 8<"$runtime/lifeline"
set +m
exec 4<&0
setsid bash -c 'exec dbus-run-session -- bash -c "$1" isolated-x11 "$BASHPID" "${@:2}"' \
    isolated-launch 'run_desktop "$@"' "$@" \
    <&4 4<&- 7>&- 3>&2 2>"$runtime/dbus.log" &
session_pid=$!
exec 4<&- 8<&-
wait "$session_pid"
status=$?
session_done=1
if ((status)) && [[ ! -s $runtime/display ]]; then
    cat -- "$runtime/dbus.log" >&2
fi
exit "$status"
