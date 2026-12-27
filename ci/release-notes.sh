#!/usr/bin/env bash
# Prints release notes in Markdown, made from the conventional commits up to REF.
# A stable release lists everything since the last stable release. A pre-release, or a REF
# that is no tag, lists everything since the last tag of any kind.
# Plain git on purpose: this repository uses SHA-256 objects, which git-cliff and other
# libgit2 tools cannot read. Needs the full history with tags.
# If REF is a tag that does not exist yet, the notes go up to HEAD: a preview before tagging.
# Usage: ci/release-notes.sh [REF]
set -euo pipefail

cd "$(dirname "$0")/.."
ref=${1:-HEAD}
end=$ref
git rev-parse -q --verify "$ref^{commit}" >/dev/null || end=HEAD
repo=https://github.com/dusansimic/gnome-desktop-mcp

match=(--match 'v[0-9]*')
if [[ $ref =~ ^v[0-9.]+$ ]]; then match+=(--exclude '*-*'); fi
previous=$(git describe --tags --abbrev=0 "${match[@]}" "$end^" 2>/dev/null || true)

git log --no-merges --format='%h %s' "${previous:+$previous..}$end" | awk '
    BEGIN {
        n = split("feat fix perf docs other", order, " ")
        title["feat"] = "Features"; title["fix"] = "Fixes"; title["perf"] = "Performance"
        title["docs"] = "Documentation"; title["other"] = "Other changes"
    }
    {
        hash = $1; subject = substr($0, length($1) + 2); type = "other"; scope = ""; bang = ""
        if (subject ~ /^chore\(release\): /) next
        if (match(subject, /^[a-z]+(\([^)]*\))?!?: /)) {
            head = substr(subject, 1, RLENGTH - 2); subject = substr(subject, RLENGTH + 1)
            if (sub(/!$/, "", head)) bang = "**Breaking:** "
            if (match(head, /\(.*\)$/)) {
                scope = "**" substr(head, RSTART + 1, RLENGTH - 2) ":** "
                head = substr(head, 1, RSTART - 1)
            }
            if (head in title) type = head
        }
        items[type] = items[type] "- " bang scope subject " (" hash ")\n"
    }
    END {
        for (i = 1; i <= n; i++)
            if (order[i] in items) printf "### %s\n\n%s\n", title[order[i]], items[order[i]]
    }
'
if [ -n "$previous" ]; then echo "[All changes since $previous]($repo/compare/$previous...$ref)"; fi
