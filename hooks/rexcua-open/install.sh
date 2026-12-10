#!/usr/bin/env bash
# Copies the hook into ~/.claude/hooks and wires it as a PostToolUse hook in
# ~/.claude/settings.json (backup first; refuses if anything outside .hooks.PostToolUse would
# change). Idempotent. Needs rexcua and rexdesk in ~/.local/bin (`just install`).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
"$here/test.sh"
mkdir -p ~/.claude/hooks
[[ -f ~/.claude/settings.json ]] || echo "{}" >~/.claude/settings.json
rm -f ~/.claude/hooks/rexcua-open.sh
install -m 0755 "$here/rexcua-open.sh" ~/.claude/hooks/rexcua-open.sh
ts=$(date +%Y%m%d%H%M%S)
cmd='bash ~/.claude/hooks/rexcua-open.sh'

# The file itself when it is a link, so a linked one stays a link.
g=$(realpath ~/.claude/settings.json)
# Everything but what this edits.
rest() { jq -S 'del(.hooks.PostToolUse) | if .hooks == {} then del(.hooks) else . end' "$1"; }
if jq -e --arg c "$cmd" 'any(.hooks.PostToolUse[]?.hooks[]?; .command == $c)' "$g" >/dev/null; then
  echo "settings.json already wired"
else
  jq --arg c "$cmd" '.hooks.PostToolUse += [{matcher: "mcp__cua__.*|Bash", hooks: [{type: "command", command: $c, timeout: 10}]}]' "$g" >"$g.tmp.$ts"
  [[ "$(rest "$g")" == "$(rest "$g.tmp.$ts")" ]] ||
    {
      rm "$g.tmp.$ts"
      echo "refusing: edit would change more than PostToolUse" >&2
      exit 1
    }
  cp -p "$g" "$g.bak-rexcua-$ts"
  chmod "$(stat -f %Lp "$g")" "$g.tmp.$ts"
  mv "$g.tmp.$ts" "$g"
  echo "settings.json wired (backup: $g.bak-rexcua-$ts)"
fi
[[ -x ~/.local/bin/rexcua ]] || echo "note: ~/.local/bin/rexcua is missing: run just install" >&2
