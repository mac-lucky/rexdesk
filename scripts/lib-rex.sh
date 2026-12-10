# shellcheck shell=bash
# Sourced by the scripts that act on a Mac reached only through Rex (`rex -S "$HOST"`).
# Commands run in the "rexdesk" session there, the one rexdesk keeps its tunnels in, so
# nothing lands in the sessions someone works in. Set HOST before sourcing.

# The "rexdesk" session on $HOST, made (an idle terminal) when missing.
session=$(rex -S "$HOST" ls --json | jq -r '.sessions[] | select(.label == "rexdesk") | .session_id' | head -1)
if [ -z "$session" ]; then
  session=$(rex -S "$HOST" new rexdesk --shell=none --json -- /bin/sleep 2147483647 | jq -r .session_id)
fi

# remote 'sh script': runs it on $HOST, prints its output, fails when it fails. The script
# must end with `echo __rc=$?` (or its own status); output is read from the block's screen.
remote() {
  local block rc out
  block=$(rex -S "$HOST" run -s "$session" --label rexdesk-install --focus=false --keep-open --json -- /bin/sh -c "$1" | jq -r '.block_ids[0]')
  for _ in $(seq 1 60); do
    out=$(rex -S "$HOST" capture -b "$block" --trim --unwrap 2>/dev/null || true)
    case "$out" in *"__rc="*) break ;; esac
    sleep 0.5
  done
  rex -S "$HOST" block close "$block" >/dev/null 2>&1 || true
  printf '%s\n' "$out" | grep -v '__rc=' || true
  rc=$(printf '%s\n' "$out" | sed -n 's/.*__rc=\([0-9]*\).*/\1/p' | tail -1)
  [ "${rc:-1}" = 0 ]
}
