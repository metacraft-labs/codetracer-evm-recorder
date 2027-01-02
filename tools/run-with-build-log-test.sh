#!/usr/bin/env bash
# Contract of run-with-build-log.sh: what the command prints reaches only a
# file this account alone can read, the caller's output is one line that names
# the part, and the exit code is the command's.
set -euo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)/run-with-build-log.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0
check() {
  local name="$1"
  shift
  if "$@"; then echo "ok   $name"; else
    echo "FAIL $name" >&2
    failures=$((failures + 1))
  fi
}
run() {
  status=0
  BUILD_LOG_DIR="$1" bash "$SCRIPT" "${@:2}" >"$work/out" 2>&1 || status=$?
}
lacks() { ! grep -q -F "$1" "$2"; }
mode() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
planted='echo planted-stdout; echo planted-stderr >&2; (echo planted-child); exit 37'

run "$work/logs" the-part bash -c "$planted"
check "a failing build keeps its exit code" [ "$status" = 37 ]
check "a failing build prints one line" [ "$(wc -l <"$work/out" | tr -d ' ')" = 1 ]
check "the line names the part" grep -q -F "the-part failed (exit 37)" "$work/out"
check "the output has no text of the build" lacks planted "$work/out"
logs=("$work"/logs/build-*)
check "one log is kept" [ "${#logs[@]}:$(test -f "${logs[0]}" && echo file)" = 1:file ]
check "the log has all of the build's text" [ "$(grep -c planted "${logs[0]}")" = 3 ]
check "only the account can read the log" [ "$(mode "${logs[0]}")" = 600 ]
check "only the account can open the directory" [ "$(mode "$work/logs")" = 700 ]

run "$work/logs-ok" the-part bash -c 'echo planted-stdout; echo planted-stderr >&2'
check "a good build exits 0" [ "$status" = 0 ]
check "a good build prints one line" [ "$(cat "$work/out")" = "the-part: done" ]
check "a good build leaves no log" [ -z "$(ls -A "$work/logs-ok")" ]

(umask 022 && run "$work/logs-umask" the-part touch "$work/product")
check "the build keeps the caller's umask" [ "$(mode "$work/product")" = 644 ]

touch "$work/logs/build-recent" "$work/logs/build-old"
touch -t 200001010000 "$work/logs/build-old"
ten_days_ago="$(date -d "10 days ago" +%Y%m%d%H%M 2>/dev/null || date -v-10d +%Y%m%d%H%M)"
touch -t "$ten_days_ago" "$work/logs/build-recent"
run "$work/logs" the-part true
check "a log of more than 14 days is removed" [ ! -e "$work/logs/build-old" ]
check "a newer log stays" [ -e "$work/logs/build-recent" ]

GITHUB_ACTIONS=true run "$work/logs-ci" --on-ci the-part bash -c "$planted"
check "--on-ci on a runner: the exit code" [ "$status" = 37 ]
check "--on-ci on a runner: no text of the build" lacks planted "$work/out"
GITHUB_ACTIONS="" run "$work/logs-local" --on-ci the-part bash -c "$planted"
check "--on-ci elsewhere: the exit code" [ "$status" = 37 ]
check "--on-ci elsewhere: the build's text" [ "$(grep -c planted "$work/out")" = 3 ]

: >"$work/not-a-directory"
run "$work/not-a-directory/logs" the-part touch "$work/ran"
check "without a log the command does not run" [ ! -e "$work/ran" ]
check "without a log the step fails" [ "$status" = 1 ]

[ "$failures" = 0 ] || exit 1
echo "run-with-build-log: ok"
