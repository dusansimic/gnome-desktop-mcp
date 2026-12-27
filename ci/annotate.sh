#!/usr/bin/env bash
# Turns the failed tests in the output of `cargo test` into GitHub annotations, so the
# reason is on the summary page of the run, also for readers who are not signed in.
# Usage: ci/annotate.sh LOGFILE
set -euo pipefail

if [ "$#" -ne 1 ] || [ ! -f "$1" ]; then
    echo "usage: $0 LOGFILE" >&2
    exit 2
fi

# A failed test has a section `---- NAME stdout ----` with its panic message. Keep the
# first lines of each; GitHub shows at most ten errors per step.
awk '
    function flush() {
        if (name != "") printf "::error title=%s::%s\n", name, text
        name = ""
    }
    /^---- .* stdout ----$/ { flush(); name = $2; gsub(/:/, "%3A", name); text = ""; n = 0; next }
    /^failures:$/ { flush() }
    name != "" && $0 != "" && n < 12 { gsub(/%/, "%25"); gsub(/\r/, "%0D"); text = text $0 "%0A"; n++ }
    END { flush() }
' "$1"
