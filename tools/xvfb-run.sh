#!/bin/sh
# Run a command on a private headless X display, then stop the display.
#
#   tools/xvfb-run.sh [-s "-screen 0 <W>x<H>x<D>"] <command> [arguments...]
#
# For GUI tests and runs, in place of `xvfb-run -a`. That picks the first
# display number without a lock file in /tmp and only then starts Xvfb, so
# jobs started at about the same time pick the same number and all but one
# Xvfb exit. Debian's xvfb-run then tries the next number; Arch's does not
# notice, runs the command on the other job's display, and that display
# stops when the other job ends (a test then fails with XOpenDisplayFailed).
#
# Here each try starts Xvfb on a number, and Xvfb's lock file decides: the
# loser exits and the next number is tried. Each run starts at a number of
# its own (from its process id), so runs started together seldom try the
# same one. Xvfb signals USR1 to this shell once it accepts connections.
# Not -displayfd: with it Xvfb ignores lock files, and takes over a display
# that only has one, as XWayland's :0 under Hyprland.
#
# The default screen is 1600x1000x24; -s replaces it, as xvfb-run's does,
# but takes only screen settings (-screen and -dpi with their numbers): the
# display, its lock, its access control (-ac, -auth) and its listeners stay
# the script's. GTK and winit are kept off a Wayland desktop the command was
# started from: WAYLAND_DISPLAY and WAYLAND_SOCKET are unset, and
# GDK_BACKEND is x11 (GTK would otherwise try the wayland-0 socket).
set -euf

screen='-screen 0 1600x1000x24'
refuse_screen() {
    echo "$0: -s takes only -screen and -dpi settings (\"-screen <n> <W>x<H>x<D>\", \"-dpi <n>\"), not \"$screen\"" >&2
    exit 2
}
# Whether $2 is exactly a match of the extended regular expression $1.
matches() { printf '%s\n' "$2" | grep -Eqx "$1"; }

if [ "${1-}" = -s ]; then
    screen=${2:?"-s needs Xvfb's arguments"}
    shift 2
    # Whole settings only, at least one: each -screen with its number and
    # size (Xvfb needs the depth too), each -dpi with its value.
    expect=option
    settings=0
    for argument in $screen; do
        case $expect in
        option)
            case $argument in
            -screen) expect=number ;;
            -dpi) expect=dpi ;;
            *) refuse_screen ;;
            esac
            ;;
        number)
            matches '[0-9]+' "$argument" || refuse_screen
            expect=size
            ;;
        size)
            matches '[1-9][0-9]*x[1-9][0-9]*x[1-9][0-9]*' "$argument" || refuse_screen
            expect=option settings=$((settings + 1))
            ;;
        dpi)
            matches '[1-9][0-9]*' "$argument" || refuse_screen
            expect=option settings=$((settings + 1))
            ;;
        esac
    done
    [ "$expect" = option ] && [ "$settings" -gt 0 ] || refuse_screen
fi
if [ $# -eq 0 ]; then
    echo "usage: $0 [-s \"-screen 0 <W>x<H>x<D>\"] <command> [arguments...]" >&2
    exit 2
fi

dir=$(mktemp -d "${TMPDIR:-/tmp}/om-xvfb.XXXXXX")
pid=
stop() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" 2>/dev/null || :
    fi
    rm -rf "$dir"
}
trap stop EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
ready=
trap 'ready=1' USR1

cookie=$(mcookie)
: >"$dir/auth"
# Among :200 to :299, clear of desktops' displays and of xvfb-run's (from
# :99).
number=$((200 + $$ % 100))
tries=0
while :; do
    if [ "$tries" -ge 100 ]; then
        echo "$0: no free X display from :200 to :299" >&2
        exit 1
    fi
    tries=$((tries + 1))
    if [ -e "/tmp/.X$number-lock" ] || [ -e "/tmp/.X11-unix/X$number" ]; then
        number=$((200 + (number - 199) % 100))
        continue
    fi
    xauth -q -f "$dir/auth" add ":$number" . "$cookie"
    # Started with USR1 ignored, Xvfb signals its parent when it is ready.
    # $screen is a list of arguments.
    # shellcheck disable=SC2086
    (
        trap '' USR1
        exec Xvfb ":$number" -noreset -nolisten tcp -auth "$dir/auth" $screen 2>"$dir/log"
    ) &
    pid=$!
    waited=0
    while [ -z "$ready" ] && kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge 600 ]; then
            echo "$0: Xvfb :$number did not start in 60 s" >&2
            exit 1
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    if [ -n "$ready" ]; then
        break
    fi
    # Another server holds the number or its lock (every lock file message
    # is such a race), or Xvfb failed.
    wait "$pid" 2>/dev/null || :
    pid=
    if ! grep -Eq 'already (active|running)|lock file' "$dir/log"; then
        echo "$0: Xvfb :$number did not start:" >&2
        tail -n 5 "$dir/log" >&2
        exit 1
    fi
    number=$((200 + (number - 199) % 100))
done

unset WAYLAND_DISPLAY WAYLAND_SOCKET
DISPLAY=:$number XAUTHORITY=$dir/auth GDK_BACKEND=x11
export DISPLAY XAUTHORITY GDK_BACKEND
status=0
"$@" || status=$?
exit "$status"
