#!/usr/bin/env bash
# Feeds the hook PostToolUse inputs and checks which sandbox it would open (dry run: no pane).
set -u
hook="$(cd "$(dirname "$0")" && pwd)/rexcua-open.sh"
export REXCUA_OPEN_DRY_RUN=1 REX_BLOCK=block:test
fail=0

check() { # check WANT INPUT_JSON; WANT is the sandbox ref, or "" for none
  local got
  got=$(printf '%s' "$2" | "$hook")
  [[ $got == "$1" ]] || {
    printf 'FAIL want %q got %q for %s\n' "$1" "$got" "$2"
    fail=1
  }
}

check local:dev '{"tool_name":"mcp__cua__sandbox_create","tool_input":{"image":"linux"},"tool_response":[{"type":"text","text":"{\"id\":\"local:dev\",\"name\":\"dev\"}"}]}'
check dev '{"tool_name":"mcp__cua__sandbox_create","tool_input":{"name":"dev"},"tool_response":"not json"}'
check local:mac '{"tool_name":"mcp__cua__sandbox_start","tool_input":{"name":"local:mac"}}'
check local:mac '{"tool_name":"mcp__cua__computer_click","tool_input":{"sandbox":"local:mac","x":1,"y":2}}'
check '' '{"tool_name":"mcp__cua__computer_click","tool_input":{"x":1,"y":2}}'
check '' '{"tool_name":"mcp__cua__sandbox_delete","tool_input":{"name":"dev"}}'
check '' '{"tool_name":"mcp__cua__sandbox_start","tool_input":{"name":"dev; touch x"}}'
check local:mac '{"tool_name":"Bash","tool_input":{"command":"cua spaces start local:mac --json"}}'
check dev '{"tool_name":"Bash","tool_input":{"command":"cua sb view --ttl 1h dev --no-open"}}'
check mac '{"tool_name":"Bash","tool_input":{"command":"cua sb create macos --name mac --cpu 4"}}'
check '' '{"tool_name":"Bash","tool_input":{"command":"cua sb create linux"}}'
check dev '{"tool_name":"Bash","tool_input":{"command":"wrapper run -- bash -c '"'"'cua sb start dev 2>&1 | head'"'"'"}}'
check '' '{"tool_name":"Bash","tool_input":{"command":"cua sb ls --json"}}'
check '' '{"tool_name":"Bash","tool_input":{"command":"cua sb suspend dev"}}'
check '' '{"tool_name":"Bash","tool_input":{"command":"echo cuasb start dev"}}'
check '' '{"tool_name":"Read","tool_input":{"file_path":"/x"}}'
REX_BLOCK='' check '' '{"tool_name":"mcp__cua__sandbox_start","tool_input":{"name":"dev"}}'

[[ $fail == 0 ]] && echo ok
exit "$fail"
