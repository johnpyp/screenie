#!/usr/bin/env bash
# Keep Git out of the sandbox. Source archives may supply the same values as build.rs.
set -eu
if info=$(git log -1 --format='%h %cd %ct' --date=format:'%Y-%m-%d %H:%M' 2>/dev/null); then
    read -r hash day time epoch <<< "$info"
    commit="$hash $day $time"
else
    commit="unknown commit"
    day=""
    epoch=0
fi
printf 'STABLE_SCREENIE_COMMIT %s\n' "${SCREENIE_COMMIT:-$commit}"
printf 'STABLE_SCREENIE_DATE %s\n' "${SCREENIE_COMMIT_DATE:-$day}"
printf 'STABLE_SCREENIE_EPOCH %s\n' "${SOURCE_DATE_EPOCH:-$epoch}"
