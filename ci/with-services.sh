#!/usr/bin/env bash
# Runs a command with the services a container lacks: a private system bus with a
# mock logind, a private XDG_RUNTIME_DIR, PipeWire and WirePlumber.
# Usage: ci/with-services.sh COMMAND [ARGS...]
set -euo pipefail

if [ "$#" -eq 0 ]; then
    echo "usage: $0 COMMAND [ARGS...]" >&2
    exit 2
fi

work=$(mktemp -d /tmp/gdm-services.XXXXXX)
pids=()

# shellcheck disable=SC2329 # called by the EXIT trap
cleanup() {
    local i
    for ((i = ${#pids[@]} - 1; i >= 0; i--)); do
        kill "${pids[i]}" 2>/dev/null || true
    done
    for pid in "${pids[@]}"; do
        wait "$pid" 2>/dev/null || true
    done
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# wait_for DESCRIPTION LOG COMMAND...: polls up to 30 s, prints the log on timeout.
wait_for() {
    local what=$1 log=$2 i
    shift 2
    for ((i = 0; i < 300; i++)); do
        if "$@" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.1
    done
    echo "timed out waiting for $what" >&2
    [ -z "$log" ] || sed 's/^/    /' "$log" >&2 || true
    exit 1
}

# start NAME COMMAND...: runs a service in the background with its output in $work/NAME.log.
start() {
    local name=$1
    shift
    "$@" >"$work/$name.log" 2>&1 &
    pids+=("$!")
}

# shellcheck disable=SC2329 # called through wait_for
bus_name_owned() { # bus-flag name
    [ "$(gdbus call "$1" --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
        --method org.freedesktop.DBus.NameHasOwner "$2")" = "(true,)" ]
}

export XDG_RUNTIME_DIR="$work/runtime"
mkdir -m 700 "$XDG_RUNTIME_DIR"
# Nothing started here may reach a session bus of the machine it runs on.
unset DBUS_SESSION_BUS_ADDRESS

cat >"$work/system.conf" <<CONF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>system</type>
  <listen>unix:path=$work/system_bus_socket</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF

start system-bus dbus-daemon --nofork --nopidfile --config-file="$work/system.conf"
export DBUS_SYSTEM_BUS_ADDRESS="unix:path=$work/system_bus_socket"
# A socket file exists before its server listens, so these waits connect for real.
wait_for "system bus" "$work/system-bus.log" bus_name_owned --system org.freedesktop.DBus

start logind python3 -m dbusmock --system --template logind
wait_for "mock logind" "$work/logind.log" bus_name_owned --system org.freedesktop.login1

start pipewire pipewire
wait_for "pipewire" "$work/pipewire.log" pw-dump

start wireplumber wireplumber
wait_for "wireplumber" "$work/wireplumber.log" bash -c 'pw-dump | grep -q "WirePlumber"'

# Not `exec`: the trap must run afterwards. The exit status passes through.
status=0
"$@" || status=$?
exit "$status"
