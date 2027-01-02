#!/usr/bin/env bash
# run-with-build-log.sh [--on-ci] <part> <command...>
#
# Run <command>. All it prints goes into a file that only this account can
# read; the caller's output gets one line that names <part>, and the exit code
# is the command's. The file is removed when the command succeeds. After a
# failure it stays in the account's state directory, outside the checkout, for
# 14 days. When the file cannot be made, the command does not run.
#
# With --on-ci this holds on a CI runner; elsewhere the command just runs, and
# its output is shown as it comes.
set -euo pipefail

on_ci=0
if [ "${1:-}" = --on-ci ]; then
  on_ci=1
  shift
fi
[ "$#" -ge 2 ] || {
  echo "usage: run-with-build-log.sh [--on-ci] <part> <command...>" >&2
  exit 2
}
part="$1"
shift
if [ "$on_ci" = 1 ] && [ "${GITHUB_ACTIONS:-}" != true ]; then
  exec "$@"
fi

caller_umask="$(umask)"
umask 077
log_dir="${BUILD_LOG_DIR:-${XDG_STATE_HOME:-${HOME:?}/.local/state}/codetracer-ci/build-logs}"
if ! { mkdir -p "$log_dir" && chmod 700 "$log_dir" &&
  log="$(mktemp "$log_dir/build-XXXXXXXXXX")"; } 2>/dev/null; then
  echo "ERROR: $part was not built: its build log cannot be created" >&2
  exit 1
fi
find "$log_dir" -maxdepth 1 -type f -name 'build-*' -mtime +14 -delete 2>/dev/null || true
umask "$caller_umask"

status=0
"$@" >"$log" 2>&1 || status=$?
if [ "$status" -eq 0 ]; then
  rm -f "$log"
  echo "$part: done"
else
  echo "ERROR: $part failed (exit $status); build log on the runner: ${log##*/}" >&2
fi
exit "$status"
