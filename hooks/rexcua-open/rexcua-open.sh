#!/usr/bin/env bash
# PostToolUse hook: when a Claude Code session in a Rex pane creates, starts or drives a cua
# sandbox, its desktop opens in a pane beside the session's (rexcua, `rexdesk cua`), as rexsim
# does for simulators. Never in the way: it answers at once, the pane opens from a
# background job, and nothing here can fail the tool call. One pane per sandbox (`rexcua show`
# does nothing when it is open already); the pane closes itself when the sandbox stops. A pane
# the user closed stays closed while the agent only drives the sandbox (computer_*); creating,
# starting or viewing it opens the pane again.
#   cua MCP: sandbox_create (the new sandbox), sandbox_start/restart/view/open_browser (name),
#            computer_* (sandbox, when the call names one), create_space/start_space
#   Bash:    cua sb|sandbox create|start|resume|restart|view|vnc, cua spaces create|start
# Only a sandbox `cua sb info` shows running gets a pane (waiting up to about two minutes for one that is
# still booting): an error pane nobody asked for helps no one.
[[ -n ${REX_BLOCK:-} ]] || exit 0
input=$(cat)
case $input in *mcp__cua__* | *'cua '*) ;; *) exit 0 ;; esac
PATH="$PATH:$HOME/.local/share/mise/shims:$HOME/.local/bin"

# The sandbox a `cua ...` command line names, if it creates or starts one. The command may come
# wrapped (another hook may run it under `bash -c '...'`), so the `cua` words are searched for, not
# expected first.
bash_ref() {
  local re=$'(^|[[:space:];&|(\'"])cua[[:space:]]+(sb|sandbox|spaces)[[:space:]]+([a-z]+)([^;&|\'"\n]*)'
  [[ $1 =~ $re ]] || return 0
  local group=${BASH_REMATCH[2]} sub=${BASH_REMATCH[3]} rest=${BASH_REMATCH[4]}
  case $group:$sub in
    sb:create | sandbox:create | spaces:create | sb:start | sandbox:start | spaces:start) ;;
    sb:resume | sandbox:resume | sb:restart | sandbox:restart | sb:view | sandbox:view | sb:vnc | sandbox:vnc) ;;
    *) return 0 ;;
  esac
  local -a w
  read -r -a w <<<"$rest"
  local i name="" pos=""
  for ((i = 0; i < ${#w[@]}; i++)); do
    case ${w[i]} in
      --name) name=${w[i + 1]:-} && ((i++)) ;;
      --name=*) name=${w[i]#--name=} ;;
      --*=*) ;;
      --on | --kind | --runtime | --daemon | --daemon-token | --state-dir | --tier | --iso | --install | --cpu | \
        --memory | --network | --disk | --port | --ready-timeout | --overlay | --env | --sidecar | --registry-secret | \
        --pool | --ttl | --token | --profile | --service | --files | --open | --count | --image) ((i++)) ;;
      -*) ;;
      *) [[ -n $pos ]] || pos=${w[i]} ;;
    esac
  done
  # create's argument is the image; its sandbox is --name (none given: a generated one, skipped)
  if [[ $sub == create ]]; then printf '%s' "$name"; else printf '%s' "$pos"; fi
}

tool=$(jq -r '.tool_name // ""' <<<"$input" 2>/dev/null)
case $tool in
  mcp__cua__sandbox_create | mcp__cua__create_space)
    # The new sandbox's id from the tool's JSON text, else the name it was asked for.
    ref=$(jq -r '
      def text: if type == "string" then . elif type == "array" then map(.text? // "") | join("")
        elif type == "object" and has("content") then .content | map(.text? // "") | join("") else tojson end;
      ((.tool_response | text | try fromjson catch null) as $r
        | if ($r | type) == "object" then ($r.id // $r.space // $r.name) else null end)
      // .tool_input.name // empty' <<<"$input" 2>/dev/null)
    ;;
  mcp__cua__sandbox_start | mcp__cua__sandbox_restart | mcp__cua__sandbox_view | mcp__cua__sandbox_open_browser | mcp__cua__start_space)
    ref=$(jq -r '.tool_input.name // .tool_input.space // empty' <<<"$input" 2>/dev/null)
    ;;
  mcp__cua__computer_*)
    ref=$(jq -r '.tool_input.sandbox // empty' <<<"$input" 2>/dev/null)
    drive=1
    ;;
  Bash)
    ref=$(bash_ref "$(jq -r '.tool_input.command // ""' <<<"$input" 2>/dev/null)")
    ;;
  *) exit 0 ;;
esac
[[ -n $ref && $ref =~ ^[A-Za-z0-9:._-]+$ ]] || exit 0
[[ -n ${REXCUA_OPEN_DRY_RUN:-} ]] && {
  printf '%s\n' "$ref"
  exit 0
}

(
  # Its pane is open already: the usual case while an agent drives a sandbox (every computer_* call).
  shown() { rexcua ls 2>/dev/null | cut -f1 | grep -qxF -e "$ref" -e "local:$ref"; }
  shown && exit 0
  # This hook opened a pane for it in this session before and it is gone: the user closed it.
  full=$ref
  [[ $full == *:* ]] || full=local:$full
  mark="${TMPDIR:-/tmp}/rexcua-open.$UID.${REX_BLOCK//[^A-Za-z0-9]/_}.${full//:/_}.shown"
  [[ -n ${drive:-} && -e $mark ]] && exit 0
  # One job per sandbox at a time, or a burst of calls would split twice. A lock older than the
  # job's own limit (about two minutes) is left from a killed one.
  lock="${TMPDIR:-/tmp}/rexcua-open.$UID.${ref//:/_}"
  if ! mkdir "$lock" 2>/dev/null; then
    [[ -n $(find "$lock" -maxdepth 0 -mmin +3 2>/dev/null) ]] || exit 0
    rm -rf "$lock" && mkdir "$lock" 2>/dev/null || exit 0
  fi
  trap 'rmdir "$lock" 2>/dev/null' EXIT
  # The pane is labelled by the sandbox's id (local:NAME), so a bare name and its id share one pane.
  for _ in $(seq 40); do
    shown && exit 0
    id=$(cua sb info "$ref" --json 2>/dev/null | jq -r 'select(.state == "running") | .id // empty')
    if [[ -n $id ]]; then
      rexcua show "$id" && touch "$mark"
      exit 0
    fi
    sleep 2
  done
) </dev/null >/dev/null 2>&1 &
disown
exit 0
