# Cleanup helper for an isolated desktop. It runs in its own session, so it survives
# when the process that owns the desktop dies (even by SIGKILL).
#
#   watchdog run RUNTIME_DIR BASE_DIR   waits for stdin to reach end of file, then cleans up
#   watchdog check DIR                  exits 0 if DIR is a directory we created
#
# While waiting, stdin may carry lines of the form "leader PID" (the process group leader).
# Cleanup never selects processes by name: only by the private runtime dir in their
# environment, plus the group of the leader if that is still ours.

# A directory is ours when it has a plain absolute path, is a real directory owned by
# us, is named gdm-*, and holds a marker file that names its own path.
owned() {
    case $1 in
        /*) ;;
        *) return 1 ;;
    esac
    case $1 in
        *[!A-Za-z0-9._/-]* | *..*) return 1 ;;
    esac
    case ${1##*/} in
        gdm-?*) ;;
        *) return 1 ;;
    esac
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    [ -f "$1/.gdm-owned" ] && [ ! -L "$1/.gdm-owned" ] || return 1
    [ "$(cat "$1/.gdm-owned")" = "$1" ] || return 1
    [ "$(stat -c %u "$1")" = "$(id -u)" ]
}

# Prints the pids of processes whose environment has XDG_RUNTIME_DIR=$1 (exact match).
users_of() {
    grep -a -z -l -x -F -s "XDG_RUNTIME_DIR=$1" /proc/[0-9]*/environ 2>/dev/null |
        while read -r file; do
            pid=${file#/proc/}
            pid=${pid%/environ}
            [ "$pid" = "$$" ] || echo "$pid"
        done
}

unmount_below() {
    while read -r _ point _; do
        case $point in
            "$1" | "$1"/*)
                fusermount3 -u -z "$point" 2>/dev/null || fusermount -u -z "$point" 2>/dev/null
                ;;
        esac
    done </proc/self/mounts
}

cleanup() {
    rt=$1
    base=$2
    leader=$3
    if [ -n "$leader" ] && grep -a -z -q -x -F -s "XDG_RUNTIME_DIR=$rt" "/proc/$leader/environ" 2>/dev/null; then
        kill -s KILL -- "-$leader" 2>/dev/null
    fi
    # Apps may start their own session, so go through the environment, and repeat
    # because a dying process can have started another one.
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        pids=$(users_of "$rt")
        [ -n "$pids" ] || break
        # shellcheck disable=SC2086 # one word per pid
        kill -s KILL $pids 2>/dev/null
        sleep 0.1
    done
    owned "$rt" && unmount_below "$rt"
    owned "$base" && unmount_below "$base"
    owned "$rt" && rm -rf --one-file-system -- "$rt"
    owned "$base" && rm -rf --one-file-system -- "$base"
    return 0
}

case ${1:-} in
    check)
        owned "${2:-}"
        ;;
    run)
        rt=${2:-}
        base=${3:-}
        owned "$rt" && owned "$base" || exit 2
        leader=
        while read -r word value; do
            [ "$word" = leader ] && leader=$value
        done
        cleanup "$rt" "$base" "$leader"
        ;;
    *)
        echo "usage: watchdog run RUNTIME_DIR BASE_DIR | watchdog check DIR" >&2
        exit 2
        ;;
esac
